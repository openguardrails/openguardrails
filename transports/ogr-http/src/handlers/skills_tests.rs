//! HTTP-level tests for the Skills Repository API and public serving
//! (downloads, marketplaces, git clone of plugin repositories).

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::state::SharedState;

async fn app() -> (Router, SharedState) {
    let state = crate::state::test_state(None).await;
    super::bootstrap(&state).await.unwrap();
    (crate::server::router(state.clone()), state)
}

async fn raw(
    app: &Router,
    method: &str,
    uri: &str,
    ctype: &str,
    body: Vec<u8>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", ctype)
        .body(Body::from(body))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, headers, bytes.to_vec())
}

async fn call(app: &Router, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let b = if body.is_null() {
        Vec::new()
    } else {
        body.to_string().into_bytes()
    };
    let (s, _, bytes) = raw(app, method, uri, "application/json", b).await;
    (s, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn skill_body(name: &str, version: &str) -> Value {
    json!({
        "name": name,
        "description": "Review database migrations",
        "license": "MIT",
        "metadata": {"owner": "platform"},
        "extra_frontmatter": {"tags": ["db"]},
        "skill_md_body": "Read @[guide](./refs/guide.md) first.\n",
        "version": version,
        "files": [
            {"path": "refs/guide.md", "source_type": "text", "content": "# Guide\n", "mime_type": "text/markdown"},
            {"path": "assets/logo.txt", "source_type": "dataurl", "dataurl": "data:text/plain;base64,aGVsbG8="}
        ]
    })
}

#[tokio::test]
async fn skill_crud_versions_and_downloads() {
    let (app, _) = app().await;
    // Validation errors are joined like Bifrost.
    let (s, v) = call(
        &app,
        "POST",
        "/api/skills",
        json!({"name": "Bad Name", "version": "1"}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let msg = v["error"]["message"].as_str().unwrap();
    assert!(
        msg.contains("description is required") && msg.contains("; "),
        "{msg}"
    );

    let (s, v) = call(
        &app,
        "POST",
        "/api/skills",
        skill_body("review-migrations", "1.0.0"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let id = v["skill"]["id"].as_str().unwrap().to_string();
    assert_eq!(v["skill"]["file_count"], 2);
    assert_eq!(v["skill"]["files"][1]["mime_type"], "text/plain");
    assert_eq!(v["skill"]["files"][1]["file_size_bytes"], 5);
    let guide_blob = v["skill"]["files"][0]["blob_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (s, _) = call(
        &app,
        "POST",
        "/api/skills",
        skill_body("review-migrations", "1.0.0"),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (_, v) = call(&app, "GET", "/api/skills/all/version", Value::Null).await;
    assert_eq!(v["version"], "1.0.0");

    // Upload a file, then save a new version without serving it.
    let body = b"--b0und\r\nContent-Disposition: form-data; name=\"path\"\r\n\r\nscripts/run.sh\r\n--b0und\r\nContent-Disposition: form-data; name=\"file\"; filename=\"run.sh\"\r\nContent-Type: text/x-sh\r\n\r\necho hi\n\r\n--b0und--\r\n".to_vec();
    let (s, _, up) = raw(
        &app,
        "POST",
        "/api/skills/files/upload",
        "multipart/form-data; boundary=b0und",
        body,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let up: Value = serde_json::from_slice(&up).unwrap();
    assert_eq!(
        (up["path"].as_str(), up["file_size_bytes"].as_i64()),
        (Some("scripts/run.sh"), Some(8))
    );
    let mut next = skill_body("review-migrations", "1.1.0");
    next["description"] = json!("v1.1");
    next["serve"] = json!(false);
    next["files"] = json!([
        {"path": "refs/guide.md", "source_type": "text", "blob_id": guide_blob, "mime_type": "text/markdown"},
        {"path": "scripts/run.sh", "source_type": "upload", "blob_id": up["blob_id"], "upload_id": up["upload_id"], "mime_type": "text/x-sh"}
    ]);
    let (s, v) = call(&app, "PUT", &format!("/api/skills/{id}"), next.clone()).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["skill"]["latest_version"], "1.0.0");
    assert_eq!(v["skill"]["highest_version"], "1.1.0");
    let (s, _) = call(&app, "PUT", &format!("/api/skills/{id}"), next.clone()).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (_, v) = call(
        &app,
        "GET",
        &format!("/api/skills/{id}?version=1.1.0"),
        Value::Null,
    )
    .await;
    assert_eq!(v["skill"]["description"], "v1.1");
    assert_eq!(v["skill"]["files"][1]["path"], "scripts/run.sh");
    let (_, v) = call(
        &app,
        "GET",
        &format!("/api/skills/{id}/versions?search=1.1"),
        Value::Null,
    )
    .await;
    assert_eq!(
        (v["total"].as_i64(), v["versions"][0]["version"].as_str()),
        (Some(1), Some("1.1.0"))
    );

    // Shift to 1.1.0, then list.
    let (s, v) = call(
        &app,
        "POST",
        &format!("/api/skills/{id}/shift-version"),
        json!({"version": "1.1.0"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["skill"]["description"], "v1.1");
    let (s, v) = call(
        &app,
        "POST",
        &format!("/api/skills/{id}/shift-version"),
        json!({"version": "1.1.0"}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let (_, v) = call(
        &app,
        "GET",
        "/api/skills?search=review&sort_by=name&order=asc",
        Value::Null,
    )
    .await;
    assert_eq!(
        (v["total"].as_i64(), v["limit"].as_i64()),
        (Some(1), Some(50))
    );
    assert_eq!(v["skills"][0]["skill_md_body"], "");
    assert_eq!(v["skills"][0]["file_count"], 2);
    let (_, v) = call(
        &app,
        "PUT",
        "/api/skills/all/version",
        json!({"bump": "major"}),
    )
    .await;
    assert_eq!(v["version"], "2.0.0");
    let (s, _) = call(
        &app,
        "PUT",
        "/api/skills/all/version",
        json!({"bump": "huge"}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Public downloads.
    let (s, h, zip) = raw(
        &app,
        "GET",
        "/api/skills/serve/review-migrations/download.zip",
        "",
        vec![],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h["content-type"], "application/zip");
    let text = String::from_utf8_lossy(&zip);
    assert!(text.contains("review-migrations/SKILL.md"));
    assert!(text.contains("review-migrations/scripts/run.sh"));
    assert!(text.contains("name: \"review-migrations\"\ndescription: \"v1.1\"\nlicense: \"MIT\"\ntags:\n  - \"db\"\nmetadata:\n  owner: platform\n---\nRead"));
    let (_, _, zip) = raw(
        &app,
        "GET",
        "/api/skills/serve/review-migrations/download.zip?version=1.0.0",
        "",
        vec![],
    )
    .await;
    assert!(!String::from_utf8_lossy(&zip).contains("scripts/run.sh"));
    let (s, h, body) = raw(
        &app,
        "GET",
        "/api/skills/serve/review-migrations/files/scripts/run.sh",
        "",
        vec![],
    )
    .await;
    assert_eq!(
        (s, body.as_slice()),
        (StatusCode::OK, b"echo hi\n".as_slice())
    );
    assert_eq!(h["content-type"], "text/x-sh");
    let (s, _, _) = raw(
        &app,
        "GET",
        "/api/skills/serve/review-migrations/files/nope.txt",
        "",
        vec![],
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _, zip) = raw(
        &app,
        "GET",
        "/api/skills/serve/all/download.zip",
        "",
        vec![],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(String::from_utf8_lossy(&zip).contains("review-migrations/refs/guide.md"));

    // Marketplace routes are disabled until the external URL is configured.
    let (s, _, _) = raw(
        &app,
        "GET",
        "/api/skills/serve/claude-code/.claude-plugin/marketplace.json",
        "",
        vec![],
    )
    .await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);

    // Delete.
    let (s, _) = call(&app, "DELETE", &format!("/api/skills/{id}"), Value::Null).await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = call(&app, "GET", &format!("/api/skills/{id}"), Value::Null).await;
    assert_eq!(
        (s, v["error"]["message"].as_str()),
        (StatusCode::NOT_FOUND, Some("skill not found"))
    );
    let (_, v) = call(
        &app,
        "DELETE",
        "/api/skills/files/orphans?force=true",
        Value::Null,
    )
    .await;
    assert_eq!(v["object_storage_configured"], false);
}

#[tokio::test]
async fn serving_routes_are_public_when_auth_is_enabled() {
    let (app, _) = app().await;
    call(
        &app,
        "POST",
        "/api/skills",
        skill_body("pub-skill", "1.0.0"),
    )
    .await;
    let (s, _) = call(
        &app,
        "PUT",
        "/api/config",
        json!({"auth_config": {"admin_username": "admin", "admin_password": "s3cret-pw", "is_enabled": true}}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = call(&app, "GET", "/api/skills", Value::Null).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _, _) = raw(
        &app,
        "GET",
        "/api/skills/serve/pub-skill/download.zip",
        "",
        vec![],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn config_json_skills_registry_is_reconciled() {
    let state = crate::state::test_state(None).await;
    ogr_framework::skillstore::SkillStore::ensure_schema(&state.db)
        .await
        .unwrap();
    let st = super::store(&state);
    let reg = |version: &str, body: &str| {
        json!({"skills": [{"name": "from-config", "description": "d", "skill_md_body": body, "version": version,
                           "files": [{"path": "a.txt", "source_type": "text", "content": "x"}]}]})
    };
    super::reconcile_registry(&st, &reg("1.0.0", "one")).await;
    let s = st.get_skill_by_name("from-config").await.unwrap().unwrap();
    assert_eq!(
        (s.latest_version.as_str(), s.files[0].mime_type.as_str()),
        ("1.0.0", "text/plain")
    );
    // Unchanged entry: skipped by hash; changed entry: a new served version.
    super::reconcile_registry(&st, &reg("1.0.0", "one")).await;
    super::reconcile_registry(&st, &reg("1.1.0", "two")).await;
    let s = st.get_skill_by_name("from-config").await.unwrap().unwrap();
    assert_eq!(
        (s.latest_version.as_str(), s.skill_md_body.as_str()),
        ("1.1.0", "two")
    );
    // Uploads are rejected in config.json.
    super::reconcile_registry(
        &st,
        &json!({"skills": [{"name": "bad", "description": "d", "skill_md_body": "b", "version": "1.0.0",
                            "files": [{"path": "a", "source_type": "upload"}]}]}),
    )
    .await;
    assert!(st.get_skill_by_name("bad").await.unwrap().is_none());
}

/// End-to-end: a real `git clone` of a plugin repo and of the marketplace.
#[tokio::test]
async fn git_clone_plugin_and_marketplace() {
    if !super::super::skills_serving::git_available() {
        eprintln!("git not available; skipping");
        return;
    }
    let (app, _) = app().await;
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let served = app.clone();
    tokio::spawn(async move { axum::serve(l, served).await.unwrap() });
    call(&app, "POST", "/api/skills", skill_body("clone-me", "1.0.0")).await;
    let (s, _) = call(
        &app,
        "PUT",
        "/api/config",
        json!({"client_config": {"skills_external_client_url": {"value": format!("{base}/"), "type": "plain_text"}}}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (_, cfg) = call(&app, "GET", "/api/config", Value::Null).await;
    assert_eq!(cfg["is_git_available"], true);
    assert_eq!(cfg["skills_marketplace_base_url"], base);

    let (s, _, m) = raw(
        &app,
        "GET",
        "/api/skills/serve/codex/.agents/plugins/marketplace.json",
        "",
        vec![],
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let m: Value = serde_json::from_slice(&m).unwrap();
    assert_eq!(m["plugins"][0]["name"], "ogr-clone-me");
    assert_eq!(m["plugins"][1]["name"], "ogr-all-skills");
    assert_eq!(
        m["plugins"][0]["source"]["url"],
        format!("{base}/api/skills/serve/codex/plugins/ogr-clone-me")
    );

    let tmp = std::env::temp_dir().join(format!("ogr-clone-{}", uuid::Uuid::new_v4()));
    let clone = |url: String, dir: std::path::PathBuf| async move {
        let out = tokio::process::Command::new("git")
            .args(["clone", "-q", &url])
            .arg(&dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "clone {url}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    clone(
        format!("{base}/api/skills/serve/claude-code/plugins/ogr-clone-me"),
        tmp.join("plugin"),
    )
    .await;
    let md = std::fs::read_to_string(tmp.join("plugin/skills/clone-me/SKILL.md")).unwrap();
    assert!(md.starts_with("---\nname: \"clone-me\""));
    assert_eq!(
        std::fs::read_to_string(tmp.join("plugin/skills/clone-me/refs/guide.md")).unwrap(),
        "# Guide\n"
    );
    let manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(tmp.join("plugin/.claude-plugin/plugin.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["version"], "1.0.0");
    clone(
        format!("{base}/api/skills/serve/claude-code/plugins/ogr-all-skills"),
        tmp.join("all"),
    )
    .await;
    assert!(tmp.join("all/skills/clone-me/SKILL.md").exists());
    clone(
        format!("{base}/api/skills/serve/claude-code.git"),
        tmp.join("mkt"),
    )
    .await;
    let mkt: Value = serde_json::from_str(
        &std::fs::read_to_string(tmp.join("mkt/.claude-plugin/marketplace.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(mkt["name"], "ogr-skills");
    let _ = std::fs::remove_dir_all(&tmp);
}
