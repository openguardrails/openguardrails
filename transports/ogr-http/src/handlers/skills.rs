//! Skills Repository management API (Bifrost `handlers/skills.go`) and the
//! `skills_registry` reconciliation from config.json (`lib/config_skills.go`).
//!
//! Files are stored as DB blobs (Bifrost's fallback when no object store is
//! configured), so uploads answer with a `blob_id` and `storage_key` is not
//! accepted. Public serving (marketplaces, git, zips) is in `skills_serving`.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;

use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::HeaderMap,
    routing::{get, post},
};
use ogr_framework::configstore::{StoreError, secret};
use ogr_framework::skillstore::{
    self, Bump, ListParams, MAX_FILE_SIZE, SkillFields, SkillFileInput, SkillStore,
};
use serde_json::{Map, Value, json};

use super::config::{ApiErr, ApiResult, err, ok};
use crate::state::SharedState;

type Q = Query<HashMap<String, String>>;

/// Request bodies may carry inline/data-URL files and uploads (50 MB each).
const SKILLS_BODY_LIMIT: usize = 4 * MAX_FILE_SIZE;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/skills/files/upload", post(upload_file))
        .route(
            "/api/skills/files/orphans",
            axum::routing::delete(cleanup_orphans),
        )
        .route(
            "/api/skills/all/version",
            get(get_all_version).put(bump_all_version),
        )
        .route("/api/skills", get(list_skills).post(create_skill))
        .route(
            "/api/skills/{id}",
            get(get_skill).put(update_skill).delete(delete_skill),
        )
        .route("/api/skills/{id}/versions", get(list_versions))
        .route("/api/skills/{id}/shift-version", post(shift_version))
        .layer(DefaultBodyLimit::max(SKILLS_BODY_LIMIT))
        .merge(super::skills_serving::routes())
}

pub fn store(state: &SharedState) -> SkillStore {
    SkillStore::new(state.db.clone())
}

/// Create the skills tables and reconcile `skills_registry` from config.json.
pub async fn bootstrap(state: &SharedState) -> anyhow::Result<()> {
    SkillStore::ensure_schema(&state.db).await?;
    if let Some(reg) = state
        .config
        .as_ref()
        .and_then(|c| c.raw.get("skills_registry"))
    {
        reconcile_registry(&store(state), reg).await;
    }
    Ok(())
}

fn store_err(e: StoreError) -> ApiErr {
    match e {
        StoreError::Invalid(m) => err(400, m),
        StoreError::Conflict(m) => err(409, m),
        StoreError::NotFound(_) => err(404, "skill not found"),
        other => ApiErr::from(other),
    }
}

// ================================================================ requests

#[derive(Debug, Default, serde::Deserialize, serde::Serialize)]
struct SkillRequest {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    license: Option<String>,
    #[serde(default)]
    compatibility: Option<String>,
    #[serde(default)]
    metadata: Option<BTreeMap<String, String>>,
    #[serde(default)]
    extra_frontmatter: Option<Map<String, Value>>,
    #[serde(default)]
    allowed_tools: Option<String>,
    #[serde(default)]
    skill_md_body: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    files: Vec<SkillFileInput>,
    #[serde(default)]
    serve: Option<bool>,
}

impl SkillRequest {
    fn fields(&self) -> SkillFields {
        SkillFields {
            description: self.description.clone(),
            license: self.license.clone(),
            compatibility: self.compatibility.clone(),
            metadata: self.metadata.clone().unwrap_or_default(),
            extra_frontmatter: self.extra_frontmatter.clone().unwrap_or_default(),
            allowed_tools: self.allowed_tools.clone(),
            skill_md_body: self.skill_md_body.clone(),
        }
    }
}

fn parse_request(body: &Bytes) -> Result<SkillRequest, ApiErr> {
    serde_json::from_slice(body).map_err(|_| err(400, "invalid request body"))
}

/// Handler-level validation (Bifrost `validateSkillRequest`); errors joined by `; `.
fn validate_request(r: &SkillRequest, validate_name: bool) -> Result<(), ApiErr> {
    let mut errs = Vec::new();
    if validate_name && let Err(e) = skillstore::validate_name(&r.name) {
        errs.push(e);
    }
    if r.description.is_empty() {
        errs.push("description is required".to_string());
    } else if r.description.len() > 1024 {
        errs.push("description must be at most 1024 characters".into());
    }
    if r.skill_md_body.trim().is_empty() {
        errs.push("skill_md_body is required and must not be empty".into());
    }
    if let Err(e) = skillstore::validate_version(&r.version) {
        errs.push(e);
    }
    if let Some(extra) = &r.extra_frontmatter {
        for k in extra.keys() {
            if skillstore::is_reserved_frontmatter(k) {
                errs.push(format!(
                    "extra_frontmatter key \"{k}\" is reserved and cannot be used"
                ));
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    for (i, f) in r.files.iter().enumerate() {
        let p = format!("files[{i}]");
        if f.path.is_empty() {
            errs.push(format!("{p}: path is required"));
        }
        if f.source_type.is_empty() {
            errs.push(format!("{p}: source_type is required"));
        }
        if !f.path.is_empty() {
            if !seen.insert(f.path.trim().to_string()) {
                errs.push(format!("{p}: duplicate file path {}", f.path));
            }
            if let Err(e) = skillstore::validate_file_path(&f.path) {
                errs.push(format!("{p}: {e}"));
            }
        }
        let has_ref = f.blob_id.is_some() || f.storage_key.is_some();
        let empty = |v: &Option<String>| v.as_ref().is_none_or(|s| s.is_empty());
        match f.source_type.as_str() {
            skillstore::SOURCE_URL => match &f.source_url {
                Some(u) if !u.is_empty() => {
                    if !u.starts_with("http://") && !u.starts_with("https://") {
                        errs.push(format!(
                            "{p}: source_url must start with http:// or https://"
                        ));
                    }
                }
                _ => errs.push(format!("{p}: source_url is required for url source type")),
            },
            skillstore::SOURCE_TEXT => {
                if empty(&f.content) && !has_ref {
                    errs.push(format!(
                        "{p}: content or an existing file reference is required for text source type"
                    ));
                }
            }
            skillstore::SOURCE_DATAURL => {
                if empty(&f.dataurl) && !has_ref {
                    errs.push(format!(
                        "{p}: dataurl or an existing file reference is required for dataurl source type"
                    ));
                } else if let Some(d) = f.dataurl.as_ref().filter(|d| !d.is_empty())
                    && (!d.starts_with("data:") || !d.contains(";base64,"))
                {
                    errs.push(format!(
                        "{p}: dataurl must be a valid data URL (data:...;base64,...)"
                    ));
                }
            }
            skillstore::SOURCE_UPLOAD => {
                if !has_ref {
                    errs.push(format!(
                        "{p}: storage_key or blob_id is required for upload source type"
                    ));
                }
            }
            "" => {}
            other => errs.push(format!("{p}: unknown source_type {other}")),
        }
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(err(400, errs.join("; ")))
    }
}

/// Live URL files: infer MIME with a HEAD request (warn and fall back to
/// `application/octet-stream`); other files without a MIME get one from the path.
async fn infer_mime_types(files: &mut [SkillFileInput]) {
    for f in files.iter_mut() {
        if f.source_type == skillstore::SOURCE_URL {
            let url = f.source_url.clone().unwrap_or_default();
            f.mime_type = match head_mime(&url).await {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!(path = %f.path, %e, "skills: could not infer MIME from URL");
                    "application/octet-stream".into()
                }
            };
        } else if f.mime_type.is_empty() && f.source_type != skillstore::SOURCE_DATAURL {
            f.mime_type = mime_guess::from_path(&f.path)
                .first()
                .map(|m| m.essence_str().to_string())
                .unwrap_or_default();
        }
    }
}

// ============================================================ outbound URLs

fn ip_is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || o[0] == 0
                || (o[0] == 100 && (64..128).contains(&o[1]))
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
                || o[0] >= 240)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return ip_is_public(IpAddr::V4(v4));
            }
            let s = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80)
        }
    }
}

/// HTTP client pinned to a vetted public address of the URL's host (SSRF guard:
/// no private/loopback/link-local targets, no redirects).
async fn safe_client(raw: &str) -> Result<(reqwest::Client, reqwest::Url), String> {
    let url = reqwest::Url::parse(raw).map_err(|e| format!("invalid URL: {e}"))?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(format!("blocked non-HTTP(S) scheme: {}", url.scheme()));
    }
    let host = url.host_str().ok_or("URL has no host")?.to_string();
    let port = url.port_or_known_default().unwrap_or(80);
    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|e| format!("resolve {host}: {e}"))?
        .collect();
    let addr = addrs
        .iter()
        .copied()
        .find(|a| ip_is_public(a.ip()))
        .filter(|_| addrs.iter().all(|a| ip_is_public(a.ip())))
        .ok_or_else(|| format!("blocked non-public address for host {host}"))?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .resolve(&host, addr)
        .build()
        .map_err(|e| e.to_string())?;
    Ok((client, url))
}

async fn head_mime(raw: &str) -> Result<String, String> {
    let (client, url) = safe_client(raw).await?;
    let resp = client.head(url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HEAD returned status {}", resp.status().as_u16()));
    }
    resp.headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(';').next().unwrap_or("").trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| "HEAD response did not include Content-Type".into())
}

/// Fetch a URL-sourced skill file (SSRF-guarded, 50 MB cap).
pub async fn fetch_url_safe(raw: &str) -> Result<Vec<u8>, String> {
    let (client, url) = safe_client(raw).await?;
    let mut resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("fetch: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("URL returned status {}", resp.status().as_u16()));
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        out.extend_from_slice(&chunk);
        if out.len() > MAX_FILE_SIZE {
            return Err(format!(
                "response exceeds {} MB size limit",
                MAX_FILE_SIZE / (1024 * 1024)
            ));
        }
    }
    Ok(out)
}

/// The configured public marketplace base URL (`client_config.skills_external_client_url`),
/// resolved (`env.VAR`) and validated; `None` disables marketplace serving.
pub fn external_url(state: &SharedState) -> Option<String> {
    let cc = state.store.client_config();
    let raw = secret::resolve(&secret::to_raw(cc.get("skills_external_client_url")?));
    let v = raw.trim().trim_end_matches('/').to_string();
    let url = reqwest::Url::parse(&v).ok()?;
    ((url.scheme() == "http" || url.scheme() == "https") && url.host_str().is_some()).then_some(v)
}

// ================================================================ handlers

async fn get_all_version(State(state): State<SharedState>) -> ApiResult {
    let v = store(&state).all_skills_version().await.map_err(|e| {
        tracing::error!(error = %e, "failed to get all-skills version");
        err(500, "failed to get all-skills version")
    })?;
    ok(json!({ "version": v }))
}

async fn bump_all_version(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let v: Value = serde_json::from_slice(&body).map_err(|_| err(400, "invalid request body"))?;
    let raw = v
        .get("bump")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let bump = Bump::parse(&raw).ok_or_else(|| {
        err(
            400,
            format!("unsupported all-skills version bump \"{raw}\""),
        )
    })?;
    let v = store(&state)
        .bump_all_skills_version(bump)
        .await
        .map_err(store_err)?;
    ok(json!({ "version": v }))
}

async fn create_skill(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let mut r = parse_request(&body)?;
    validate_request(&r, true)?;
    infer_mime_types(&mut r.files).await;
    let skill = store(&state)
        .create_skill(&r.name, &r.fields(), &r.version, &r.files, None)
        .await
        .map_err(|e| match e {
            StoreError::Conflict(_) => err(409, "a skill with this name already exists"),
            other => store_err(other),
        })?;
    ok(json!({ "skill": skill }))
}

fn sort_params(q: &HashMap<String, String>, allowed: &[&str]) -> (String, String) {
    let sort = q
        .get("sort_by")
        .filter(|s| allowed.contains(&s.as_str()))
        .cloned()
        .unwrap_or_else(|| "created_at".into());
    let order = q
        .get("order")
        .map(|o| o.to_lowercase())
        .filter(|o| o == "asc" || o == "desc")
        .unwrap_or_else(|| "desc".into());
    (sort, order)
}

fn int_param(q: &HashMap<String, String>, k: &str) -> Option<i64> {
    q.get(k).and_then(|v| v.parse::<i64>().ok())
}

async fn list_skills(State(state): State<SharedState>, Query(q): Q) -> ApiResult {
    let (sort_by, order) = sort_params(&q, &["name", "updated_at", "created_at"]);
    let limit = int_param(&q, "limit")
        .filter(|n| *n > 0)
        .map(|n| n.min(100))
        .unwrap_or(50);
    let offset = int_param(&q, "offset").filter(|n| *n >= 0).unwrap_or(0);
    let (skills, total) = store(&state)
        .list_skills(&ListParams {
            search: q.get("search").cloned().unwrap_or_default(),
            sort_by,
            order,
            limit,
            offset,
        })
        .await
        .map_err(store_err)?;
    ok(json!({ "skills": skills, "total": total, "limit": limit, "offset": offset }))
}

async fn get_skill(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Query(q): Q,
) -> ApiResult {
    let s = store(&state);
    let Some(mut skill) = s.get_skill(&id).await.map_err(store_err)? else {
        return Err(err(404, "skill not found"));
    };
    if let Some(ver) = q.get("version").filter(|v| !v.is_empty()) {
        let Some(found) = s.get_version(&id, ver).await.map_err(store_err)? else {
            return Err(err(404, format!("version \"{ver}\" not found")));
        };
        skill.set_fields(skillstore::fields_from_frontmatter(
            &found.frontmatter_snapshot,
            &found.skill_md_body,
        ));
        skill.latest_version = found.version;
        skill.file_count = found.files.len() as i64;
        skill.files = found.files;
    }
    ok(json!({ "skill": skill }))
}

async fn list_versions(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Query(q): Q,
) -> ApiResult {
    let (sort_by, order) = sort_params(&q, &["version", "created_at"]);
    let limit = int_param(&q, "limit")
        .filter(|n| *n > 0)
        .map(|n| n.min(100))
        .unwrap_or(25);
    let offset = int_param(&q, "offset").filter(|n| *n >= 0).unwrap_or(0);
    let (versions, total) = store(&state)
        .list_versions(
            &id,
            &ListParams {
                search: q
                    .get("search")
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default(),
                sort_by,
                order,
                limit,
                offset,
            },
        )
        .await
        .map_err(store_err)?;
    ok(json!({ "versions": versions, "total": total, "limit": limit, "offset": offset }))
}

async fn shift_version(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let v: Value = serde_json::from_slice(&body).map_err(|_| err(400, "invalid request body"))?;
    let target = v.get("version").and_then(Value::as_str).unwrap_or("");
    if target.is_empty() {
        return Err(err(400, "version is required"));
    }
    let s = store(&state);
    s.shift_version(&id, target).await.map_err(store_err)?;
    match s.get_skill(&id).await.map_err(store_err)? {
        Some(skill) => ok(json!({ "skill": skill })),
        None => Err(err(500, "version shifted but failed to reload skill")),
    }
}

async fn update_skill(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    let mut r = parse_request(&body)?;
    validate_request(&r, false)?;
    infer_mime_types(&mut r.files).await;
    let s = store(&state);
    if s.get_skill(&id).await.map_err(store_err)?.is_none() {
        return Err(err(404, "skill not found"));
    }
    let serve = r.serve.unwrap_or(true);
    s.update_skill(&id, &r.fields(), &r.version, serve, &r.files)
        .await
        .map_err(|e| match e {
            StoreError::Conflict(_) => err(
                409,
                format!(
                    "version {} already exists for this skill; provide a new version",
                    r.version
                ),
            ),
            other => store_err(other),
        })?;
    match s.get_skill(&id).await.map_err(store_err)? {
        Some(skill) => ok(json!({ "skill": skill })),
        None => Err(err(500, "skill updated but failed to reload skill")),
    }
}

async fn delete_skill(State(state): State<SharedState>, Path(id): Path<String>) -> ApiResult {
    if !store(&state).delete_skill(&id).await.map_err(store_err)? {
        return Err(err(404, "skill not found"));
    }
    ok(json!({ "message": "skill deleted successfully" }))
}

async fn cleanup_orphans(State(state): State<SharedState>, Query(q): Q) -> ApiResult {
    let force = q.get("force").is_some_and(|f| f == "true");
    let n = store(&state)
        .cleanup_orphan_blobs(force)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "failed to cleanup orphan skill files");
            err(500, "failed to cleanup orphan files")
        })?;
    ok(json!({
        "deleted_db_blobs": n,
        "deleted_storage_objects": 0,
        "object_storage_configured": false,
        "message": "orphan skill files cleaned up successfully",
    }))
}

/// POST /api/skills/files/upload — multipart `file` (+ optional `path`);
/// stored as a blob to attach later with `{"source_type":"upload","blob_id":…}`.
async fn upload_file(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let ct = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let parts =
        parse_multipart(ct, &body).ok_or_else(|| err(400, "invalid multipart form data"))?;
    let path = parts
        .iter()
        .find(|p| p.name == "path" && p.filename.is_none())
        .map(|p| String::from_utf8_lossy(&p.data).to_string())
        .unwrap_or_default();
    let files: Vec<&Part> = parts.iter().filter(|p| p.name == "file").collect();
    let file = match files.as_slice() {
        [] => return Err(err(400, "file is required")),
        [f] => *f,
        _ => return Err(err(400, "only one file is allowed per upload request")),
    };
    let filename = file.filename.clone().unwrap_or_default();
    let path = if path.is_empty() {
        filename.clone()
    } else {
        path
    };
    skillstore::validate_file_path(&path).map_err(|e| err(400, e))?;
    if file.data.len() > MAX_FILE_SIZE {
        return Err(err(413, "file exceeds 50 MB upload limit"));
    }
    let mime = file
        .content_type
        .clone()
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| "application/octet-stream".into());
    let blob_id = store(&state).create_blob(&file.data).await.map_err(|e| {
        tracing::error!(error = %e, "failed to store file blob");
        err(500, "failed to store uploaded file")
    })?;
    ok(json!({
        "upload_id": uuid::Uuid::new_v4().to_string(),
        "blob_id": blob_id,
        "path": path,
        "filename": filename,
        "mime_type": mime,
        "file_size_bytes": file.data.len(),
    }))
}

// =============================================================== multipart

pub(crate) struct Part {
    pub(crate) name: String,
    pub(crate) filename: Option<String>,
    pub(crate) content_type: Option<String>,
    pub(crate) data: Vec<u8>,
}

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    (from..=hay.len() - needle.len()).find(|&i| &hay[i..i + needle.len()] == needle)
}

fn header_param(h: &str, key: &str) -> Option<String> {
    h.split(';').map(str::trim).find_map(|p| {
        let (k, v) = p.split_once('=')?;
        k.trim()
            .eq_ignore_ascii_case(key)
            .then(|| v.trim().trim_matches('"').to_string())
    })
}

/// Minimal `multipart/form-data` parser (single request, in memory).
pub(crate) fn parse_multipart(content_type: &str, body: &[u8]) -> Option<Vec<Part>> {
    if !content_type
        .to_ascii_lowercase()
        .starts_with("multipart/form-data")
    {
        return None;
    }
    let boundary = header_param(content_type, "boundary")?;
    let delim = format!("--{boundary}").into_bytes();
    let mut pos = find(body, &delim, 0)? + delim.len();
    let mut parts = Vec::new();
    loop {
        if body.get(pos..pos + 2) == Some(b"--") {
            break;
        }
        // Skip the CRLF after the boundary line.
        if body.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        }
        let head_end = find(body, b"\r\n\r\n", pos)?;
        let head = String::from_utf8_lossy(&body[pos..head_end]).to_string();
        let data_start = head_end + 4;
        let mut next_delim = b"\r\n".to_vec();
        next_delim.extend_from_slice(&delim);
        let data_end = find(body, &next_delim, data_start)?;
        let (mut name, mut filename, mut ctype) = (String::new(), None, None);
        for line in head.split("\r\n") {
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            if k.trim().eq_ignore_ascii_case("content-disposition") {
                name = header_param(v, "name").unwrap_or_default();
                filename = header_param(v, "filename");
            } else if k.trim().eq_ignore_ascii_case("content-type") {
                ctype = Some(v.trim().to_string());
            }
        }
        parts.push(Part {
            name,
            filename,
            content_type: ctype,
            data: body[data_start..data_end].to_vec(),
        });
        pos = data_end + next_delim.len();
    }
    Some(parts)
}

// ========================================================= config.json seed

/// Reconcile `skills_registry` entries (create, or save-and-serve a new
/// version when the entry changed). Unchanged entries are skipped by hash;
/// errors are logged per skill and never fail startup (like Bifrost).
pub async fn reconcile_registry(store: &SkillStore, reg: &Value) {
    if reg.get("enabled").and_then(Value::as_bool) == Some(false) {
        return;
    }
    let Some(entries) = reg.get("skills").and_then(Value::as_array) else {
        return;
    };
    let mut names = std::collections::HashSet::new();
    for e in entries {
        let n = e.get("name").and_then(Value::as_str).unwrap_or("");
        if !names.insert(n) {
            tracing::error!(
                name = n,
                "skills_registry: duplicate skill name in config — skipping entire skills_registry reconciliation"
            );
            return;
        }
    }
    for e in entries {
        let name = e
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if let Err(msg) = reconcile_one(store, e).await {
            tracing::error!(skill = %name, error = %msg, "skills_registry: reconciliation failed");
        }
    }
}

async fn reconcile_one(store: &SkillStore, e: &Value) -> Result<(), String> {
    let s = |k: &str| e.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let opt = |k: &str| Some(s(k)).filter(|v| !v.is_empty());
    let name = s("name");
    let version = s("version");
    let hash = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        e.to_string().hash(&mut h);
        format!("{:016x}", h.finish())
    };
    let mut files = Vec::new();
    for f in e
        .get("files")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let fs = |k: &str| f.get(k).and_then(Value::as_str).map(String::from);
        let st = fs("source_type").unwrap_or_default();
        if st == skillstore::SOURCE_UPLOAD {
            return Err(format!(
                "source_type \"upload\" is not supported in config.json; use dataurl, text, or url instead (file \"{}\")",
                fs("path").unwrap_or_default()
            ));
        }
        files.push(SkillFileInput {
            path: fs("path").unwrap_or_default(),
            source_url: fs("url"),
            content: fs("content"),
            dataurl: fs("dataurl"),
            mime_type: if st == skillstore::SOURCE_TEXT {
                "text/plain".into()
            } else {
                String::new()
            },
            source_type: st,
            ..Default::default()
        });
    }
    infer_mime_types(&mut files).await;
    let fields = SkillFields {
        description: s("description"),
        license: opt("license"),
        compatibility: opt("compatibility"),
        allowed_tools: opt("allowed_tools"),
        metadata: e
            .get("metadata")
            .and_then(|m| serde_json::from_value(m.clone()).ok())
            .unwrap_or_default(),
        extra_frontmatter: e
            .get("extra_frontmatter")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
        skill_md_body: s("skill_md_body"),
    };
    let existing = store
        .get_skill_by_name(&name)
        .await
        .map_err(|e| format!("failed to look up existing skill: {e}"))?;
    match existing {
        None => {
            store
                .create_skill(&name, &fields, &version, &files, Some(&hash))
                .await
                .map_err(|e| format!("failed to create skill: {e}"))?;
            tracing::info!(skill = %name, %version, "skills_registry: created skill");
        }
        Some(cur) if cur.config_hash == hash => {}
        Some(cur) => {
            if cur.config_hash.is_empty() {
                tracing::warn!(skill = %name, "skills_registry: skill was created via API/dashboard; config.json is now managing it");
            }
            match store
                .update_skill(&cur.id, &fields, &version, true, &files)
                .await
            {
                Ok(()) => {
                    tracing::info!(skill = %name, %version, "skills_registry: updated skill");
                }
                Err(StoreError::Conflict(_)) => {
                    tracing::info!(skill = %name, %version, "skills_registry: version already exists, adopted by config");
                }
                Err(StoreError::Invalid(m)) if m.contains("already matches the latest version") => {
                    tracing::info!(skill = %name, %version, "skills_registry: version already exists, adopted by config");
                }
                Err(e) => {
                    return Err(format!(
                        "failed to update skill (check version \"{version}\" against latest): {e}"
                    ));
                }
            }
            store
                .set_config_hash(&cur.id, &hash)
                .await
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipart_parsing() {
        let body = b"--XyZ\r\nContent-Disposition: form-data; name=\"path\"\r\n\r\nrefs/a.txt\r\n--XyZ\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.txt\"\r\nContent-Type: text/plain\r\n\r\nline1\r\nline2\r\n--XyZ--\r\n";
        let parts = parse_multipart("multipart/form-data; boundary=XyZ", body).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].data, b"refs/a.txt");
        assert_eq!(parts[1].filename.as_deref(), Some("a.txt"));
        assert_eq!(parts[1].content_type.as_deref(), Some("text/plain"));
        assert_eq!(parts[1].data, b"line1\r\nline2");
        assert!(parse_multipart("application/json", body).is_none());
    }

    #[test]
    fn ssrf_guard() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "::1",
            "fd00::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(!ip_is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["1.1.1.1", "2606:4700::1111"] {
            assert!(ip_is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[tokio::test]
    async fn fetch_blocks_loopback() {
        let e = fetch_url_safe("http://127.0.0.1:9/x").await.unwrap_err();
        assert!(e.contains("blocked"), "{e}");
        assert!(fetch_url_safe("file:///etc/passwd").await.is_err());
    }
}

#[cfg(test)]
#[path = "skills_tests.rs"]
mod skills_tests;
