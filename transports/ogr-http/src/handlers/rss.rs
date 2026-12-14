//! News feeds (`/api/rss/*`) behind the Console's news tab. Shapes follow
//! Bifrost's `handlers/rssfeeds.go` and `framework/rssfeed`.
//!
//! Feeds live in the `rss_feeds` table; built-in feeds are seeded on start
//! (only toggleable), custom feeds are added by admins. Items are fetched on
//! the server (SSRF-guarded: public addresses only), cached 15 minutes (2
//! after a failure), parsed as RSS 2.0 / RDF / Atom, 20 newest per feed.
//! A feed that fails is listed in `errors`; the endpoint never fails because
//! of a feed. The gateway-wide switch is `config_kv["rss_news_enabled"]`
//! (missing = on).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, put},
};
use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat, TimeZone, Utc};
use ogr_framework::db::{SqlitePool, sqlx};
use quick_xml::events::Event;
use serde::Serialize;
use serde_json::{Value, json};

use super::config::{ApiErr, err};
use crate::state::SharedState;

const CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const ERROR_TTL: Duration = Duration::from_secs(2 * 60);
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_DEADLINE: Duration = Duration::from_secs(15);
const MAX_FEED_BYTES: usize = 2 << 20;
const MAX_ITEMS_PER_FEED: usize = 20;
const MAX_SUMMARY_CHARS: usize = 280;
const MAX_TITLE_CHARS: usize = 300;
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 100;
const NEWS_ENABLED_KEY: &str = "rss_news_enabled";
const UNAVAILABLE: &str = "feed could not be loaded";
const USER_AGENT: &str = "OpenGuardrails-RSS/1.0 (+https://openguardrails.com)";

/// The built-in feed whose failures are only logged (Bifrost's announcements feed).
pub const ANNOUNCEMENTS_SLUG: &str = "openguardrails";

/// `(slug, name, url, icon, enabled by default)`.
const BUILTIN_FEEDS: &[(&str, &str, &str, &str, bool)] = &[
    (
        ANNOUNCEMENTS_SLUG,
        "OpenGuardrails Releases",
        "https://github.com/openguardrails/openguardrails/releases.atom",
        "ogr",
        true,
    ),
    (
        "openai",
        "OpenAI News",
        "https://openai.com/news/rss.xml",
        "openai",
        false,
    ),
    (
        "gemini",
        "Gemini News",
        "https://blog.google/products/gemini/rss/",
        "gemini",
        false,
    ),
    (
        "cursor",
        "Cursor Changelog",
        "https://cursor.com/changelog/rss.xml",
        "cursor",
        false,
    ),
];

/// One feed row (Bifrost `TableRSSFeed`).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Feed {
    pub id: i64,
    pub slug: String,
    pub name: String,
    pub url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub icon: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub icon_url: String,
    pub source: String,
    pub enabled: bool,
    pub created_at: String,
    pub updated_at: String,
}

type FeedRow = (
    i64,
    String,
    String,
    String,
    String,
    String,
    String,
    bool,
    String,
    String,
);

fn feed_from_row(r: FeedRow) -> Feed {
    Feed {
        id: r.0,
        slug: r.1,
        name: r.2,
        url: r.3,
        icon: r.4,
        icon_url: r.5,
        source: r.6,
        enabled: r.7,
        created_at: r.8,
        updated_at: r.9,
    }
}

const FEED_COLS: &str =
    "id, slug, name, url, icon, icon_url, source, enabled, created_at, updated_at";

/// One parsed feed entry.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub guid: String,
    pub title: String,
    pub link: String,
    pub summary: String,
    pub published_at: Option<DateTime<Utc>>,
}

type Fetched = Result<Vec<Item>, String>;

/// Feed list, settings and the fetched-items cache.
pub struct RssService {
    db: SqlitePool,
    cache: Mutex<HashMap<String, (Instant, Duration, Fetched)>>,
    /// Tests serve feeds from loopback.
    allow_private: AtomicBool,
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

impl RssService {
    pub fn new(db: SqlitePool) -> Arc<Self> {
        Arc::new(Self {
            db,
            cache: Mutex::new(HashMap::new()),
            allow_private: AtomicBool::new(false),
        })
    }

    /// Tests serve feeds from loopback; never called by the gateway.
    #[doc(hidden)]
    #[allow(dead_code)]
    pub fn allow_private_feeds(&self) {
        self.allow_private.store(true, Ordering::Relaxed);
    }

    /// Create the table and seed built-in feeds (missing slugs inserted; name,
    /// URL and icon of existing built-ins refreshed; `enabled` kept).
    pub async fn ensure_schema(&self) -> anyhow::Result<()> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS rss_feeds (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                slug TEXT NOT NULL UNIQUE,
                name TEXT NOT NULL,
                url TEXT NOT NULL,
                icon TEXT NOT NULL DEFAULT '',
                icon_url TEXT NOT NULL DEFAULT '',
                source TEXT NOT NULL DEFAULT 'custom',
                enabled INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
        )
        .execute(&self.db)
        .await?;
        for (slug, name, url, icon, enabled) in BUILTIN_FEEDS {
            let ts = now();
            sqlx::query(
                "INSERT INTO rss_feeds (slug, name, url, icon, icon_url, source, enabled, created_at, updated_at)
                 VALUES (?, ?, ?, ?, '', 'builtin', ?, ?, ?)
                 ON CONFLICT(slug) DO UPDATE SET name = excluded.name, url = excluded.url, icon = excluded.icon
                 WHERE rss_feeds.source = 'builtin'",
            )
            .bind(slug)
            .bind(name)
            .bind(url)
            .bind(icon)
            .bind(enabled)
            .bind(&ts)
            .bind(&ts)
            .execute(&self.db)
            .await?;
        }
        Ok(())
    }

    pub async fn list(&self) -> sqlx::Result<Vec<Feed>> {
        let rows: Vec<FeedRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {FEED_COLS} FROM rss_feeds ORDER BY source ASC, id ASC"
        )))
        .fetch_all(&self.db)
        .await?;
        Ok(rows.into_iter().map(feed_from_row).collect())
    }

    pub async fn get(&self, id: i64) -> sqlx::Result<Option<Feed>> {
        let row: Option<FeedRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {FEED_COLS} FROM rss_feeds WHERE id = ?"
        )))
        .bind(id)
        .fetch_optional(&self.db)
        .await?;
        Ok(row.map(feed_from_row))
    }

    async fn insert(&self, f: &Feed) -> sqlx::Result<i64> {
        let r = sqlx::query(
            "INSERT INTO rss_feeds (slug, name, url, icon, icon_url, source, enabled, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&f.slug)
        .bind(&f.name)
        .bind(&f.url)
        .bind(&f.icon)
        .bind(&f.icon_url)
        .bind(&f.source)
        .bind(f.enabled)
        .bind(&f.created_at)
        .bind(&f.updated_at)
        .execute(&self.db)
        .await?;
        Ok(r.last_insert_rowid())
    }

    async fn update(&self, f: &Feed) -> sqlx::Result<()> {
        sqlx::query(
            "UPDATE rss_feeds SET name = ?, url = ?, icon_url = ?, enabled = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&f.name)
        .bind(&f.url)
        .bind(&f.icon_url)
        .bind(f.enabled)
        .bind(&f.updated_at)
        .bind(f.id)
        .execute(&self.db)
        .await?;
        Ok(())
    }

    async fn delete(&self, id: i64) -> sqlx::Result<()> {
        sqlx::query("DELETE FROM rss_feeds WHERE id = ?")
            .bind(id)
            .execute(&self.db)
            .await?;
        Ok(())
    }

    fn forget(&self, url: &str) {
        self.cache.lock().unwrap().remove(url);
    }

    /// Cached fetch (15 min, 2 min after a failure).
    pub async fn items(&self, url: &str) -> Fetched {
        if let Some((at, ttl, r)) = self.cache.lock().unwrap().get(url)
            && at.elapsed() < *ttl
        {
            return r.clone();
        }
        let r = self.fetch(url).await;
        let ttl = if r.is_ok() { CACHE_TTL } else { ERROR_TTL };
        self.cache
            .lock()
            .unwrap()
            .insert(url.to_string(), (Instant::now(), ttl, r.clone()));
        r
    }

    /// Fetch and parse once (uncached). Errors are short reasons.
    pub async fn fetch(&self, raw: &str) -> Fetched {
        let u = url::Url::parse(raw).map_err(|e| format!("invalid feed url: {e}"))?;
        if !matches!(u.scheme(), "http" | "https") {
            return Err("invalid feed url: scheme must be http or https".into());
        }
        let host = u.host_str().unwrap_or_default().to_string();
        let port = u.port_or_known_default().unwrap_or(443);
        let allow_private = self.allow_private.load(Ordering::Relaxed);
        let addrs = ogr_webhooks::ssrf::resolve_checked(&host, port, allow_private)
            .await
            .map_err(|e| format!("invalid feed url: non-public address: {e}"))?;
        let mut b = reqwest::Client::builder()
            .timeout(FETCH_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none());
        if host.parse::<std::net::IpAddr>().is_err() {
            b = b.resolve_to_addrs(&host, &addrs);
        }
        let client = b.build().map_err(|e| format!("fetch feed: {e}"))?;
        let mut resp = client
            .get(u.as_str())
            .header("user-agent", USER_AGENT)
            .header(
                "accept",
                "application/rss+xml, application/atom+xml, application/xml;q=0.9, text/xml;q=0.8, */*;q=0.5",
            )
            .send()
            .await
            .map_err(|e| format!("fetch feed: {e}"))?;
        if resp.status() != reqwest::StatusCode::OK {
            return Err(format!(
                "fetch feed: unexpected status {}",
                resp.status().as_u16()
            ));
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| format!("fetch feed: {e}"))? {
            body.extend_from_slice(&chunk);
            if body.len() > MAX_FEED_BYTES {
                return Err("feed exceeds the 2 MB size limit".into());
            }
        }
        parse_feed(&body)
    }
}

// ------------------------------------------------------------- parsing

/// Parse RSS 2.0, RSS 1.0 (RDF) or Atom into items, newest first, at most 20.
pub fn parse_feed(data: &[u8]) -> Fetched {
    let mut reader = quick_xml::Reader::from_reader(data);
    reader.config_mut().check_end_names = false;
    let mut buf = Vec::new();
    let mut root: Option<String> = None;
    let mut items: Vec<Item> = Vec::new();
    // Current entry being collected: field name -> text.
    let mut cur: Option<HashMap<String, String>> = None;
    let mut links: Vec<(String, String)> = Vec::new(); // (rel, href) for Atom
    let mut field: Option<String> = None;
    let mut depth_in_entry = 0usize;
    loop {
        let ev = match reader.read_event_into(&mut buf) {
            Ok(ev) => ev,
            Err(e) => {
                if root.is_none() {
                    return Err(format!("parse feed: {e}"));
                }
                break;
            }
        };
        match ev {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let is_empty = matches!(ev, Event::Empty(_));
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_lowercase();
                if root.is_none() {
                    root = Some(name.clone());
                    if !matches!(name.as_str(), "rss" | "rdf" | "feed") {
                        return Err("not an RSS or Atom feed".into());
                    }
                    continue;
                }
                if cur.is_none() && !is_empty && (name == "item" || name == "entry") {
                    cur = Some(HashMap::new());
                    links.clear();
                    depth_in_entry = 0;
                    continue;
                }
                if cur.is_some() {
                    if name == "link" {
                        let mut rel = String::new();
                        let mut href = String::new();
                        for a in e.attributes().flatten() {
                            let k =
                                String::from_utf8_lossy(a.key.local_name().as_ref()).to_string();
                            let v = a
                                .unescape_value()
                                .map(|c| c.into_owned())
                                .unwrap_or_else(|_| String::from_utf8_lossy(&a.value).into_owned());
                            match k.as_str() {
                                "rel" => rel = v,
                                "href" => href = v,
                                _ => {}
                            }
                        }
                        if !href.is_empty() {
                            links.push((rel, href));
                        }
                    }
                    if !is_empty {
                        if depth_in_entry == 0 {
                            field = Some(name);
                        }
                        depth_in_entry += 1;
                    }
                }
            }
            Event::End(e) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_lowercase();
                if cur.is_some() && depth_in_entry == 0 && (name == "item" || name == "entry") {
                    if let Some(item) = normalize(cur.take().unwrap_or_default(), &links) {
                        items.push(item);
                    }
                    field = None;
                    continue;
                }
                if cur.is_some() && depth_in_entry > 0 {
                    depth_in_entry -= 1;
                    if depth_in_entry == 0 {
                        field = None;
                    }
                }
            }
            Event::Text(t) => {
                if let (Some(c), Some(f)) = (cur.as_mut(), field.as_ref()) {
                    let s = t
                        .unescape()
                        .map(|c| c.into_owned())
                        .unwrap_or_else(|_| String::from_utf8_lossy(&t).into_owned());
                    c.entry(f.clone()).or_default().push_str(&s);
                }
            }
            Event::CData(t) => {
                if let (Some(c), Some(f)) = (cur.as_mut(), field.as_ref()) {
                    c.entry(f.clone())
                        .or_default()
                        .push_str(&String::from_utf8_lossy(&t));
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    if root.is_none() {
        return Err("not an RSS or Atom feed".into());
    }
    // Stable: undated entries keep document order.
    items.sort_by_key(|i| std::cmp::Reverse(i.published_at));
    items.truncate(MAX_ITEMS_PER_FEED);
    Ok(items)
}

fn normalize(mut f: HashMap<String, String>, links: &[(String, String)]) -> Option<Item> {
    let mut take = |k: &str| {
        f.remove(k)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let text_link = take("link");
    let link = links
        .iter()
        .find(|(rel, _)| rel.is_empty() || rel == "alternate")
        .or(links.first())
        .map(|(_, h)| h.trim().to_string())
        .or(text_link)?;
    let title = clean_text(&take("title")?, MAX_TITLE_CHARS);
    if title.is_empty() || link.is_empty() {
        return None;
    }
    let summary = take("description")
        .or_else(|| take("summary"))
        .or_else(|| take("encoded"))
        .or_else(|| take("content"))
        .unwrap_or_default();
    let guid = take("guid")
        .or_else(|| take("id"))
        .unwrap_or_else(|| link.clone());
    let date = take("pubdate")
        .or_else(|| take("published"))
        .or_else(|| take("date"))
        .or_else(|| take("updated"));
    Some(Item {
        guid,
        title,
        link,
        summary: clean_text(&summary, MAX_SUMMARY_CHARS),
        published_at: date.as_deref().and_then(parse_date),
    })
}

/// Strip markup, decode common entities, collapse whitespace, truncate.
fn clean_text(v: &str, limit: usize) -> String {
    let mut out = String::with_capacity(v.len());
    let mut in_tag = false;
    for c in v.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    for (e, r) in [
        ("&nbsp;", " "),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&apos;", "'"),
        ("&rsquo;", "\u{2019}"),
        ("&lsquo;", "\u{2018}"),
        ("&mdash;", "\u{2014}"),
        ("&ndash;", "\u{2013}"),
        ("&hellip;", "\u{2026}"),
        ("&amp;", "&"),
    ] {
        out = out.replace(e, r);
    }
    let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= limit {
        return collapsed;
    }
    let cut: String = collapsed.chars().take(limit - 1).collect();
    format!("{}…", cut.trim_end())
}

fn parse_date(v: &str) -> Option<DateTime<Utc>> {
    let v = v.trim();
    if let Ok(t) = DateTime::parse_from_rfc2822(v) {
        return Some(t.with_timezone(&Utc));
    }
    if let Ok(t) = DateTime::parse_from_rfc3339(v) {
        return Some(t.with_timezone(&Utc));
    }
    for fmt in [
        "%a, %d %b %Y %H:%M:%S GMT",
        "%d %b %Y %H:%M:%S GMT",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(t) = NaiveDateTime::parse_from_str(v, fmt) {
            return Some(Utc.from_utc_datetime(&t));
        }
    }
    for fmt in ["%Y-%m-%d", "%b %d, %Y", "%B %d, %Y", "%d %b %Y", "%d %B %Y"] {
        if let Ok(d) = NaiveDate::parse_from_str(v, fmt) {
            return d.and_hms_opt(0, 0, 0).map(|t| Utc.from_utc_datetime(&t));
        }
    }
    None
}

fn is_web_url(raw: &str) -> bool {
    url::Url::parse(raw).is_ok_and(|u| {
        matches!(u.scheme(), "http" | "https") && u.host_str().is_some_and(|h| !h.is_empty())
    })
}

// --------------------------------------------------------------- routes

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/rss/feeds", get(list_feeds).post(create_feed))
        .route("/api/rss/feeds/{id}", put(update_feed).delete(delete_feed))
        .route("/api/rss/items", get(list_items))
        .route("/api/rss/settings", get(get_settings).put(update_settings))
}

/// Bootstrap slot 6: feed table and built-in feeds.
pub async fn bootstrap(state: &SharedState) -> anyhow::Result<()> {
    state.rss.ensure_schema().await
}

fn db_err(e: sqlx::Error) -> ApiErr {
    tracing::warn!(error = %e, "rss feed store operation failed");
    err(500, "Failed to update rss feed")
}

async fn news_enabled(state: &SharedState) -> Result<bool, ApiErr> {
    let v = state
        .store
        .kv_get(NEWS_ENABLED_KEY)
        .await
        .map_err(|_| err(500, "Failed to read news settings"))?;
    Ok(v.and_then(|v| v.as_bool()).unwrap_or(true))
}

async fn list_feeds(State(state): State<SharedState>) -> Result<Json<Value>, ApiErr> {
    let feeds = state
        .rss
        .list()
        .await
        .map_err(|_| err(500, "Failed to list rss feeds"))?;
    Ok(Json(json!({ "feeds": feeds })))
}

fn validate_input(name: &str, url: &str) -> Result<(String, String), ApiErr> {
    let (name, url) = (name.trim(), url.trim());
    if name.is_empty() || name.chars().count() > 120 {
        return Err(err(
            400,
            "name is required and must not exceed 120 characters",
        ));
    }
    if url.is_empty() || url.len() > 2048 || !is_web_url(url) {
        return Err(err(400, "url must be an http or https URL"));
    }
    Ok((name.to_string(), url.to_string()))
}

const ICON_TYPES: &[&str] = &[
    "png",
    "jpeg",
    "gif",
    "webp",
    "svg+xml",
    "x-icon",
    "vnd.microsoft.icon",
];

fn validate_icon(raw: &str) -> Result<String, ApiErr> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(String::new());
    }
    if let Some(rest) = raw.strip_prefix("data:image/") {
        let ok = raw.len() <= 128 << 10
            && rest.split_once(";base64,").is_some_and(|(ty, data)| {
                ICON_TYPES.contains(&ty)
                    && !data.is_empty()
                    && data
                        .trim_end_matches('=')
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/')
            });
        if !ok {
            return Err(err(
                400,
                "icon_url must be a base64 PNG, JPEG, GIF, WebP, SVG or ICO image under 96 KB",
            ));
        }
        return Ok(raw.to_string());
    }
    if raw.len() <= 2048 && is_web_url(raw) {
        return Ok(raw.to_string());
    }
    Err(err(
        400,
        "icon_url must be an http or https image URL or an uploaded image",
    ))
}

/// Fetch a custom feed once before saving it (Bifrost `probeFeed`).
async fn probe(state: &SharedState, url: &str) -> Result<(), ApiErr> {
    match tokio::time::timeout(REQUEST_DEADLINE, state.rss.fetch(url)).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) if e.starts_with("parse feed:") || e.starts_with("not an RSS") => {
            Err(err(400, "URL did not return a valid RSS or Atom feed"))
        }
        Ok(Err(e)) if e.starts_with("invalid feed url:") => {
            Err(err(400, "URL must be a public http or https address"))
        }
        _ => Err(err(400, "Feed could not be fetched from this URL")),
    }
}

fn custom_slug(name: &str) -> String {
    let mut base = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            base.push(c);
        } else if !base.ends_with('-') {
            base.push('-');
        }
    }
    let mut base = base.trim_matches('-').to_string();
    if base.len() > 40 {
        base = base[..40].trim_matches('-').to_string();
    }
    if base.is_empty() {
        base = "feed".into();
    }
    let n = (Utc::now().timestamp_nanos_opt().unwrap_or_default() % 1_000_000_000) as u64;
    format!("custom-{base}-{}", radix36(n))
}

fn radix36(mut n: u64) -> String {
    const D: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".into();
    }
    let mut s = Vec::new();
    while n > 0 {
        s.push(D[(n % 36) as usize]);
        n /= 36;
    }
    s.reverse();
    String::from_utf8(s).unwrap_or_default()
}

fn body_obj(body: &Bytes) -> Result<serde_json::Map<String, Value>, ApiErr> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(o)) => Ok(o),
        _ => Err(err(400, "Invalid request payload")),
    }
}

fn str_field(o: &serde_json::Map<String, Value>, k: &str) -> Result<Option<String>, ApiErr> {
    match o.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        _ => Err(err(400, "Invalid request payload")),
    }
}

async fn create_feed(State(state): State<SharedState>, body: Bytes) -> Result<Response, ApiErr> {
    let o = body_obj(&body)?;
    let (name, url) = validate_input(
        &str_field(&o, "name")?.unwrap_or_default(),
        &str_field(&o, "url")?.unwrap_or_default(),
    )?;
    let icon_url = validate_icon(&str_field(&o, "icon_url")?.unwrap_or_default())?;
    probe(&state, &url).await?;
    let ts = now();
    let mut feed = Feed {
        id: 0,
        slug: custom_slug(&name),
        name,
        url,
        icon: String::new(),
        icon_url,
        source: "custom".into(),
        enabled: o.get("enabled").and_then(Value::as_bool).unwrap_or(true),
        created_at: ts.clone(),
        updated_at: ts,
    };
    feed.id = state.rss.insert(&feed).await.map_err(|e| match &e {
        sqlx::Error::Database(d) if d.message().contains("UNIQUE") => {
            err(409, "A feed with this name already exists")
        }
        _ => {
            tracing::warn!(error = %e, "failed to create rss feed");
            err(500, "Failed to create rss feed")
        }
    })?;
    Ok((StatusCode::CREATED, Json(feed)).into_response())
}

fn feed_id(raw: &str) -> Result<i64, ApiErr> {
    raw.parse::<i64>()
        .ok()
        .filter(|i| *i > 0 && *i <= u32::MAX as i64)
        .ok_or_else(|| err(400, "invalid feed id"))
}

async fn update_feed(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Feed>, ApiErr> {
    let id = feed_id(&id)?;
    let o = body_obj(&body)?;
    let (name, url, icon) = (
        str_field(&o, "name")?,
        str_field(&o, "url")?,
        str_field(&o, "icon_url")?,
    );
    let mut feed = state
        .rss
        .get(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| err(404, "Feed not found"))?;
    if feed.source == "builtin" && (name.is_some() || url.is_some() || icon.is_some()) {
        return Err(err(400, "Built-in feeds can only be enabled or disabled"));
    }
    let previous = feed.url.clone();
    if name.is_some() || url.is_some() {
        let (n, u) = validate_input(
            name.as_deref().unwrap_or(&feed.name),
            url.as_deref().unwrap_or(&feed.url),
        )?;
        if u != previous {
            probe(&state, &u).await?;
        }
        feed.name = n;
        feed.url = u;
    }
    if let Some(i) = icon {
        feed.icon_url = validate_icon(&i)?;
    }
    if let Some(e) = o.get("enabled").and_then(Value::as_bool) {
        feed.enabled = e;
    }
    feed.updated_at = now();
    state.rss.update(&feed).await.map_err(db_err)?;
    if feed.url != previous {
        state.rss.forget(&previous);
    }
    Ok(Json(feed))
}

async fn delete_feed(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiErr> {
    let id = feed_id(&id)?;
    let feed = state
        .rss
        .get(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| err(404, "Feed not found"))?;
    if feed.source == "builtin" {
        return Err(err(
            400,
            "Built-in feeds cannot be deleted; disable them instead",
        ));
    }
    state.rss.delete(id).await.map_err(db_err)?;
    state.rss.forget(&feed.url);
    Ok(Json(json!({ "message": "Feed deleted" })))
}

async fn get_settings(State(state): State<SharedState>) -> Result<Json<Value>, ApiErr> {
    Ok(Json(json!({ "enabled": news_enabled(&state).await? })))
}

async fn update_settings(
    State(state): State<SharedState>,
    body: Bytes,
) -> Result<Json<Value>, ApiErr> {
    let enabled = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v.get("enabled").and_then(Value::as_bool))
        .ok_or_else(|| err(400, "enabled is required"))?;
    state
        .store
        .kv_set(NEWS_ENABLED_KEY, &json!(enabled))
        .await
        .map_err(|_| err(500, "Failed to update news settings"))?;
    Ok(Json(json!({ "enabled": enabled })))
}

async fn list_items(
    State(state): State<SharedState>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiErr> {
    let limit = match q.get("limit").filter(|s| !s.is_empty()) {
        None => DEFAULT_LIMIT,
        Some(s) => s
            .parse::<usize>()
            .ok()
            .filter(|n| *n >= 1)
            .ok_or_else(|| err(400, "limit must be a positive integer"))?
            .min(MAX_LIMIT),
    };
    if !news_enabled(&state).await? {
        return Ok(Json(json!({ "enabled": false, "items": [], "errors": [] })));
    }
    let feeds: Vec<Feed> = state
        .rss
        .list()
        .await
        .map_err(|_| err(500, "Failed to list rss feeds"))?
        .into_iter()
        .filter(|f| f.enabled)
        .collect();
    let fetches = feeds.iter().map(|f| {
        let svc = state.rss.clone();
        let url = f.url.clone();
        async move {
            tokio::time::timeout(REQUEST_DEADLINE, svc.items(&url))
                .await
                .unwrap_or_else(|_| Err("deadline exceeded".into()))
        }
    });
    let results = futures::future::join_all(fetches).await;
    let mut items: Vec<(Option<DateTime<Utc>>, Value)> = Vec::new();
    let mut errors = Vec::new();
    let mut icons = serde_json::Map::new();
    for (feed, r) in feeds.iter().zip(results) {
        let list = match r {
            Ok(l) => l,
            Err(e) => {
                tracing::debug!(feed = %feed.name, url = %feed.url, error = %e, "rss feed failed");
                if feed.slug != ANNOUNCEMENTS_SLUG {
                    errors.push(
                        json!({"feed_id": feed.id, "feed_name": feed.name, "message": UNAVAILABLE}),
                    );
                }
                continue;
            }
        };
        if !feed.icon_url.is_empty() {
            icons.insert(feed.id.to_string(), json!(feed.icon_url));
        }
        for it in list.into_iter().filter(|i| is_web_url(&i.link)) {
            let mut v = json!({
                "id": format!("{}:{}", feed.slug, it.guid),
                "feed_id": feed.id, "feed_slug": feed.slug, "feed_name": feed.name,
                "feed_url": feed.url, "title": it.title, "link": it.link,
                "published_at": it.published_at.map(|t| t.to_rfc3339_opts(SecondsFormat::Secs, true))
                    .unwrap_or_else(|| "0001-01-01T00:00:00Z".into()),
            });
            if !feed.icon.is_empty() {
                v["feed_icon"] = json!(feed.icon);
            }
            if !it.summary.is_empty() {
                v["summary"] = json!(it.summary);
            }
            items.push((it.published_at, v));
        }
    }
    items.sort_by_key(|i| std::cmp::Reverse(i.0));
    items.truncate(limit);
    let mut out = json!({
        "enabled": true,
        "items": items.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
        "errors": errors,
    });
    if !icons.is_empty() {
        out["feed_icons"] = Value::Object(icons);
    }
    Ok(Json(out))
}

#[cfg(test)]
#[path = "rss_tests.rs"]
mod tests;
