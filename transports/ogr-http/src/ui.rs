//! Serves the Console (fork of Bifrost's UI) embedded at build time from `ui/dist`.
//! Unknown paths fall back to `index.html` for client-side routing.

use axum::{
    body::Body,
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "../../ui/dist"]
#[allow_missing = true]
struct Assets;

const GETTING_STARTED_SKILL: &str = include_str!("../../../skills/openguardrails/SKILL.md");

pub async fn serve(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path == "skills/openguardrails/SKILL.md" {
        return (
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            GETTING_STARTED_SKILL,
        )
            .into_response();
    }
    if let Some(resp) = asset(path) {
        return resp;
    }
    // API-looking paths must 404 as JSON-free plain errors, never the SPA shell.
    if path.starts_with("api/") || path.starts_with("v1/") {
        return StatusCode::NOT_FOUND.into_response();
    }
    // Missing build assets 404 with the body the UI's version-skew check looks for
    // (stale chunks after an upgrade trigger a reload instead of a broken page).
    if path.starts_with("assets/") {
        return (StatusCode::NOT_FOUND, "404 - Static asset not found").into_response();
    }
    asset("index.html").unwrap_or_else(|| {
        (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "OpenGuardrails gateway is running. The Console UI was not embedded in this build (build ui/ first).",
        )
            .into_response()
    })
}

fn asset(path: &str) -> Option<Response> {
    let file = Assets::get(path)?;
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    Some(
        Response::builder()
            .header(header::CONTENT_TYPE, mime.as_ref())
            .body(Body::from(file.data.into_owned()))
            .expect("valid response"),
    )
}
