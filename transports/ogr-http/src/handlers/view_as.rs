//! View the dashboard as another user (Bifrost Enterprise `view-as-user`). The `x-ogr-view-as` header itself is
//! resolved in the session middleware; this is the audited start call.

use axum::{Router, body::Bytes, extract::State, routing::post};
use serde_json::json;

use crate::handlers::config::{ApiResult, err, ok, parse_object};
use crate::handlers::governance::opt_str;
use crate::handlers::identity::Caller;
use crate::handlers::org::{audit, load_org, not_found};
use crate::state::SharedState;

pub fn routes() -> axum::Router<SharedState> {
    Router::new().route("/api/governance/users/view-as", post(view_as))
}

/// Start viewing as a user: checks the user exists and audits the start.
async fn view_as(State(state): State<SharedState>, caller: Caller, body: Bytes) -> ApiResult {
    let p = parse_object(&body)?;
    let id = opt_str(&p, "user_id").ok_or_else(|| err(400, "user_id is required"))?;
    if caller.via_api_key && caller.user_id().is_some() {
        return Err(err(403, "View-as is not available for API keys"));
    }
    let org = load_org(&state).await?;
    let u = org.user(&id).ok_or_else(|| not_found("User"))?;
    let (name, email) = (u.name.clone(), u.email.clone());
    audit(
        &state,
        &caller,
        "user.view_as_started",
        "user",
        &id,
        json!({ "email": email }),
    )
    .await;
    ok(json!({ "user_id": id, "name": name, "email": email }))
}
