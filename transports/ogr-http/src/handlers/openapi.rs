//! `GET /openapi.json`: the gateway's API description, generated from the
//! registered routes by `scripts/gen_openapi.py` (CI checks it is current).

use axum::{Router, http::header, response::IntoResponse, routing::get};

use crate::state::SharedState;

const SPEC: &str = include_str!("../../../../docs/openapi/openapi.json");

pub fn routes() -> Router<SharedState> {
    Router::new().route("/openapi.json", get(openapi))
}

async fn openapi() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "application/json")], SPEC)
}
