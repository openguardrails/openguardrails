//! `GET /metrics`: Prometheus text exposition of the `ogr_*` metrics
//! (Bifrost telemetry plugin endpoint).

use axum::{
    Router,
    extract::State,
    http::header,
    response::{IntoResponse, Response},
    routing::get,
};

use crate::state::SharedState;

pub fn routes() -> Router<SharedState> {
    Router::new().route("/metrics", get(metrics))
}

async fn metrics(State(s): State<SharedState>) -> Response {
    let body = s
        .observability
        .get()
        .map(|o| o.metrics.render())
        .unwrap_or_default();
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;
    use crate::state::test_state;

    #[tokio::test]
    async fn serves_exposition_format() {
        let app = routes().with_state(test_state(None).await);
        let resp = app
            .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            resp.headers()[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("text/plain; version=0.0.4")
        );
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("# TYPE ogr_upstream_requests_total counter"));
        assert!(text.contains("# TYPE ogr_upstream_latency_seconds histogram"));
    }
}
