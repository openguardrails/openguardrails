//! Skills Repository store (Bifrost `framework/configstore/skills.go`).
//!
//! A skill is a stable identity (`skills` row, the *served* snapshot) with
//! immutable SemVer versions (`skill_versions`) that own their files
//! (`skill_files`). File bytes live in `skill_file_blobs` (Bifrost's DB
//! fallback; OpenGuardrails has no object store), and versions that keep a file
//! unchanged share its blob. The repository-level `all-skills` plugin version
//! is bumped on every create, serve, shift and delete.

use std::collections::BTreeMap;

use base64::Engine as _;
use serde::Serialize;
use serde_json::{Map, Value};
use sqlx::sqlite::SqliteRow;
use sqlx::{AssertSqlSafe, Row, Sqlite, SqlitePool, Transaction};

use crate::configstore::{Result, StoreError, now_rfc3339};

/// Maximum size of any single skill file (50 MB, like Bifrost).
pub const MAX_FILE_SIZE: usize = 50 * 1024 * 1024;
/// Harness identifiers served as marketplaces.
pub const HARNESSES: &[&str] = &["claude-code", "codex"];
/// Names shadowed by static serving routes.
pub const RESERVED_NAMES: &[&str] = &["all-skills", "all", "claude-code", "codex"];
/// Frontmatter keys managed as first-class fields.
pub const RESERVED_FRONTMATTER: &[&str] = &[
    "name",
    "description",
    "license",
    "compatibility",
    "metadata",
    "allowed-tools",
];
/// Freshly uploaded, not yet referenced blobs survive orphan cleanup this long.
pub const ORPHAN_GRACE_HOURS: i64 = 24;

pub const SOURCE_URL: &str = "url";
pub const SOURCE_DATAURL: &str = "dataurl";
pub const SOURCE_TEXT: &str = "text";
pub const SOURCE_UPLOAD: &str = "upload";

const ALL_SKILLS_VERSION_KEY: &str = "skills_repository.all_skills_version";

pub fn is_reserved_frontmatter(key: &str) -> bool {
    RESERVED_FRONTMATTER.contains(&key)
}

// ================================================================ types

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Skill {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compatibility: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub extra_frontmatter: Map<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<String>,
    pub skill_md_body: String,
    pub latest_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<SkillFile>,
    pub file_count: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub highest_version: String,
    #[serde(skip)]
    pub config_hash: String,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct SkillVersion {
    pub id: String,
    pub skill_id: String,
    pub version: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub skill_md_body: String,
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub frontmatter_snapshot: Map<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    pub created_at: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<SkillFile>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct SkillFile {
    pub id: String,
    pub skill_version_id: String,
    pub path: String,
    pub source_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blob_id: Option<String>,
    pub mime_type: String,
    pub file_size_bytes: i64,
    pub created_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blob: Option<BlobRef>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct BlobRef {
    pub id: String,
    pub created_at: String,
}

/// The editable fields of a skill (everything but the immutable name).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SkillFields {
    pub description: String,
    pub license: Option<String>,
    pub compatibility: Option<String>,
    pub metadata: BTreeMap<String, String>,
    pub extra_frontmatter: Map<String, Value>,
    pub allowed_tools: Option<String>,
    pub skill_md_body: String,
}

/// A file entry in a create/update request.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize, Serialize)]
pub struct SkillFileInput {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub source_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dataurl: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_id: Option<String>,
    #[serde(default)]
    pub mime_type: String,
}

/// Paging/sorting for list endpoints.
#[derive(Debug, Clone, Default)]
pub struct ListParams {
    pub search: String,
    pub sort_by: String,
    pub order: String,
    pub limit: i64,
    pub offset: i64,
}

// ========================================================== validation

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Semver {
    major: u64,
    minor: u64,
    patch: u64,
}

fn parse_semver(v: &str) -> std::result::Result<(Semver, String), String> {
    if v != v.trim() {
        return Err("skill version must not have leading or trailing whitespace".into());
    }
    let bad = || "skill version must be semver MAJOR.MINOR.PATCH with optional -suffix".to_string();
    let (core, suffix) = match v.split_once('-') {
        Some((c, s)) => {
            let valid = s.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
            if !valid {
                return Err(bad());
            }
            (c, s.to_string())
        }
        None => (v, String::new()),
    };
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() != 3 {
        return Err(bad());
    }
    let mut nums = [0u64; 3];
    for (i, p) in parts.iter().enumerate() {
        if p.is_empty()
            || !p.chars().all(|c| c.is_ascii_digit())
            || (p.len() > 1 && p.starts_with('0'))
        {
            return Err(bad());
        }
        nums[i] = p.parse().map_err(|_| bad())?;
    }
    Ok((
        Semver {
            major: nums[0],
            minor: nums[1],
            patch: nums[2],
        },
        suffix,
    ))
}

/// `MAJOR.MINOR.PATCH` with an optional `-suffix`.
pub fn validate_version(v: &str) -> std::result::Result<(), String> {
    parse_semver(v).map(|_| ())
}

fn validate_increment(prev: &str, next: &str) -> std::result::Result<(), String> {
    if prev.is_empty() {
        return validate_version(next);
    }
    let (p, ps) =
        parse_semver(prev).map_err(|e| format!("stored latest skill version is invalid: {e}"))?;
    let (n, ns) = parse_semver(next)?;
    if n < p {
        return Err(format!(
            "skill version \"{next}\" must not go below latest version \"{prev}\""
        ));
    }
    if n == p && ns == ps {
        return Err(format!(
            "skill version \"{next}\" already matches the latest version; choose a new version"
        ));
    }
    Ok(())
}

/// Lowercase letters, digits and single hyphens; 1–64 chars; not reserved.
pub fn validate_name(name: &str) -> std::result::Result<(), String> {
    if name.is_empty() {
        return Err("skill name is required".into());
    }
    if name.len() > 64 {
        return Err("skill name must be 64 characters or fewer".into());
    }
    let ok = name.split('-').all(|seg| {
        !seg.is_empty()
            && seg
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    });
    if !ok {
        return Err("skill name must contain only lowercase letters, numbers, and single hyphens with no leading, trailing, or consecutive hyphens".into());
    }
    if RESERVED_NAMES.contains(&name) {
        return Err(format!(
            "\"{name}\" is a reserved name used by the skills serving layer"
        ));
    }
    Ok(())
}

/// Safe relative path inside a skill (no absolute, `.`/`..`, backslashes).
pub fn validate_file_path(p: &str) -> std::result::Result<(), String> {
    let p = p.trim();
    if p.is_empty() {
        return Err("skill file path is required".into());
    }
    if p.starts_with('/') {
        return Err("skill file path must be relative".into());
    }
    if p.ends_with('/') {
        return Err("skill file path must not have a trailing slash".into());
    }
    if p.contains('\\') {
        return Err("skill file path must use forward slashes".into());
    }
    if p.split('/').any(|s| s.is_empty() || s == "." || s == "..") {
        return Err(
            "skill file path must not contain empty, current, or parent directory segments".into(),
        );
    }
    Ok(())
}

fn validate_skill(name: &str, f: &SkillFields, version: &str) -> Result<()> {
    let inv = |m: String| Err(StoreError::Invalid(m));
    if let Err(e) = validate_name(name) {
        return inv(e);
    }
    if f.description.trim().is_empty() {
        return inv("skill description is required".into());
    }
    if f.description.len() > 1024 {
        return inv("skill description must be 1024 characters or fewer".into());
    }
    if f.compatibility.as_ref().is_some_and(|c| c.len() > 500) {
        return inv("skill compatibility must be 500 characters or fewer".into());
    }
    if f.skill_md_body.trim().is_empty() {
        return inv("skill_md_body is required".into());
    }
    if let Err(e) = validate_version(version) {
        return inv(e);
    }
    if f.metadata.keys().any(|k| k.trim().is_empty()) {
        return inv("metadata keys must be non-empty".into());
    }
    if let Some(k) = f
        .extra_frontmatter
        .keys()
        .find(|k| is_reserved_frontmatter(k))
    {
        return inv(format!(
            "extra_frontmatter key \"{k}\" conflicts with a reserved frontmatter field"
        ));
    }
    Ok(())
}

/// Decode a `data:<mime>;base64,<payload>` URL into bytes and its MIME type.
pub fn decode_data_url(u: &str) -> std::result::Result<(Vec<u8>, String), String> {
    let Some(rest) = u.strip_prefix("data:") else {
        return Err("dataurl must be a valid data: URL".into());
    };
    let Some((head, payload)) = rest.split_once(',') else {
        return Err("dataurl must contain ;base64,".into());
    };
    if !head.contains(";base64") {
        return Err("dataurl must contain ;base64,".into());
    }
    if payload.len() / 4 * 3 > MAX_FILE_SIZE + 3 {
        return Err(format!(
            "dataurl payload exceeds maximum size of {MAX_FILE_SIZE} bytes"
        ));
    }
    let data = base64::engine::general_purpose::STANDARD
        .decode(payload.trim())
        .map_err(|e| format!("dataurl base64 decode failed: {e}"))?;
    let mime = head.split(';').next().unwrap_or("").to_string();
    Ok((data, mime))
}

// ============================================================ all-skills

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bump {
    Patch,
    Minor,
    Major,
}

impl Bump {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "patch" => Some(Self::Patch),
            "minor" => Some(Self::Minor),
            "major" => Some(Self::Major),
            _ => None,
        }
    }
}

fn next_all_skills_version(current: &str, bump: Bump, first_skill: bool) -> Result<String> {
    let current = if current.trim().is_empty() {
        "0.0.0"
    } else {
        current
    };
    if first_skill && current == "0.0.0" {
        return Ok("1.0.0".into());
    }
    let (v, _) = parse_semver(current)
        .map_err(|e| StoreError::Invalid(format!("stored all-skills version is invalid: {e}")))?;
    Ok(match bump {
        Bump::Major => format!("{}.0.0", v.major + 1),
        Bump::Minor => format!("{}.{}.0", v.major, v.minor + 1),
        Bump::Patch => format!("{}.{}.{}", v.major, v.minor, v.patch + 1),
    })
}

fn bump_for_change(prev: &str, next: &str) -> Bump {
    match (parse_semver(prev), parse_semver(next)) {
        (Ok((p, _)), Ok((n, _))) if n.major > p.major => Bump::Major,
        (Ok((p, _)), Ok((n, _))) if n.minor > p.minor => Bump::Minor,
        _ => Bump::Patch,
    }
}

// ========================================================= frontmatter

/// Frontmatter snapshot stored on a version (everything but `name`).
pub fn frontmatter_snapshot(f: &SkillFields) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("description".into(), Value::String(f.description.clone()));
    if let Some(l) = &f.license {
        m.insert("license".into(), Value::String(l.clone()));
    }
    if let Some(c) = &f.compatibility {
        m.insert("compatibility".into(), Value::String(c.clone()));
    }
    if let Some(a) = &f.allowed_tools {
        m.insert("allowed-tools".into(), Value::String(a.clone()));
    }
    for (k, v) in &f.extra_frontmatter {
        if !is_reserved_frontmatter(k) {
            m.insert(k.clone(), v.clone());
        }
    }
    if !f.metadata.is_empty() {
        m.insert(
            "metadata".into(),
            Value::Object(
                f.metadata
                    .iter()
                    .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                    .collect(),
            ),
        );
    }
    m
}

/// Rebuild skill fields from a version's frontmatter snapshot (body set by caller).
pub fn fields_from_frontmatter(fm: &Map<String, Value>, body: &str) -> SkillFields {
    let s = |k: &str| fm.get(k).and_then(Value::as_str).map(String::from);
    SkillFields {
        description: s("description").unwrap_or_default(),
        license: s("license"),
        compatibility: s("compatibility"),
        allowed_tools: s("allowed-tools"),
        metadata: fm
            .get("metadata")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default(),
        extra_frontmatter: fm
            .iter()
            .filter(|(k, _)| !is_reserved_frontmatter(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        skill_md_body: body.to_string(),
    }
}

impl Skill {
    pub fn fields(&self) -> SkillFields {
        SkillFields {
            description: self.description.clone(),
            license: self.license.clone(),
            compatibility: self.compatibility.clone(),
            metadata: self.metadata.clone(),
            extra_frontmatter: self.extra_frontmatter.clone(),
            allowed_tools: self.allowed_tools.clone(),
            skill_md_body: self.skill_md_body.clone(),
        }
    }

    pub fn set_fields(&mut self, f: SkillFields) {
        self.description = f.description;
        self.license = f.license;
        self.compatibility = f.compatibility;
        self.metadata = f.metadata;
        self.extra_frontmatter = f.extra_frontmatter;
        self.allowed_tools = f.allowed_tools;
        self.skill_md_body = f.skill_md_body;
    }
}

/// Build the full `SKILL.md`: YAML frontmatter (standard fields, then extra
/// frontmatter, then `metadata:`) followed by the body (Bifrost `composeSkillMD`).
pub fn compose_skill_md(skill: &Skill) -> String {
    let mut b = String::from("---\n");
    b.push_str(&format!("name: {}\n", yaml_scalar(&skill.name)));
    b.push_str(&format!(
        "description: {}\n",
        yaml_scalar(&skill.description)
    ));
    for (k, v) in [
        ("license", &skill.license),
        ("compatibility", &skill.compatibility),
        ("allowed-tools", &skill.allowed_tools),
    ] {
        if let Some(v) = v.as_ref().filter(|v| !v.is_empty()) {
            b.push_str(&format!("{k}: {}\n", yaml_scalar(v)));
        }
    }
    let mut keys: Vec<&String> = skill
        .extra_frontmatter
        .keys()
        .filter(|k| !is_reserved_frontmatter(k))
        .collect();
    keys.sort();
    for k in keys {
        write_yaml_kv(&mut b, k, &skill.extra_frontmatter[k], 0);
    }
    if !skill.metadata.is_empty() {
        b.push_str("metadata:\n");
        for (k, v) in &skill.metadata {
            b.push_str(&format!("  {k}: {v}\n"));
        }
    }
    b.push_str("---\n");
    b.push_str(&skill.skill_md_body);
    b
}

/// Always-quoted YAML string scalar.
pub fn yaml_scalar(s: &str) -> String {
    if s.is_empty() {
        return "\"\"".into();
    }
    let e = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r");
    format!("\"{e}\"")
}

fn yaml_inline(v: &Value) -> String {
    match v {
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if n.is_f64() && f.fract() != 0.0 => f.to_string(),
            Some(f) if n.is_f64() => format!("{}", f as i64),
            _ => n.to_string(),
        },
        Value::String(s) => yaml_scalar(s),
        Value::Null => "null".into(),
        other => yaml_scalar(&other.to_string()),
    }
}

fn write_yaml_kv(b: &mut String, key: &str, v: &Value, indent: usize) {
    let pre = "  ".repeat(indent);
    match v {
        Value::Object(m) => {
            b.push_str(&format!("{pre}{key}:\n"));
            write_yaml_map(b, m, indent + 1);
        }
        Value::Array(a) => {
            b.push_str(&format!("{pre}{key}:\n"));
            write_yaml_list(b, a, indent + 1);
        }
        other => b.push_str(&format!("{pre}{key}: {}\n", yaml_inline(other))),
    }
}

fn write_yaml_map(b: &mut String, m: &Map<String, Value>, indent: usize) {
    let mut keys: Vec<&String> = m.keys().collect();
    keys.sort();
    for k in keys {
        write_yaml_kv(b, k, &m[k], indent);
    }
}

fn write_yaml_list(b: &mut String, a: &[Value], indent: usize) {
    let pre = "  ".repeat(indent);
    for item in a {
        match item {
            Value::Object(m) => {
                b.push_str(&format!("{pre}-\n"));
                write_yaml_map(b, m, indent + 1);
            }
            Value::Array(inner) => {
                b.push_str(&format!("{pre}-\n"));
                write_yaml_list(b, inner, indent + 1);
            }
            other => b.push_str(&format!("{pre}- {}\n", yaml_inline(other))),
        }
    }
}

// ================================================================ store

const SKILL_COLS: &str = "id, name, description, license, compatibility, metadata, extra_frontmatter, allowed_tools, skill_md_body, latest_version, created_by, config_hash, created_at, updated_at";
const FILE_COLS: &str = "f.id, f.skill_version_id, f.path, f.source_type, f.source_url, f.storage_key, f.blob_id, f.mime_type, f.file_size_bytes, f.created_at, f.updated_at, b.created_at AS blob_created_at";

fn json_map(s: Option<String>) -> Map<String, Value> {
    s.and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn skill_row(r: &SqliteRow) -> Skill {
    let metadata: Map<String, Value> = json_map(r.get("metadata"));
    Skill {
        id: r.get("id"),
        name: r.get("name"),
        description: r.get("description"),
        license: r.get("license"),
        compatibility: r.get("compatibility"),
        metadata: metadata
            .into_iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
            .collect(),
        extra_frontmatter: json_map(r.get("extra_frontmatter")),
        allowed_tools: r.get("allowed_tools"),
        skill_md_body: r.get("skill_md_body"),
        latest_version: r.get("latest_version"),
        created_by: r.get("created_by"),
        config_hash: r
            .get::<Option<String>, _>("config_hash")
            .unwrap_or_default(),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
        ..Default::default()
    }
}

fn file_row(r: &SqliteRow) -> SkillFile {
    let blob_id: Option<String> = r.get("blob_id");
    let blob_created: Option<String> = r.get("blob_created_at");
    SkillFile {
        id: r.get("id"),
        skill_version_id: r.get("skill_version_id"),
        path: r.get("path"),
        source_type: r.get("source_type"),
        source_url: r.get("source_url"),
        storage_key: r.get("storage_key"),
        blob: match (&blob_id, blob_created) {
            (Some(id), Some(c)) => Some(BlobRef {
                id: id.clone(),
                created_at: c,
            }),
            _ => None,
        },
        blob_id,
        mime_type: r.get("mime_type"),
        file_size_bytes: r.get("file_size_bytes"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

fn order_dir(o: &str) -> &'static str {
    if o.eq_ignore_ascii_case("asc") {
        "ASC"
    } else {
        "DESC"
    }
}

fn like_needle(s: &str) -> String {
    let n = s
        .trim()
        .to_lowercase()
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{n}%")
}

/// Handle to the skills repository tables. Cheap to construct per request.
#[derive(Clone)]
pub struct SkillStore {
    pool: SqlitePool,
}

impl SkillStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub async fn ensure_schema(pool: &SqlitePool) -> Result<()> {
        const DDL: &[&str] = &[
            "CREATE TABLE IF NOT EXISTS skills (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL UNIQUE,
                description TEXT NOT NULL,
                license TEXT,
                compatibility TEXT,
                metadata TEXT NOT NULL DEFAULT '{}',
                extra_frontmatter TEXT NOT NULL DEFAULT '{}',
                allowed_tools TEXT,
                skill_md_body TEXT NOT NULL,
                latest_version TEXT NOT NULL,
                created_by TEXT,
                config_hash TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS skill_versions (
                id TEXT PRIMARY KEY,
                skill_id TEXT NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
                version TEXT NOT NULL,
                skill_md_body TEXT NOT NULL,
                frontmatter_snapshot TEXT NOT NULL DEFAULT '{}',
                created_by TEXT,
                created_at TEXT NOT NULL,
                UNIQUE (skill_id, version)
            )",
            "CREATE TABLE IF NOT EXISTS skill_file_blobs (
                id TEXT PRIMARY KEY,
                data BLOB NOT NULL,
                created_at TEXT NOT NULL
            )",
            "CREATE TABLE IF NOT EXISTS skill_files (
                id TEXT PRIMARY KEY,
                skill_version_id TEXT NOT NULL REFERENCES skill_versions(id) ON DELETE CASCADE,
                path TEXT NOT NULL,
                source_type TEXT NOT NULL,
                source_url TEXT,
                storage_key TEXT,
                blob_id TEXT REFERENCES skill_file_blobs(id) ON DELETE SET NULL,
                mime_type TEXT NOT NULL DEFAULT '',
                file_size_bytes INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                UNIQUE (skill_version_id, path)
            )",
            "CREATE INDEX IF NOT EXISTS idx_skill_files_blob ON skill_files(blob_id)",
            "CREATE TABLE IF NOT EXISTS skills_repo_meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            )",
        ];
        for stmt in DDL {
            sqlx::query(*stmt).execute(pool).await?;
        }
        Ok(())
    }

    // ------------------------------------------------------ all-skills

    /// Repository-level version of the bundled all-skills plugin (`0.0.0` when unset).
    pub async fn all_skills_version(&self) -> Result<String> {
        let v: Option<(String,)> =
            sqlx::query_as("SELECT value FROM skills_repo_meta WHERE key = ?")
                .bind(ALL_SKILLS_VERSION_KEY)
                .fetch_optional(&self.pool)
                .await?;
        Ok(v.map(|(v,)| v)
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "0.0.0".into()))
    }

    /// Manually bump the all-skills version.
    pub async fn bump_all_skills_version(&self, bump: Bump) -> Result<String> {
        let mut tx = self.pool.begin().await?;
        bump_tx(&mut tx, bump, false).await?;
        tx.commit().await?;
        self.all_skills_version().await
    }

    // ----------------------------------------------------------- blobs

    /// Store an uploaded file as an (initially unreferenced) blob.
    pub async fn create_blob(&self, data: &[u8]) -> Result<String> {
        let id = uuid::Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO skill_file_blobs (id, data, created_at) VALUES (?, ?, ?)")
            .bind(&id)
            .bind(data)
            .bind(now_rfc3339())
            .execute(&self.pool)
            .await?;
        Ok(id)
    }

    pub async fn blob_data(&self, id: &str) -> Result<Option<Vec<u8>>> {
        let row: Option<(Vec<u8>,)> =
            sqlx::query_as("SELECT data FROM skill_file_blobs WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|(d,)| d))
    }

    /// Delete blobs no file references (older than the grace period unless `force`).
    pub async fn cleanup_orphan_blobs(&self, force: bool) -> Result<u64> {
        let cutoff = if force {
            "9999".to_string()
        } else {
            (chrono::Utc::now() - chrono::Duration::hours(ORPHAN_GRACE_HOURS))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        };
        let r = sqlx::query(
            "DELETE FROM skill_file_blobs WHERE created_at < ?
             AND NOT EXISTS (SELECT 1 FROM skill_files f WHERE f.blob_id = skill_file_blobs.id)",
        )
        .bind(cutoff)
        .execute(&self.pool)
        .await?;
        Ok(r.rows_affected())
    }

    // ----------------------------------------------------------- reads

    async fn skill_where(&self, col: &str, val: &str) -> Result<Option<Skill>> {
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {SKILL_COLS} FROM skills WHERE {col} = ?"
        )))
        .bind(val)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(skill_row))
    }

    async fn version_files(&self, version_id: &str) -> Result<Vec<SkillFile>> {
        let rows = sqlx::query(AssertSqlSafe(format!(
            "SELECT {FILE_COLS} FROM skill_files f LEFT JOIN skill_file_blobs b ON b.id = f.blob_id
             WHERE f.skill_version_id = ? ORDER BY f.rowid"
        )))
        .bind(version_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(file_row).collect())
    }

    async fn populate(&self, mut s: Skill) -> Result<Skill> {
        let vid: Option<(String,)> =
            sqlx::query_as("SELECT id FROM skill_versions WHERE skill_id = ? AND version = ?")
                .bind(&s.id)
                .bind(&s.latest_version)
                .fetch_optional(&self.pool)
                .await?;
        if let Some((vid,)) = vid {
            s.files = self.version_files(&vid).await?;
        }
        s.file_count = s.files.len() as i64;
        let latest: Option<(String,)> = sqlx::query_as(
            "SELECT version FROM skill_versions WHERE skill_id = ? ORDER BY created_at DESC, rowid DESC LIMIT 1",
        )
        .bind(&s.id)
        .fetch_optional(&self.pool)
        .await?;
        s.highest_version = latest.map(|(v,)| v).unwrap_or_default();
        Ok(s)
    }

    /// A skill with its served files and the most recently created version.
    pub async fn get_skill(&self, id: &str) -> Result<Option<Skill>> {
        match self.skill_where("id", id).await? {
            Some(s) => Ok(Some(self.populate(s).await?)),
            None => Ok(None),
        }
    }

    pub async fn get_skill_by_name(&self, name: &str) -> Result<Option<Skill>> {
        match self.skill_where("name", name).await? {
            Some(s) => Ok(Some(self.populate(s).await?)),
            None => Ok(None),
        }
    }

    /// Paginated skills (no body) with the served version's file count.
    pub async fn list_skills(&self, p: &ListParams) -> Result<(Vec<Skill>, i64)> {
        let col = match p.sort_by.as_str() {
            "name" => "name",
            "updated_at" => "updated_at",
            _ => "created_at",
        };
        let search = (!p.search.trim().is_empty()).then(|| like_needle(&p.search));
        let filter = if search.is_some() {
            "WHERE LOWER(name) LIKE ?1 ESCAPE '\\' OR LOWER(description) LIKE ?1 ESCAPE '\\'"
        } else {
            ""
        };
        let mut count = sqlx::query_as::<_, (i64,)>(AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM skills {filter}"
        )));
        if let Some(s) = &search {
            count = count.bind(s.clone());
        }
        let (total,) = count.fetch_one(&self.pool).await?;
        let limit = if p.limit > 0 { p.limit } else { -1 };
        let sql = format!(
            "SELECT {SKILL_COLS},
                (SELECT COUNT(*) FROM skill_files f JOIN skill_versions v ON v.id = f.skill_version_id
                  WHERE v.skill_id = skills.id AND v.version = skills.latest_version) AS file_count
             FROM skills {filter} ORDER BY {col} {}, id ASC LIMIT {limit} OFFSET {}",
            order_dir(&p.order),
            p.offset.max(0)
        );
        let mut q = sqlx::query(AssertSqlSafe(sql.as_str()));
        if let Some(s) = &search {
            q = q.bind(s.clone());
        }
        let rows = q.fetch_all(&self.pool).await?;
        Ok((
            rows.iter()
                .map(|r| Skill {
                    skill_md_body: String::new(),
                    file_count: r.get("file_count"),
                    ..skill_row(r)
                })
                .collect(),
            total,
        ))
    }

    /// Paginated version summaries of a skill.
    pub async fn list_versions(
        &self,
        skill_id: &str,
        p: &ListParams,
    ) -> Result<(Vec<SkillVersion>, i64)> {
        let col = if p.sort_by == "version" {
            "version"
        } else {
            "created_at"
        };
        let search = (!p.search.trim().is_empty()).then(|| like_needle(&p.search));
        let filter = if search.is_some() {
            "AND LOWER(version) LIKE ?2 ESCAPE '\\'"
        } else {
            ""
        };
        let count_sql = format!("SELECT COUNT(*) FROM skill_versions WHERE skill_id = ?1 {filter}");
        let mut count =
            sqlx::query_as::<_, (i64,)>(AssertSqlSafe(count_sql.as_str())).bind(skill_id);
        if let Some(s) = &search {
            count = count.bind(s.clone());
        }
        let (total,) = count.fetch_one(&self.pool).await?;
        let limit = if p.limit > 0 { p.limit } else { -1 };
        let sql = format!(
            "SELECT id, skill_id, version, created_by, created_at FROM skill_versions
             WHERE skill_id = ?1 {filter} ORDER BY {col} {dir}, rowid {dir} LIMIT {limit} OFFSET {}",
            p.offset.max(0),
            dir = order_dir(&p.order),
        );
        let mut q = sqlx::query(AssertSqlSafe(sql.as_str())).bind(skill_id);
        if let Some(s) = &search {
            q = q.bind(s.clone());
        }
        let rows = q.fetch_all(&self.pool).await?;
        Ok((
            rows.iter()
                .map(|r| SkillVersion {
                    id: r.get("id"),
                    skill_id: r.get("skill_id"),
                    version: r.get("version"),
                    created_by: r.get("created_by"),
                    created_at: r.get("created_at"),
                    ..Default::default()
                })
                .collect(),
            total,
        ))
    }

    /// One version of a skill with its body, frontmatter snapshot and files.
    pub async fn get_version(&self, skill_id: &str, version: &str) -> Result<Option<SkillVersion>> {
        let row = sqlx::query(
            "SELECT id, skill_id, version, skill_md_body, frontmatter_snapshot, created_by, created_at
             FROM skill_versions WHERE skill_id = ? AND version = ?",
        )
        .bind(skill_id)
        .bind(version)
        .fetch_optional(&self.pool)
        .await?;
        let Some(r) = row else { return Ok(None) };
        let id: String = r.get("id");
        Ok(Some(SkillVersion {
            files: self.version_files(&id).await?,
            id,
            skill_id: r.get("skill_id"),
            version: r.get("version"),
            skill_md_body: r.get("skill_md_body"),
            frontmatter_snapshot: json_map(r.get("frontmatter_snapshot")),
            created_by: r.get("created_by"),
            created_at: r.get("created_at"),
        }))
    }

    // ---------------------------------------------------------- writes

    /// Create a skill with its first (served) version and files.
    pub async fn create_skill(
        &self,
        name: &str,
        fields: &SkillFields,
        version: &str,
        files: &[SkillFileInput],
        config_hash: Option<&str>,
    ) -> Result<Skill> {
        validate_skill(name, fields, version)?;
        let mut tx = self.pool.begin().await?;
        let exists: Option<(String,)> = sqlx::query_as("SELECT id FROM skills WHERE name = ?")
            .bind(name)
            .fetch_optional(&mut *tx)
            .await?;
        if exists.is_some() {
            return Err(StoreError::Conflict(format!(
                "skill name \"{name}\" already exists"
            )));
        }
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM skills")
            .fetch_one(&mut *tx)
            .await?;
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_rfc3339();
        sqlx::query(
            "INSERT INTO skills (id, name, description, license, compatibility, metadata, extra_frontmatter,
                allowed_tools, skill_md_body, latest_version, config_hash, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(name)
        .bind(&fields.description)
        .bind(&fields.license)
        .bind(&fields.compatibility)
        .bind(serde_json::to_string(&fields.metadata)?)
        .bind(serde_json::to_string(&fields.extra_frontmatter)?)
        .bind(&fields.allowed_tools)
        .bind(&fields.skill_md_body)
        .bind(version)
        .bind(config_hash)
        .bind(&now)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
        let vid = insert_version(&mut tx, &id, version, fields).await?;
        insert_files(&mut tx, &id, &vid, files).await?;
        bump_tx(&mut tx, Bump::Minor, n == 0).await?;
        tx.commit().await?;
        self.get_skill(&id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("skill {id}")))
    }

    /// Save a new immutable version; when `serve`, the skill switches to it.
    pub async fn update_skill(
        &self,
        id: &str,
        fields: &SkillFields,
        version: &str,
        serve: bool,
        files: &[SkillFileInput],
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {SKILL_COLS} FROM skills WHERE id = ?"
        )))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(existing) = row.as_ref().map(skill_row) else {
            return Err(StoreError::NotFound(format!("skill {id}")));
        };
        validate_skill(&existing.name, fields, version)?;
        let latest: Option<(String,)> = sqlx::query_as(
            "SELECT version FROM skill_versions WHERE skill_id = ? ORDER BY created_at DESC, rowid DESC LIMIT 1",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let latest = latest
            .map(|(v,)| v)
            .unwrap_or_else(|| existing.latest_version.clone());
        let dup: Option<(String,)> =
            sqlx::query_as("SELECT id FROM skill_versions WHERE skill_id = ? AND version = ?")
                .bind(id)
                .bind(version)
                .fetch_optional(&mut *tx)
                .await?;
        if dup.is_some() {
            return Err(StoreError::Conflict(format!(
                "skill version \"{version}\" already exists in version history"
            )));
        }
        validate_increment(&latest, version).map_err(StoreError::Invalid)?;
        let vid = insert_version(&mut tx, id, version, fields).await?;
        insert_files(&mut tx, id, &vid, files).await?;
        if serve {
            write_served(&mut tx, id, fields, version).await?;
            bump_tx(
                &mut tx,
                bump_for_change(&existing.latest_version, version),
                false,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Serve a previously saved version (newer versions are kept).
    pub async fn shift_version(&self, id: &str, target: &str) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT {SKILL_COLS} FROM skills WHERE id = ?"
        )))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(skill) = row.as_ref().map(skill_row) else {
            return Err(StoreError::NotFound(format!("skill {id}")));
        };
        let v: Option<(String, String)> = sqlx::query_as(
            "SELECT skill_md_body, frontmatter_snapshot FROM skill_versions WHERE skill_id = ? AND version = ?",
        )
        .bind(id)
        .bind(target)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((body, fm)) = v else {
            return Err(StoreError::Invalid(format!(
                "version \"{target}\" not found for this skill"
            )));
        };
        if skill.latest_version == target {
            return Err(StoreError::Invalid(format!(
                "skill is already serving version \"{target}\""
            )));
        }
        let fields = fields_from_frontmatter(&json_map(Some(fm)), &body);
        write_served(&mut tx, id, &fields, target).await?;
        bump_tx(&mut tx, Bump::Patch, false).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Delete a skill, its versions, files and the blobs only it referenced.
    pub async fn delete_skill(&self, id: &str) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let blobs: Vec<(String,)> = sqlx::query_as(
            "SELECT DISTINCT f.blob_id FROM skill_files f JOIN skill_versions v ON v.id = f.skill_version_id
             WHERE v.skill_id = ? AND f.blob_id IS NOT NULL",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        let r = sqlx::query("DELETE FROM skills WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        if r.rows_affected() == 0 {
            return Ok(false);
        }
        for (b,) in blobs {
            sqlx::query(
                "DELETE FROM skill_file_blobs WHERE id = ?
                 AND NOT EXISTS (SELECT 1 FROM skill_files WHERE blob_id = ?)",
            )
            .bind(&b)
            .bind(&b)
            .execute(&mut *tx)
            .await?;
        }
        bump_tx(&mut tx, Bump::Major, false).await?;
        tx.commit().await?;
        Ok(true)
    }

    pub async fn set_config_hash(&self, id: &str, hash: &str) -> Result<()> {
        sqlx::query("UPDATE skills SET config_hash = ? WHERE id = ?")
            .bind(hash)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Bytes of a stored (text/dataurl/upload) file.
    pub async fn file_content(&self, f: &SkillFile) -> Result<Vec<u8>> {
        match &f.blob_id {
            Some(b) => self
                .blob_data(b)
                .await?
                .ok_or_else(|| StoreError::NotFound(format!("blob {b}"))),
            None => Err(StoreError::NotFound(format!(
                "no stored content for file {}",
                f.path
            ))),
        }
    }
}

async fn bump_tx(tx: &mut Transaction<'_, Sqlite>, bump: Bump, first_skill: bool) -> Result<()> {
    let cur: Option<(String,)> = sqlx::query_as("SELECT value FROM skills_repo_meta WHERE key = ?")
        .bind(ALL_SKILLS_VERSION_KEY)
        .fetch_optional(&mut **tx)
        .await?;
    let next = next_all_skills_version(
        cur.as_ref().map(|(v,)| v.as_str()).unwrap_or("0.0.0"),
        bump,
        first_skill,
    )?;
    sqlx::query(
        "INSERT INTO skills_repo_meta (key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(ALL_SKILLS_VERSION_KEY)
    .bind(next)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn write_served(
    tx: &mut Transaction<'_, Sqlite>,
    id: &str,
    f: &SkillFields,
    version: &str,
) -> Result<()> {
    sqlx::query(
        "UPDATE skills SET description = ?, license = ?, compatibility = ?, metadata = ?, extra_frontmatter = ?,
            allowed_tools = ?, skill_md_body = ?, latest_version = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&f.description)
    .bind(&f.license)
    .bind(&f.compatibility)
    .bind(serde_json::to_string(&f.metadata)?)
    .bind(serde_json::to_string(&f.extra_frontmatter)?)
    .bind(&f.allowed_tools)
    .bind(&f.skill_md_body)
    .bind(version)
    .bind(now_rfc3339())
    .bind(id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn insert_version(
    tx: &mut Transaction<'_, Sqlite>,
    skill_id: &str,
    version: &str,
    f: &SkillFields,
) -> Result<String> {
    let id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO skill_versions (id, skill_id, version, skill_md_body, frontmatter_snapshot, created_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(skill_id)
    .bind(version)
    .bind(&f.skill_md_body)
    .bind(serde_json::to_string(&frontmatter_snapshot(f))?)
    .bind(now_rfc3339())
    .execute(&mut **tx)
    .await?;
    Ok(id)
}

/// Create the version's file rows. Inline content (text/dataurl) becomes a new
/// blob; `blob_id` references (uploads, unchanged files) are reused after
/// checking they exist and belong to no other skill.
async fn insert_files(
    tx: &mut Transaction<'_, Sqlite>,
    skill_id: &str,
    version_id: &str,
    files: &[SkillFileInput],
) -> Result<()> {
    let inv = |m: String| StoreError::Invalid(m);
    let mut seen = std::collections::HashSet::new();
    for f in files {
        let path = f.path.trim().to_string();
        validate_file_path(&path).map_err(inv)?;
        if !seen.insert(path.clone()) {
            return Err(inv(format!("duplicate file path {path}")));
        }
        let blob_ref = f
            .blob_id
            .as_ref()
            .map(|b| b.trim().to_string())
            .filter(|b| !b.is_empty());
        if f.storage_key.as_ref().is_some_and(|k| !k.trim().is_empty()) {
            return Err(inv(format!(
                "file \"{path}\": storage_key references need object storage, which is not configured; use blob_id"
            )));
        }
        let mut mime = f.mime_type.clone();
        let mut source_url = None;
        let mut data: Option<Vec<u8>> = None;
        match f.source_type.as_str() {
            SOURCE_URL => {
                let u = f.source_url.clone().unwrap_or_default();
                let ok = (u.starts_with("http://") || u.starts_with("https://"))
                    && u.split("://")
                        .nth(1)
                        .is_some_and(|h| !h.is_empty() && !h.starts_with('/'));
                if !ok {
                    return Err(inv("source_url must be an http or https URL".into()));
                }
                source_url = Some(u);
            }
            SOURCE_TEXT => match f.content.as_ref().filter(|c| !c.is_empty()) {
                Some(c) => data = Some(c.clone().into_bytes()),
                None if blob_ref.is_some() => {}
                None => {
                    return Err(inv(
                        "text source_type requires content or an existing file reference".into(),
                    ));
                }
            },
            SOURCE_DATAURL => match f.dataurl.as_ref().filter(|d| !d.trim().is_empty()) {
                Some(d) => {
                    let (bytes, m) = decode_data_url(d).map_err(inv)?;
                    if mime.is_empty() {
                        mime = m;
                    }
                    data = Some(bytes);
                }
                None if blob_ref.is_some() => {}
                None => {
                    return Err(inv(
                        "dataurl source_type requires dataurl or an existing file reference".into(),
                    ));
                }
            },
            SOURCE_UPLOAD => {
                if blob_ref.is_none() {
                    return Err(inv("upload source_type requires blob_id".into()));
                }
            }
            _ => {
                return Err(inv(
                    "skill file source_type must be one of url, dataurl, text, or upload".into(),
                ));
            }
        }
        if data.as_ref().is_some_and(|d| d.len() > MAX_FILE_SIZE) {
            return Err(inv(format!(
                "file \"{path}\" content exceeds maximum size of {MAX_FILE_SIZE} bytes"
            )));
        }
        let (blob_id, size) = match (&f.source_type[..], data, blob_ref) {
            (SOURCE_URL, _, _) => (None, 0i64),
            (_, Some(bytes), _) => {
                let id = uuid::Uuid::new_v4().to_string();
                sqlx::query("INSERT INTO skill_file_blobs (id, data, created_at) VALUES (?, ?, ?)")
                    .bind(&id)
                    .bind(&bytes)
                    .bind(now_rfc3339())
                    .execute(&mut **tx)
                    .await?;
                (Some(id), bytes.len() as i64)
            }
            (_, None, Some(b)) => {
                let len: Option<(i64,)> =
                    sqlx::query_as("SELECT length(data) FROM skill_file_blobs WHERE id = ?")
                        .bind(&b)
                        .fetch_optional(&mut **tx)
                        .await?;
                let Some((len,)) = len else {
                    return Err(inv(format!("blob_id \"{b}\" does not exist")));
                };
                let (foreign,): (i64,) = sqlx::query_as(
                    "SELECT COUNT(*) FROM skill_files f JOIN skill_versions v ON v.id = f.skill_version_id
                     WHERE f.blob_id = ? AND v.skill_id <> ?",
                )
                .bind(&b)
                .bind(skill_id)
                .fetch_one(&mut **tx)
                .await?;
                if foreign > 0 {
                    return Err(inv(format!(
                        "blob_id \"{b}\" is already bound to another skill"
                    )));
                }
                (Some(b), len)
            }
            _ => (None, 0),
        };
        if mime.is_empty() {
            mime = match f.source_type.as_str() {
                SOURCE_TEXT => "text/plain".into(),
                _ => "application/octet-stream".into(),
            };
        }
        let now = now_rfc3339();
        sqlx::query(
            "INSERT INTO skill_files (id, skill_version_id, path, source_type, source_url, blob_id, mime_type,
                file_size_bytes, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(version_id)
        .bind(&path)
        .bind(&f.source_type)
        .bind(source_url)
        .bind(blob_id)
        .bind(&mime)
        .bind(size)
        .bind(&now)
        .bind(&now)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn store() -> SkillStore {
        let pool = crate::db::open_memory().await.unwrap();
        SkillStore::ensure_schema(&pool).await.unwrap();
        SkillStore::new(pool)
    }

    fn fields(desc: &str) -> SkillFields {
        SkillFields {
            description: desc.into(),
            skill_md_body: "# Body\n".into(),
            ..Default::default()
        }
    }

    fn text(path: &str, c: &str) -> SkillFileInput {
        SkillFileInput {
            path: path.into(),
            source_type: "text".into(),
            content: Some(c.into()),
            ..Default::default()
        }
    }

    #[test]
    fn semver_and_names() {
        assert!(validate_version("1.2.3").is_ok());
        assert!(validate_version("1.2.3-beta.1").is_ok());
        assert!(validate_version("01.2.3").is_err());
        assert!(validate_version("1.2").is_err());
        assert!(validate_version(" 1.2.3").is_err());
        assert!(validate_increment("1.2.3", "1.2.3").is_err());
        assert!(validate_increment("1.2.3", "1.2.3-rc").is_ok());
        assert!(validate_increment("3.0.0", "2.9.9").is_err());
        assert!(validate_name("review-migrations").is_ok());
        assert!(validate_name("Bad").is_err());
        assert!(validate_name("a--b").is_err());
        assert!(validate_name("-a").is_err());
        assert!(validate_name("all").is_err());
        assert!(validate_file_path("a/../b").is_err());
        assert!(validate_file_path("/abs").is_err());
        assert!(validate_file_path("refs/x.md").is_ok());
        assert_eq!(
            next_all_skills_version("0.0.0", Bump::Minor, true).unwrap(),
            "1.0.0"
        );
        assert_eq!(
            next_all_skills_version("1.2.3", Bump::Major, false).unwrap(),
            "2.0.0"
        );
    }

    #[test]
    fn compose_frontmatter() {
        let s = Skill {
            name: "x".into(),
            description: "say \"hi\"".into(),
            license: Some("MIT".into()),
            metadata: [("owner".to_string(), "me".to_string())].into(),
            extra_frontmatter: json!({"tags": ["a", 1], "nested": {"b": true, "a": 1.5}})
                .as_object()
                .unwrap()
                .clone(),
            skill_md_body: "Body".into(),
            ..Default::default()
        };
        assert_eq!(
            compose_skill_md(&s),
            "---\nname: \"x\"\ndescription: \"say \\\"hi\\\"\"\nlicense: \"MIT\"\nnested:\n  a: 1.5\n  b: true\ntags:\n  - \"a\"\n  - 1\nmetadata:\n  owner: me\n---\nBody"
        );
    }

    #[tokio::test]
    async fn lifecycle_versions_blobs_and_all_skills() {
        let s = store().await;
        let a = s
            .create_skill(
                "alpha",
                &fields("A"),
                "1.0.0",
                &[text("refs/a.md", "hello")],
                None,
            )
            .await
            .unwrap();
        assert_eq!(s.all_skills_version().await.unwrap(), "1.0.0");
        assert_eq!(a.files.len(), 1);
        assert_eq!(a.files[0].file_size_bytes, 5);
        let blob = a.files[0].blob_id.clone().unwrap();
        assert!(matches!(
            s.create_skill("alpha", &fields("A"), "1.0.0", &[], None)
                .await,
            Err(StoreError::Conflict(_))
        ));
        // Save without serving: served snapshot unchanged, file reused by blob_id.
        let reuse = SkillFileInput {
            path: "refs/a.md".into(),
            source_type: "text".into(),
            blob_id: Some(blob.clone()),
            ..Default::default()
        };
        s.update_skill(
            &a.id,
            &fields("A2"),
            "1.1.0",
            false,
            std::slice::from_ref(&reuse),
        )
        .await
        .unwrap();
        let got = s.get_skill(&a.id).await.unwrap().unwrap();
        assert_eq!(
            (got.latest_version.as_str(), got.description.as_str()),
            ("1.0.0", "A")
        );
        assert_eq!(got.highest_version, "1.1.0");
        assert_eq!(s.all_skills_version().await.unwrap(), "1.0.0");
        // Going below the highest created version is rejected.
        assert!(matches!(
            s.update_skill(&a.id, &fields("A3"), "1.0.5", true, &[])
                .await,
            Err(StoreError::Invalid(_))
        ));
        // Serve a minor bump.
        s.update_skill(&a.id, &fields("A3"), "1.2.0", true, &[reuse])
            .await
            .unwrap();
        let got = s.get_skill(&a.id).await.unwrap().unwrap();
        assert_eq!(got.description, "A3");
        assert_eq!(got.files[0].blob_id.as_deref(), Some(blob.as_str()));
        assert_eq!(s.all_skills_version().await.unwrap(), "1.1.0");
        // Shift back to 1.0.0.
        s.shift_version(&a.id, "1.0.0").await.unwrap();
        let got = s.get_skill(&a.id).await.unwrap().unwrap();
        assert_eq!(
            (got.latest_version.as_str(), got.description.as_str()),
            ("1.0.0", "A")
        );
        assert_eq!(s.all_skills_version().await.unwrap(), "1.1.1");
        let (vs, total) = s
            .list_versions(&a.id, &ListParams::default())
            .await
            .unwrap();
        assert_eq!((vs.len(), total), (3, 3));
        let (vs, _) = s
            .list_versions(
                &a.id,
                &ListParams {
                    search: "1.2".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(vs[0].version, "1.2.0");
        let (list, total) = s.list_skills(&ListParams::default()).await.unwrap();
        assert_eq!(
            (total, list[0].file_count, list[0].skill_md_body.as_str()),
            (1, 1, "")
        );
        // Another skill may not steal the blob.
        assert!(matches!(
            s.create_skill(
                "beta",
                &fields("B"),
                "1.0.0",
                &[SkillFileInput {
                    path: "x".into(),
                    source_type: "upload".into(),
                    blob_id: Some(blob.clone()),
                    ..Default::default()
                }],
                None
            )
            .await,
            Err(StoreError::Invalid(_))
        ));
        assert!(s.delete_skill(&a.id).await.unwrap());
        assert!(s.blob_data(&blob).await.unwrap().is_none());
        assert_eq!(s.all_skills_version().await.unwrap(), "2.0.0");
        // Orphan uploads are reaped only with force (grace period).
        let orphan = s.create_blob(b"x").await.unwrap();
        assert_eq!(s.cleanup_orphan_blobs(false).await.unwrap(), 0);
        assert_eq!(s.cleanup_orphan_blobs(true).await.unwrap(), 1);
        assert!(s.blob_data(&orphan).await.unwrap().is_none());
    }

    #[test]
    fn data_urls() {
        let (d, m) = decode_data_url("data:text/plain;base64,aGk=").unwrap();
        assert_eq!((d.as_slice(), m.as_str()), (b"hi".as_slice(), "text/plain"));
        assert!(decode_data_url("data:text/plain,hi").is_err());
    }
}
