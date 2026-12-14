//! Public skills serving (Bifrost `handlers/skills_serving.go`): marketplace
//! catalogs and git repositories for Claude Code / Claude Desktop / Cowork and
//! Codex, zip downloads and single-file downloads. These routes carry no
//! credentials (the auth middleware lets `/api/skills/serve/*` through).
//!
//! * Downloads always work.
//! * Marketplace routes need `client_config.skills_external_client_url` (503
//!   otherwise) and the `git` binary on `PATH` (`is_git_available`).
//!
//! Git smart HTTP is served by `git upload-pack --stateless-rpc` against a
//! repository built with the `git` CLI from the skill corpus. Commits use a
//! fixed author and date, so the same corpus always yields the same commit and
//! the two requests of a clone (`info/refs`, `git-upload-pack`) agree. Built
//! repositories are cached per repo until the all-skills version changes
//! (every create/serve/shift/delete bumps it) or for at most one minute.
//!
//! Branding: plugins are `ogr-<skill>` and `ogr-all-skills`, the marketplace
//! is `ogr-skills`.

// Handlers answer early with a ready `Response` as the error value.
#![allow(clippy::result_large_err)]

use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use ogr_framework::skillstore::{self, Skill, SkillFile, SkillStore};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;

use super::config::err;
use super::skills::{external_url, fetch_url_safe, store};
use crate::state::SharedState;

pub const PLUGIN_PREFIX: &str = "ogr-";
pub const ALL_SKILLS_PLUGIN: &str = "ogr-all-skills";
const MARKETPLACE_NAME: &str = "ogr-skills";
const ALL_SKILLS_DESCRIPTION: &str = "All OpenGuardrails skills bundled in a single plugin.";
/// Cap on the total bytes of one generated git repository.
const MAX_REPO_SIZE: usize = 500 * 1024 * 1024;
const REPO_CACHE_TTL: Duration = Duration::from_secs(60);

pub fn routes() -> Router<SharedState> {
    let mut r = Router::new()
        .route(
            "/api/skills/serve/claude-code/.claude-plugin/marketplace.json",
            get(claude_marketplace),
        )
        .route(
            "/api/skills/serve/claude-code.git/info/refs",
            get(claude_marketplace_git),
        )
        .route(
            "/api/skills/serve/claude-code.git/git-upload-pack",
            post(claude_marketplace_git),
        )
        .route(
            "/api/skills/serve/codex/.agents/plugins/marketplace.json",
            get(codex_marketplace),
        )
        .route(
            "/api/skills/serve/codex/info/refs",
            get(codex_marketplace_git),
        )
        .route(
            "/api/skills/serve/codex/git-upload-pack",
            post(codex_marketplace_git),
        )
        .route("/api/skills/serve/all/download.zip", get(all_zip))
        .route(
            "/api/skills/serve/{skill_name}/download.zip",
            get(skill_zip),
        )
        .route(
            "/api/skills/serve/{skill_name}/files/{*filepath}",
            get(skill_file),
        );
    for harness in skillstore::HARNESSES {
        let base = format!("/api/skills/serve/{harness}/plugins/{{plugin}}");
        let h = harness.to_string();
        let h2 = h.clone();
        r = r
            .route(
                &format!("{base}/info/refs"),
                get(
                    move |s: State<SharedState>,
                          p: Path<String>,
                          q: Query<HashMap<String, String>>,
                          hd: HeaderMap| {
                        plugin_git(s, p, q, hd, Bytes::new(), h.clone(), false)
                    },
                ),
            )
            .route(
                &format!("{base}/git-upload-pack"),
                post(
                    move |s: State<SharedState>,
                          p: Path<String>,
                          q: Query<HashMap<String, String>>,
                          hd: HeaderMap,
                          b: Bytes| {
                        plugin_git(s, p, q, hd, b, h2.clone(), true)
                    },
                ),
            );
    }
    r
}

/// Whether the `git` binary is on `PATH` (checked once).
pub fn git_available() -> bool {
    static GIT: OnceLock<bool> = OnceLock::new();
    *GIT.get_or_init(|| {
        std::process::Command::new("git")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

fn unavailable(msg: &str) -> Response {
    err(503, msg).into_response()
}

/// Marketplace base URL, or the 503 Bifrost answers when it is not configured.
fn marketplace_base(state: &SharedState) -> Result<String, Response> {
    if !git_available() {
        return Err(unavailable(
            "skills marketplace disabled: git binary not found on PATH",
        ));
    }
    external_url(state).ok_or_else(|| {
        unavailable("skills marketplace disabled: configure skills_external_client_url")
    })
}

/// Corpus-wide serving gate: at most 4 repo builds / all-skills zips at once.
static CORPUS_GATE: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(4)));

fn corpus_slot() -> Result<tokio::sync::OwnedSemaphorePermit, Response> {
    CORPUS_GATE.clone().try_acquire_owned().map_err(|_| {
        let mut r = err(503, "skills serving is busy, retry shortly").into_response();
        r.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        r
    })
}

fn internal(msg: &str) -> Response {
    err(500, msg).into_response()
}

async fn served_skills(store: &SkillStore) -> Result<Vec<Skill>, Response> {
    store
        .list_skills(&skillstore::ListParams {
            sort_by: "name".into(),
            order: "asc".into(),
            limit: 10_000,
            ..Default::default()
        })
        .await
        .map(|(s, _)| s)
        .map_err(|e| {
            tracing::error!(error = %e, "failed to list skills for marketplace");
            internal("failed to list skills")
        })
}

// ============================================================ marketplaces

async fn marketplace_json(state: &SharedState, harness: &str) -> Result<Vec<u8>, Response> {
    let base = marketplace_base(state)?;
    let st = store(state);
    let skills = served_skills(&st).await?;
    let all_version = if skills.is_empty() {
        "0.0.0".to_string()
    } else {
        st.all_skills_version()
            .await
            .map_err(|_| internal("failed to get all-skills version"))?
    };
    let entry = |name: &str, description: &str, version: &str| {
        let mut p = json!({
            "name": name,
            "description": description,
            "version": version,
            "source": {
                "source": "url",
                "url": format!("{base}/api/skills/serve/{harness}/plugins/{name}"),
            },
        });
        if harness == "codex" {
            p["policy"] = json!({"installation": "AVAILABLE", "authentication": "ON_INSTALL"});
            p["category"] = json!("Productivity");
        }
        p
    };
    let mut plugins: Vec<Value> = skills
        .iter()
        .map(|s| {
            entry(
                &format!("{PLUGIN_PREFIX}{}", s.name),
                &s.description,
                &s.latest_version,
            )
        })
        .collect();
    if !skills.is_empty() {
        plugins.push(entry(
            ALL_SKILLS_PLUGIN,
            ALL_SKILLS_DESCRIPTION,
            &all_version,
        ));
    }
    let doc = if harness == "codex" {
        json!({
            "name": MARKETPLACE_NAME,
            "interface": {"displayName": "OpenGuardrails Skills"},
            "plugins": plugins,
        })
    } else {
        json!({
            "name": MARKETPLACE_NAME,
            "owner": {"name": "OpenGuardrails Gateway"},
            "plugins": plugins,
        })
    };
    Ok(serde_json::to_vec_pretty(&doc).unwrap_or_default())
}

fn json_bytes(b: Vec<u8>) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], b).into_response()
}

async fn claude_marketplace(State(state): State<SharedState>) -> Response {
    match marketplace_json(&state, "claude-code").await {
        Ok(b) => json_bytes(b),
        Err(r) => r,
    }
}

async fn codex_marketplace(State(state): State<SharedState>) -> Response {
    match marketplace_json(&state, "codex").await {
        Ok(b) => json_bytes(b),
        Err(r) => r,
    }
}

async fn marketplace_git(
    state: SharedState,
    harness: &str,
    repo_base: &str,
    req: GitReq,
) -> Response {
    let manifest = match marketplace_json(&state, harness).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let path = if harness == "codex" {
        ".agents/plugins/marketplace.json".to_string()
    } else {
        ".claude-plugin/marketplace.json".to_string()
    };
    let key = format!("{repo_base}#{:016x}", fnv(&manifest));
    let label = format!("{harness}-marketplace");
    serve_git(&state, &key, &label, req, async move {
        Ok(vec![(path, manifest)])
    })
    .await
}

struct GitReq {
    upload_pack: bool,
    service: Option<String>,
    gzip: bool,
    body: Bytes,
}

fn git_req(q: &HashMap<String, String>, h: &HeaderMap, body: Bytes, upload_pack: bool) -> GitReq {
    GitReq {
        upload_pack,
        service: q.get("service").cloned(),
        gzip: h
            .get(header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("gzip")),
        body,
    }
}

async fn claude_marketplace_git(
    State(state): State<SharedState>,
    uri: axum::http::Uri,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
    body: Bytes,
) -> Response {
    let up = uri.path().ends_with("/git-upload-pack");
    marketplace_git(
        state,
        "claude-code",
        "/api/skills/serve/claude-code.git",
        git_req(&q, &h, body, up),
    )
    .await
}

async fn codex_marketplace_git(
    State(state): State<SharedState>,
    uri: axum::http::Uri,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
    body: Bytes,
) -> Response {
    let up = uri.path().ends_with("/git-upload-pack");
    marketplace_git(
        state,
        "codex",
        "/api/skills/serve/codex",
        git_req(&q, &h, body, up),
    )
    .await
}

// ================================================================ plugins

fn manifest_dir(harness: &str) -> String {
    match harness {
        "claude-code" => ".claude-plugin".into(),
        "codex" => ".codex-plugin".into(),
        other => format!(".{other}-plugin"),
    }
}

fn title_case(name: &str) -> String {
    name.split('-')
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn plugin_manifest(name: &str, description: &str, version: &str, harness: &str) -> Value {
    let mut m = json!({
        "name": format!("{PLUGIN_PREFIX}{name}"),
        "description": description,
        "version": version,
    });
    if harness == "codex" {
        m["interface"] = json!({
            "displayName": title_case(name),
            "shortDescription": description,
            "category": "Productivity",
        });
    }
    m
}

/// Bytes of one skill file: live URL fetch or stored blob.
pub async fn file_bytes(store: &SkillStore, f: &SkillFile) -> Result<Vec<u8>, String> {
    if f.source_type == skillstore::SOURCE_URL {
        fetch_url_safe(f.source_url.as_deref().unwrap_or("")).await
    } else {
        store.file_content(f).await.map_err(|e| e.to_string())
    }
}

/// `SKILL.md` plus attached files of one skill, under `prefix/<name>/`.
async fn skill_entries(
    store: &SkillStore,
    skill: &Skill,
    prefix: &str,
    out: &mut Vec<(String, Vec<u8>)>,
    total: &mut usize,
) -> Result<(), String> {
    let join = |rest: &str| {
        if prefix.is_empty() {
            format!("{}/{rest}", skill.name)
        } else {
            format!("{prefix}/{}/{rest}", skill.name)
        }
    };
    let md = skillstore::compose_skill_md(skill).into_bytes();
    *total += md.len();
    out.push((join("SKILL.md"), md));
    for f in &skill.files {
        match file_bytes(store, f).await {
            Ok(data) => {
                *total += data.len();
                if *total > MAX_REPO_SIZE {
                    return Err(format!(
                        "skill repo exceeds {} MB size limit",
                        MAX_REPO_SIZE / (1024 * 1024)
                    ));
                }
                out.push((join(f.path.trim()), data));
            }
            Err(e) => {
                tracing::error!(skill = %skill.name, file = %f.path, error = %e, "skills: failed to fetch file")
            }
        }
    }
    Ok(())
}

async fn plugin_git(
    State(state): State<SharedState>,
    Path(plugin): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
    body: Bytes,
    harness: String,
    upload_pack: bool,
) -> Response {
    if let Err(r) = marketplace_base(&state) {
        return r;
    }
    let req = git_req(&q, &h, body, upload_pack);
    let key = format!("/api/skills/serve/{harness}/plugins/{plugin}");
    let st = store(&state);
    let manifest_path = format!("{}/plugin.json", manifest_dir(&harness));
    if plugin == ALL_SKILLS_PLUGIN {
        return serve_git(&state, &key, "all-skills", req, async move {
            let version = st.all_skills_version().await.map_err(|e| e.to_string())?;
            let mut files = vec![(
                manifest_path,
                serde_json::to_vec_pretty(&plugin_manifest(
                    "all-skills",
                    ALL_SKILLS_DESCRIPTION,
                    &version,
                    &harness,
                ))
                .unwrap_or_default(),
            )];
            let (list, _) = st
                .list_skills(&skillstore::ListParams {
                    sort_by: "name".into(),
                    order: "asc".into(),
                    limit: 10_000,
                    ..Default::default()
                })
                .await
                .map_err(|e| e.to_string())?;
            let mut total = 0;
            for s in list {
                let Some(full) = st.get_skill(&s.id).await.map_err(|e| e.to_string())? else {
                    continue;
                };
                skill_entries(&st, &full, "skills", &mut files, &mut total).await?;
            }
            Ok(files)
        })
        .await;
    }
    let name = plugin
        .strip_prefix(PLUGIN_PREFIX)
        .unwrap_or(&plugin)
        .to_string();
    let label = name.clone();
    serve_git(&state, &key, &label, req, async move {
        let Some(skill) = st
            .get_skill_by_name(&name)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Err(NOT_FOUND.into());
        };
        let mut files = vec![(
            manifest_path,
            serde_json::to_vec_pretty(&plugin_manifest(
                &skill.name,
                &skill.description,
                &skill.latest_version,
                &harness,
            ))
            .unwrap_or_default(),
        )];
        let mut total = 0;
        skill_entries(&st, &skill, "skills", &mut files, &mut total).await?;
        Ok(files)
    })
    .await
}

const NOT_FOUND: &str = "\u{0}not-found";

// =========================================================== git plumbing

/// A built repository directory, removed when the last user drops it.
struct RepoDir {
    path: PathBuf,
    version: String,
    built_at: Instant,
}

impl Drop for RepoDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

static REPO_CACHE: LazyLock<Mutex<HashMap<String, Arc<RepoDir>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

async fn git(dir: &FsPath, args: &[&str], stdin: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "OpenGuardrails Gateway")
        .env("GIT_AUTHOR_EMAIL", "skills@openguardrails.com")
        .env("GIT_AUTHOR_DATE", "946684800 +0000")
        .env("GIT_COMMITTER_NAME", "OpenGuardrails Gateway")
        .env("GIT_COMMITTER_EMAIL", "skills@openguardrails.com")
        .env("GIT_COMMITTER_DATE", "946684800 +0000")
        .stdin(if stdin.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| format!("spawn git: {e}"))?;
    if let (Some(data), Some(mut sin)) = (stdin, child.stdin.take()) {
        let data = data.to_vec();
        tokio::spawn(async move {
            let _ = sin.write_all(&data).await;
        });
    }
    let out = tokio::time::timeout(Duration::from_secs(60), child.wait_with_output())
        .await
        .map_err(|_| "git timed out".to_string())?
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

/// Write the files into a fresh directory and commit them on `main`.
async fn build_repo(files: Vec<(String, Vec<u8>)>, label: &str) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join(format!("ogr-skill-{}", uuid::Uuid::new_v4()));
    let res: Result<(), String> = async {
        for (path, data) in &files {
            let p = dir.join(path);
            if let Some(parent) = p.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            tokio::fs::write(&p, data)
                .await
                .map_err(|e| e.to_string())?;
        }
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| e.to_string())?;
        git(&dir, &["init", "-q"], None).await?;
        git(&dir, &["symbolic-ref", "HEAD", "refs/heads/main"], None).await?;
        git(&dir, &["add", "-A"], None).await?;
        git(
            &dir,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--no-verify",
                "-m",
                &format!("serve {label}"),
            ],
            None,
        )
        .await?;
        Ok(())
    }
    .await;
    match res {
        Ok(()) => Ok(dir),
        Err(e) => {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            Err(e)
        }
    }
}

fn pkt_line(s: &str) -> Vec<u8> {
    format!("{:04x}{s}", s.len() + 4).into_bytes()
}

fn fnv(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
    })
}

async fn gunzip(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut child = tokio::process::Command::new("gzip")
        .arg("-dc")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("gzip: {e}"))?;
    if let Some(mut sin) = child.stdin.take() {
        let d = data.to_vec();
        tokio::spawn(async move {
            let _ = sin.write_all(&d).await;
        });
    }
    let out = child.wait_with_output().await.map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err("invalid gzip request body".into());
    }
    Ok(out.stdout)
}

/// Serve `info/refs` or `git-upload-pack` for a repository assembled by
/// `assemble` (run only on a cache miss).
async fn serve_git<F>(
    state: &SharedState,
    key: &str,
    label: &str,
    req: GitReq,
    assemble: F,
) -> Response
where
    F: std::future::Future<Output = Result<Vec<(String, Vec<u8>)>, String>>,
{
    let _slot = match corpus_slot() {
        Ok(s) => s,
        Err(r) => return r,
    };
    if !req.upload_pack
        && req
            .service
            .as_deref()
            .is_some_and(|s| s != "git-upload-pack")
    {
        return err(403, "service not available").into_response();
    }
    let version = match store(state).all_skills_version().await {
        Ok(v) => v,
        Err(_) => return internal("failed to prepare git repository"),
    };
    let cached = {
        let cache = REPO_CACHE.lock().unwrap();
        cache
            .get(key)
            .filter(|r| r.version == version && r.built_at.elapsed() < REPO_CACHE_TTL)
            .cloned()
    };
    let repo = match cached {
        Some(r) => r,
        None => {
            let files = match assemble.await {
                Ok(f) => f,
                Err(e) if e == NOT_FOUND => {
                    return err(404, format!("skill \"{label}\" not found")).into_response();
                }
                Err(e) => {
                    tracing::error!(%label, error = %e, "skills: failed to prepare git repository");
                    return internal("failed to prepare git repository");
                }
            };
            match build_repo(files, label).await {
                Ok(path) => {
                    let r = Arc::new(RepoDir {
                        path,
                        version: version.clone(),
                        built_at: Instant::now(),
                    });
                    let mut cache = REPO_CACHE.lock().unwrap();
                    cache.retain(|_, v| v.version == version);
                    cache.insert(key.to_string(), r.clone());
                    r
                }
                Err(e) => {
                    tracing::error!(%label, error = %e, "skills: failed to build git repository");
                    return internal("failed to prepare git repository");
                }
            }
        }
    };
    let mut resp = if req.upload_pack {
        let body = if req.gzip {
            match gunzip(&req.body).await {
                Ok(b) => b,
                Err(e) => return err(400, e).into_response(),
            }
        } else {
            req.body.to_vec()
        };
        match git(
            &repo.path,
            &["upload-pack", "--stateless-rpc", "."],
            Some(&body),
        )
        .await
        {
            Ok(out) => (
                [(header::CONTENT_TYPE, "application/x-git-upload-pack-result")],
                out,
            )
                .into_response(),
            Err(e) => {
                tracing::error!(%label, error = %e, "skills: git upload-pack failed");
                return internal("git upload-pack failed");
            }
        }
    } else {
        match git(
            &repo.path,
            &["upload-pack", "--stateless-rpc", "--advertise-refs", "."],
            None,
        )
        .await
        {
            Ok(out) => {
                let mut b = pkt_line("# service=git-upload-pack\n");
                b.extend_from_slice(b"0000");
                b.extend_from_slice(&out);
                (
                    [(
                        header::CONTENT_TYPE,
                        "application/x-git-upload-pack-advertisement",
                    )],
                    b,
                )
                    .into_response()
            }
            Err(e) => {
                tracing::error!(%label, error = %e, "skills: git info/refs failed");
                return internal("git info/refs failed");
            }
        }
    };
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp
}

// ============================================================== downloads

/// Look up a skill by name; `?version=` serves that saved version instead.
async fn lookup(
    store: &SkillStore,
    name: &str,
    version: Option<&String>,
) -> Result<Skill, Response> {
    let Some(mut skill) = store
        .get_skill_by_name(name)
        .await
        .map_err(|_| internal("failed to retrieve skill"))?
    else {
        return Err(err(404, format!("skill \"{name}\" not found")).into_response());
    };
    if let Some(v) = version.filter(|v| !v.is_empty() && **v != skill.latest_version) {
        let Some(found) = store
            .get_version(&skill.id, v)
            .await
            .map_err(|_| internal("failed to retrieve skill"))?
        else {
            return Err(err(404, format!("version \"{v}\" not found")).into_response());
        };
        skill.set_fields(skillstore::fields_from_frontmatter(
            &found.frontmatter_snapshot,
            &found.skill_md_body,
        ));
        skill.latest_version = found.version;
        skill.files = found.files;
    }
    Ok(skill)
}

fn zip_response(filename: &str, data: Vec<u8>) -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/zip".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
        ],
        data,
    )
        .into_response()
}

/// GET /api/skills/serve/{skill_name}/download.zip — raw Agent Skills directory.
async fn skill_zip(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let st = store(&state);
    let skill = match lookup(&st, &name, q.get("version")).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let mut entries = Vec::new();
    let mut total = 0;
    if let Err(e) = skill_entries(&st, &skill, "", &mut entries, &mut total).await {
        return err(413, e).into_response();
    }
    zip_response(&format!("{}.zip", skill.name), zip_store(&entries))
}

/// GET /api/skills/serve/all/download.zip — every served skill.
async fn all_zip(State(state): State<SharedState>) -> Response {
    let _slot = match corpus_slot() {
        Ok(s) => s,
        Err(r) => return r,
    };
    let st = store(&state);
    let list = match served_skills(&st).await {
        Ok(l) => l,
        Err(r) => return r,
    };
    let mut entries = Vec::new();
    let mut total = 0;
    for s in list {
        let Ok(Some(full)) = st.get_skill(&s.id).await else {
            continue;
        };
        if let Err(e) = skill_entries(&st, &full, "", &mut entries, &mut total).await {
            return err(413, e).into_response();
        }
    }
    zip_response("all-skills.zip", zip_store(&entries))
}

/// GET /api/skills/serve/{skill_name}/files/{*filepath} — one attached file.
async fn skill_file(
    State(state): State<SharedState>,
    Path((name, path)): Path<(String, String)>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let st = store(&state);
    let skill = match lookup(&st, &name, q.get("version")).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Some(f) = skill.files.iter().find(|f| f.path.trim() == path) else {
        return err(404, "file not found").into_response();
    };
    let data = match file_bytes(&st, f).await {
        Ok(d) => d,
        Err(e) if f.source_type == skillstore::SOURCE_URL => {
            tracing::error!(skill = %name, file = %f.path, error = %e, "skills: failed to fetch from source URL");
            return err(502, "failed to fetch file from source URL").into_response();
        }
        Err(e) => {
            tracing::error!(skill = %name, file = %f.path, error = %e, "skills: failed to retrieve stored content");
            return internal("failed to retrieve file content");
        }
    };
    let mime = if f.mime_type.is_empty() {
        "application/octet-stream".to_string()
    } else {
        f.mime_type.clone()
    };
    let base = path.rsplit('/').next().unwrap_or(&path).replace('"', "");
    let mut r = Response::new(Body::from(data));
    *r.status_mut() = StatusCode::OK;
    let h = r.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&mime) {
        h.insert(header::CONTENT_TYPE, v);
    }
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{base}\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    r
}

// =================================================================== zip

fn crc32(data: &[u8]) -> u32 {
    static TABLE: LazyLock<[u32; 256]> = LazyLock::new(|| {
        let mut t = [0u32; 256];
        for (i, slot) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *slot = c;
        }
        t
    });
    !data.iter().fold(!0u32, |c, b| {
        TABLE[((c ^ u32::from(*b)) & 0xff) as usize] ^ (c >> 8)
    })
}

/// Uncompressed (stored) zip archive of `entries`.
pub fn zip_store(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    // 1980-01-01 00:00, the DOS epoch.
    let (time, date) = (0u16, 0x21u16);
    for (name, data) in entries {
        let crc = crc32(data);
        let offset = out.len() as u32;
        let n = name.as_bytes();
        let size = data.len() as u32;
        let common = |b: &mut Vec<u8>| {
            b.extend_from_slice(&20u16.to_le_bytes()); // version needed
            b.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 names
            b.extend_from_slice(&0u16.to_le_bytes()); // stored
            b.extend_from_slice(&time.to_le_bytes());
            b.extend_from_slice(&date.to_le_bytes());
            b.extend_from_slice(&crc.to_le_bytes());
            b.extend_from_slice(&size.to_le_bytes());
            b.extend_from_slice(&size.to_le_bytes());
            b.extend_from_slice(&(n.len() as u16).to_le_bytes());
            b.extend_from_slice(&0u16.to_le_bytes()); // extra length
        };
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        common(&mut out);
        out.extend_from_slice(n);
        out.extend_from_slice(data);
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        common(&mut central);
        central.extend_from_slice(&0u16.to_le_bytes()); // comment length
        central.extend_from_slice(&0u16.to_le_bytes()); // disk number
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(n);
    }
    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_and_zip_layout() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        let z = zip_store(&[("a/SKILL.md".into(), b"hello".to_vec())]);
        assert_eq!(&z[..4], &[0x50, 0x4b, 0x03, 0x04]);
        let eocd = z.len() - 22;
        assert_eq!(&z[eocd..eocd + 4], &[0x50, 0x4b, 0x05, 0x06]);
        assert!(z.windows(5).any(|w| w == b"hello"));
    }

    #[test]
    fn manifests() {
        let m = plugin_manifest("review-migrations", "d", "1.0.0", "codex");
        assert_eq!(m["name"], "ogr-review-migrations");
        assert_eq!(m["interface"]["displayName"], "Review Migrations");
        assert!(
            plugin_manifest("x", "d", "1.0.0", "claude-code")
                .get("interface")
                .is_none()
        );
        assert_eq!(
            pkt_line("# service=git-upload-pack\n"),
            b"001e# service=git-upload-pack\n"
        );
    }
}
