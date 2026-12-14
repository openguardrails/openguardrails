//! HTTP route modules. Each subsystem owns one module and registers its routes
//! in [`routes`] (one line per module) so parallel work merges cleanly.
//!
//! Route shapes follow Bifrost's OpenAPI (`references/bifrost/docs/openapi/openapi.json`).

pub mod access_profiles;
pub mod agents;
pub mod async_inference;
pub mod branding;
pub mod business_units;
pub mod cache;
pub mod catalog;
pub mod config;
pub mod dac;
pub mod decisions;
pub mod edge;
pub mod governance;
pub mod guardrails;
pub mod health;
pub mod identity;
pub mod identity_sync;
pub mod import;
pub mod inference;
pub mod learning;
pub mod logs;
pub mod mcp;
pub mod mcp_oauth;
pub mod mcp_openapi;
pub mod mcp_virtual;
pub mod metrics;
pub mod model_routers;
pub mod openapi;
pub mod org;
pub mod projections;
pub mod projects;
pub mod providers;
pub mod rbac;
pub mod relays;
pub mod responses;
pub mod rss;
pub mod sandboxes;
pub mod scim;
pub mod session;
pub mod signals;
pub mod skills;
pub mod skills_serving;
pub mod sso;
pub mod util;
pub mod view_as;
pub mod webhooks;
pub mod ws;

use axum::Router;

use crate::state::SharedState;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .merge(health::routes())
        .merge(openapi::routes())
        .merge(large_bodies(mcp::routes()))
        .merge(mcp_virtual::routes())
        .merge(mcp_oauth::routes())
        .merge(large_bodies(mcp_openapi::routes()))
        .merge(logs::routes())
        .merge(metrics::routes())
        .merge(ws::routes())
        .merge(inference::routes())
        .merge(responses::routes())
        .merge(large_bodies(decisions::routes()))
        .merge(providers::routes())
        .merge(catalog::routes())
        .merge(config::routes())
        .merge(branding::routes())
        .merge(governance::routes())
        .merge(org::routes())
        .merge(access_profiles::routes())
        .merge(rbac::routes())
        .merge(sso::routes())
        .merge(business_units::routes())
        .merge(crate::cluster::api::routes())
        .merge(identity_sync::routes())
        .merge(scim::routes())
        .merge(view_as::routes())
        .merge(projects::routes())
        .merge(crate::adaptive_routing::api::routes())
        .merge(large_bodies(model_routers::routes()))
        .merge(import::routes())
        .merge(projections::routes())
        .merge(learning::routes())
        .merge(signals::routes())
        .merge(session::routes())
        .merge(large_bodies(guardrails::routes()))
        .merge(skills::routes())
        .merge(relays::routes())
        .merge(webhooks::routes())
        .merge(async_inference::routes())
        .merge(rss::routes())
        .merge(large_bodies(agents::routes()))
        .merge(cache::routes())
        .merge(edge::routes())
        .merge(sandboxes::routes())
}

/// Routes that take model input, tool calls or documents, which outgrow axum's
/// 2 MB default: a 413 there would let a large tool call past its guardrails.
fn large_bodies(
    r: axum::Router<crate::state::SharedState>,
) -> axum::Router<crate::state::SharedState> {
    r.layer(axum::extract::DefaultBodyLimit::max(
        inference::MAX_BODY_BYTES,
    ))
}
