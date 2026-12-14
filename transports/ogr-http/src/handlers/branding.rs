//! Console branding (white-labeling): a custom logo and icon in place of the
//! OpenGuardrails defaults, for every deployment.
//!
//! * `GET /api/branding` — what is set, with content-versioned image URLs;
//! * `PUT /api/branding` — merge an upload: an omitted slot is kept, `""` clears it,
//!   base64 (or a `data:` URI) replaces it;
//! * `DELETE /api/branding` — back to the defaults;
//! * `GET /api/branding/{logo|icon}` — the image itself.
//!
//! The reads are public: the login screen renders the logo before any session
//! exists. Writes are Settings:Update. The images live in `config_kv` under
//! `branding`, which replicates like the rest of the config.

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use base64::Engine as _;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::config::{ApiErr, ApiResult, err, ok, parse_object};
use crate::state::SharedState;

const KV_KEY: &str = "branding";
const SLOTS: [&str; 2] = ["logo", "icon"];
/// Decoded size cap per image; logos are small and every page load fetches them.
pub const MAX_IMAGE_BYTES: usize = 512 * 1024;
const MIMES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/gif",
    "image/svg+xml",
];

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route(
            "/api/branding",
            get(get_branding)
                .put(update_branding)
                .delete(reset_branding),
        )
        .route("/api/branding/{slot}", get(get_image))
}

/// True for the unauthenticated reads (`GET`/`HEAD` of the state and the images).
pub fn is_public_read(method: &axum::http::Method, path: &str) -> bool {
    matches!(*method, axum::http::Method::GET | axum::http::Method::HEAD)
        && (path == "/api/branding"
            || path
                .strip_prefix("/api/branding/")
                .is_some_and(|s| SLOTS.contains(&s)))
}

async fn stored(state: &SharedState) -> Result<Map<String, Value>, ApiErr> {
    Ok(match state.store.kv_get(KV_KEY).await? {
        Some(Value::Object(o)) => o,
        _ => Map::new(),
    })
}

fn view(stored: &Map<String, Value>) -> Value {
    let mut out = json!({ "enabled": false, "has_logo": false, "has_icon": false });
    for slot in SLOTS {
        if let Some(hash) = stored
            .get(slot)
            .and_then(|s| s.get("hash"))
            .and_then(Value::as_str)
        {
            out["enabled"] = json!(true);
            out[format!("has_{slot}")] = json!(true);
            out[format!("{slot}_url")] = json!(format!("/api/branding/{slot}?v={hash}"));
        }
    }
    if let Some(at) = stored.get("updated_at") {
        out["updated_at"] = at.clone();
    }
    out
}

async fn get_branding(State(state): State<SharedState>) -> ApiResult {
    ok(view(&stored(&state).await?))
}

/// Decode one upload into (mime, bytes), checking the type against the content.
fn decode_image(slot: &str, data: &str, mime: Option<&str>) -> Result<(String, Vec<u8>), ApiErr> {
    let (uri_mime, b64) = match data.strip_prefix("data:") {
        Some(rest) => {
            let (meta, payload) = rest
                .split_once(',')
                .ok_or_else(|| err(400, format!("{slot}: malformed data URI")))?;
            let m = meta
                .strip_suffix(";base64")
                .ok_or_else(|| err(400, format!("{slot}: data URI must be base64")))?;
            (Some(m.to_ascii_lowercase()), payload)
        }
        None => (None, data),
    };
    let mime = mime
        .map(str::to_ascii_lowercase)
        .or(uri_mime)
        .ok_or_else(|| err(400, format!("{slot}_mime is required")))?;
    if !MIMES.contains(&mime.as_str()) {
        return Err(err(
            400,
            format!("{slot}: unsupported image type {mime} (PNG, JPEG, WebP, GIF or SVG)"),
        ));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .map_err(|_| err(400, format!("{slot}: invalid base64")))?;
    if bytes.is_empty() {
        return Err(err(400, format!("{slot}: empty image")));
    }
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(err(
            400,
            format!("{slot}: image is larger than {} KB", MAX_IMAGE_BYTES / 1024),
        ));
    }
    let matches = match mime.as_str() {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "image/webp" => bytes.len() > 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        _ => std::str::from_utf8(&bytes).is_ok_and(|s| s.contains("<svg")),
    };
    if !matches {
        return Err(err(
            400,
            format!("{slot}: content is not a valid {mime} image"),
        ));
    }
    Ok((mime, bytes))
}

async fn update_branding(State(state): State<SharedState>, body: Bytes) -> ApiResult {
    let payload = parse_object(&body)?;
    let mut next = stored(&state).await?;
    let mut changed = false;
    for slot in SLOTS {
        let Some(v) = payload.get(slot) else { continue };
        let data = v
            .as_str()
            .ok_or_else(|| err(400, format!("{slot} must be a string")))?;
        changed = true;
        if data.is_empty() {
            next.remove(slot);
            continue;
        }
        let mime = payload
            .get(&format!("{slot}_mime"))
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty());
        let (mime, bytes) = decode_image(slot, data, mime)?;
        let hash = Sha256::digest(&bytes)
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        next.insert(
            slot.to_string(),
            json!({
                "mime": mime,
                "data": base64::engine::general_purpose::STANDARD.encode(&bytes),
                "hash": hash,
            }),
        );
    }
    if !changed {
        return Err(err(400, "nothing to update: send logo and/or icon"));
    }
    if SLOTS.iter().any(|s| next.contains_key(*s)) {
        next.insert(
            "updated_at".into(),
            json!(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        );
        state
            .store
            .kv_set(KV_KEY, &Value::Object(next.clone()))
            .await?;
    } else {
        next.clear();
        state.store.kv_delete(KV_KEY).await?;
    }
    ok(view(&next))
}

async fn reset_branding(State(state): State<SharedState>) -> ApiResult {
    state.store.kv_delete(KV_KEY).await?;
    ok(view(&Map::new()))
}

#[derive(serde::Deserialize)]
struct ImageQuery {
    v: Option<String>,
}

async fn get_image(
    State(state): State<SharedState>,
    Path(slot): Path<String>,
    Query(q): Query<ImageQuery>,
) -> Result<Response, ApiErr> {
    if !SLOTS.contains(&slot.as_str()) {
        return Err(err(404, "unknown branding image"));
    }
    let stored = stored(&state).await?;
    let entry = stored
        .get(&slot)
        .ok_or_else(|| err(404, format!("no custom {slot} set")))?;
    let field = |k: &str| entry.get(k).and_then(Value::as_str).unwrap_or_default();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(field("data"))
        .map_err(|_| err(500, "stored image is corrupt"))?;
    let mime = HeaderValue::from_str(field("mime"))
        .unwrap_or(HeaderValue::from_static("application/octet-stream"));
    // A URL naming the current version never changes; anything else must revalidate.
    let cache = if q.v.as_deref() == Some(field("hash")) {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, mime),
            (header::CACHE_CONTROL, HeaderValue::from_static(cache)),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
            // An SVG opened directly must not run script on the console's origin.
            (
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; sandbox"),
            ),
        ],
        bytes,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    #[test]
    fn decodes_and_checks_content() {
        let b64 = base64::engine::general_purpose::STANDARD.encode(PNG);
        let (m, b) = decode_image("logo", &format!("data:image/png;base64,{b64}"), None).unwrap();
        assert_eq!((m.as_str(), b.as_slice()), ("image/png", PNG));
        let (m, _) = decode_image("logo", &b64, Some("IMAGE/PNG")).unwrap();
        assert_eq!(m, "image/png");
        // type missing, unsupported, or not matching the bytes
        assert!(decode_image("logo", &b64, None).is_err());
        assert!(decode_image("logo", &b64, Some("text/html")).is_err());
        assert!(decode_image("logo", &b64, Some("image/jpeg")).is_err());
        assert!(decode_image("logo", "%%%", Some("image/png")).is_err());
        let svg = base64::engine::general_purpose::STANDARD.encode("<svg xmlns='x'/>");
        assert!(decode_image("icon", &svg, Some("image/svg+xml")).is_ok());
        let big = base64::engine::general_purpose::STANDARD
            .encode([PNG, vec![0u8; MAX_IMAGE_BYTES].as_slice()].concat());
        assert!(decode_image("logo", &big, Some("image/png")).is_err());
    }

    #[test]
    fn public_reads_only() {
        use axum::http::Method;
        assert!(is_public_read(&Method::GET, "/api/branding"));
        assert!(is_public_read(&Method::GET, "/api/branding/logo"));
        assert!(is_public_read(&Method::HEAD, "/api/branding/icon"));
        assert!(!is_public_read(&Method::GET, "/api/branding/other"));
        assert!(!is_public_read(&Method::PUT, "/api/branding"));
        assert!(!is_public_read(&Method::DELETE, "/api/branding"));
    }
}
