//! News feed tests: parser units and `/api/rss/*` against a local feed server.

use axum::{Router, http::header, response::IntoResponse, routing::get};
use serde_json::{Value, json};

use super::*;
use crate::handlers::async_inference::tests::spawn;

const RSS: &str = r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/"><channel>
<title>Example</title><link>https://example.com</link>
<item><title>Older &amp; wiser</title><link>https://example.com/a</link>
  <guid>a-1</guid><pubDate>Mon, 02 Jan 2023 10:00:00 GMT</pubDate>
  <description><![CDATA[<p>Hello <b>world</b></p>]]></description></item>
<item><title>Newer</title><link>https://example.com/b</link>
  <pubDate>Tue, 03 Jan 2023 10:00:00 +0000</pubDate></item>
<item><title>No link</title></item>
<item><title>Bad link</title><link>javascript:alert(1)</link></item>
</channel></rss>"#;

const ATOM: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom"><title>A</title>
<entry><title type="html">Release v1</title><id>tag:x,1</id>
  <link rel="self" href="https://example.org/self"/>
  <link rel="alternate" href="https://example.org/v1"/>
  <updated>2024-05-01T12:00:00Z</updated><summary>First</summary></entry>
</feed>"#;

#[test]
fn parses_rss_and_atom() {
    let items = parse_feed(RSS.as_bytes()).unwrap();
    assert_eq!(items.len(), 3, "entries without a link are dropped");
    assert_eq!(items[0].title, "Newer");
    assert_eq!(
        items[0].guid, "https://example.com/b",
        "guid falls back to link"
    );
    assert_eq!(items[1].title, "Older & wiser");
    assert_eq!(items[1].summary, "Hello world");
    assert_eq!(items[1].guid, "a-1");

    let items = parse_feed(ATOM.as_bytes()).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].link, "https://example.org/v1");
    assert_eq!(items[0].guid, "tag:x,1");
    assert_eq!(
        items[0].published_at.unwrap().to_rfc3339(),
        "2024-05-01T12:00:00+00:00"
    );
    assert!(parse_feed(b"<html><body>hi</body></html>").is_err());
    assert!(parse_feed(b"not xml at all").is_err());
}

#[test]
fn text_cleanup_and_slugs() {
    let long = "x".repeat(400);
    let c = clean_text(&long, MAX_SUMMARY_CHARS);
    assert_eq!(c.chars().count(), MAX_SUMMARY_CHARS);
    assert!(c.ends_with('…'));
    assert!(custom_slug("My Feed!").starts_with("custom-my-feed-"));
    assert!(validate_icon("data:image/png;base64,AAAA").is_ok());
    assert!(validate_icon("data:text/html;base64,AAAA").is_err());
    assert!(validate_icon("https://x.test/logo.png").is_ok());
}

async fn call(method: &str, url: &str, body: Option<Value>) -> (u16, Value) {
    let c = reqwest::Client::new();
    let mut r = c.request(method.parse().unwrap(), url);
    if let Some(b) = body {
        r = r.json(&b);
    }
    let r = r.send().await.unwrap();
    let s = r.status().as_u16();
    (s, r.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn feeds_items_and_settings() {
    let feed = spawn(
        Router::new()
            .route(
                "/rss.xml",
                get(|| async {
                    ([(header::CONTENT_TYPE, "application/rss+xml")], RSS).into_response()
                }),
            )
            .route("/atom.xml", get(|| async { ATOM }))
            .route(
                "/page",
                get(|| async { "<html><body>no feed</body></html>" }),
            ),
    )
    .await;
    let state = crate::state::test_state(None).await;
    state.rss.ensure_schema().await.unwrap();
    state.rss.allow_private_feeds();
    let gw = spawn(crate::server::router(state.clone())).await;

    // Built-ins are seeded; only the release feed is on. Turn it off so the
    // test makes no outbound calls.
    let (_, v) = call("GET", &format!("{gw}/api/rss/feeds"), None).await;
    let feeds = v["feeds"].as_array().unwrap();
    assert_eq!(feeds.len(), 4);
    assert!(feeds.iter().all(|f| f["source"] == "builtin"));
    let builtin = feeds[0]["id"].as_i64().unwrap();
    assert_eq!(feeds[0]["slug"], ANNOUNCEMENTS_SLUG);
    assert_eq!(feeds[0]["enabled"], true);
    let (code, _) = call(
        "PUT",
        &format!("{gw}/api/rss/feeds/{builtin}"),
        Some(json!({"enabled": false})),
    )
    .await;
    assert_eq!(code, 200);
    let (code, _) = call(
        "PUT",
        &format!("{gw}/api/rss/feeds/{builtin}"),
        Some(json!({"name": "x"})),
    )
    .await;
    assert_eq!(code, 400, "built-ins can only be toggled");
    assert_eq!(
        call("DELETE", &format!("{gw}/api/rss/feeds/{builtin}"), None)
            .await
            .0,
        400
    );

    // Custom feeds are probed before saving.
    let (code, v) = call(
        "POST",
        &format!("{gw}/api/rss/feeds"),
        Some(json!({"name": "Page", "url": format!("{feed}/page")})),
    )
    .await;
    assert_eq!(code, 400);
    assert_eq!(
        v["error"]["message"],
        "URL did not return a valid RSS or Atom feed"
    );
    let (code, created) = call(
        "POST",
        &format!("{gw}/api/rss/feeds"),
        Some(json!({"name": "Example", "url": format!("{feed}/rss.xml"), "icon_url": "https://x.test/l.png"})),
    )
    .await;
    assert_eq!(code, 201, "{created}");
    assert_eq!(created["source"], "custom");
    assert_eq!(created["enabled"], true);
    let custom = created["id"].as_i64().unwrap();
    let (code, _) = call(
        "POST",
        &format!("{gw}/api/rss/feeds"),
        Some(json!({"name": "Atom", "url": format!("{feed}/atom.xml")})),
    )
    .await;
    assert_eq!(code, 201);

    let (code, v) = call("GET", &format!("{gw}/api/rss/items?limit=3"), None).await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["enabled"], true);
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["title"], "Release v1", "newest first across feeds");
    assert_eq!(items[1]["title"], "Newer");
    assert!(
        items[1]["id"]
            .as_str()
            .unwrap()
            .starts_with("custom-example-")
    );
    assert_eq!(v["feed_icons"][custom.to_string()], "https://x.test/l.png");
    assert!(
        items
            .iter()
            .all(|i| i["link"].as_str().unwrap().starts_with("https://"))
    );
    assert_eq!(v["errors"], json!([]));
    assert_eq!(
        call("GET", &format!("{gw}/api/rss/items?limit=0"), None)
            .await
            .0,
        400
    );

    // A feed that stops answering is reported, the rest still render.
    let (code, _) = call(
        "PUT",
        &format!("{gw}/api/rss/feeds/{custom}"),
        Some(json!({"enabled": true})),
    )
    .await;
    assert_eq!(code, 200);
    sqlx::query("UPDATE rss_feeds SET url = 'http://127.0.0.1:1/gone' WHERE id = ?")
        .bind(custom)
        .execute(&state.db)
        .await
        .unwrap();
    let (_, v) = call("GET", &format!("{gw}/api/rss/items"), None).await;
    assert_eq!(v["errors"][0]["feed_id"], custom);
    assert_eq!(v["errors"][0]["message"], UNAVAILABLE);
    assert_eq!(v["items"].as_array().unwrap().len(), 1);

    // News off: empty, no fetching.
    let (code, v) = call(
        "PUT",
        &format!("{gw}/api/rss/settings"),
        Some(json!({"enabled": false})),
    )
    .await;
    assert_eq!((code, v["enabled"].as_bool()), (200, Some(false)));
    assert_eq!(
        call("PUT", &format!("{gw}/api/rss/settings"), Some(json!({})))
            .await
            .0,
        400
    );
    let (_, v) = call("GET", &format!("{gw}/api/rss/items"), None).await;
    assert_eq!(v, json!({"enabled": false, "items": [], "errors": []}));
    assert_eq!(
        call("GET", &format!("{gw}/api/rss/settings"), None).await.1["enabled"],
        false
    );

    let (code, v) = call("DELETE", &format!("{gw}/api/rss/feeds/{custom}"), None).await;
    assert_eq!((code, v["message"].as_str()), (200, Some("Feed deleted")));
    assert_eq!(
        call("DELETE", &format!("{gw}/api/rss/feeds/{custom}"), None)
            .await
            .0,
        404
    );
    assert_eq!(
        call("DELETE", &format!("{gw}/api/rss/feeds/abc"), None)
            .await
            .0,
        400
    );
}

#[tokio::test]
async fn loopback_feeds_are_refused_by_default() {
    let state = crate::state::test_state(None).await;
    let r = state.rss.fetch("http://127.0.0.1:9/rss.xml").await;
    assert!(r.unwrap_err().starts_with("invalid feed url:"));
}
