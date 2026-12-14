//! Request log store (Bifrost `framework/logstore`).
//!
//! A separate SQLite database (`<app_dir>/logs.db`) holding one row per LLM
//! request (`logs`) and per MCP tool execution (`mcp_tool_logs`), an async
//! batched writer, retention cleanup, and the analytics queries behind the
//! Console's logs and dashboard pages.

mod analytics;
mod model;
mod store;
mod writer;

pub use analytics::{default_bucket_size, dimension_columns};
pub use model::*;
pub use store::LogStore;
pub use writer::{LogEvent, LogWriter, WriterConfig, spawn_retention};

/// Resolve a named period (`1h`, `6h`, `24h`, `7d`, `30d`, `today`,
/// `this_week`, `this_month`) to `(start, end)` (Bifrost `ResolvePeriod`).
/// Calendar periods are computed in UTC.
pub fn resolve_period(
    period: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)> {
    use chrono::{Datelike, Duration, TimeZone, Utc};
    let start = match period {
        "1h" => now - Duration::hours(1),
        "6h" => now - Duration::hours(6),
        "24h" => now - Duration::hours(24),
        "7d" => now - Duration::days(7),
        "30d" => now - Duration::days(30),
        "today" | "this_week" | "this_month" => {
            let d = now.date_naive();
            let d = match period {
                "this_week" => d - Duration::days(d.weekday().num_days_from_monday() as i64),
                "this_month" => d.with_day(1)?,
                _ => d,
            };
            Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0)?)
        }
        _ => return None,
    };
    Some((start, now))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone, Utc};
    use serde_json::json;

    fn log(id: &str, provider: &str, model: &str, status: &str, mins_ago: i64) -> Log {
        let ts = Utc::now() - Duration::minutes(mins_ago);
        Log {
            id: id.into(),
            timestamp: ts,
            created_at: ts,
            object: "chat_completion".into(),
            provider: provider.into(),
            model: model.into(),
            status: status.into(),
            latency: Some(100.0 + mins_ago as f64),
            token_usage: Some(
                json!({"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}),
            ),
            cost: Some(0.01),
            content_summary: format!("hello from {id}"),
            input_history: Some(json!([{"role":"user","content":format!("hello from {id}")}])),
            ..Default::default()
        }
    }

    async fn seeded() -> LogStore {
        let s = LogStore::open_memory().await.unwrap();
        let mut a = log("a", "openai", "gpt-4o", STATUS_SUCCESS, 1);
        a.virtual_key_id = Some("vk1".into());
        a.virtual_key_name = Some("Key One".into());
        a.metadata = Some(json!({"env": "prod"}));
        a.tool_call_names = Some(vec!["bash".into(), "read".into()]);
        a.guardrail_debug = Some(json!({"interventions": [{"rule_name": "pii"}]}));
        let b = log("b", "anthropic", "claude", STATUS_ERROR, 2);
        let mut c = log("c", "openai", "gpt-4o-mini", STATUS_SUCCESS, 3);
        c.team_id = Some("t1".into());
        c.team_name = Some("Team 1".into());
        s.write_batch(&[a, b, c], &[]).await.unwrap();
        s
    }

    #[tokio::test]
    async fn crud_roundtrip() {
        let s = seeded().await;
        let a = s.get_log("a").await.unwrap().unwrap();
        assert_eq!(a.provider, "openai");
        assert_eq!(a.token_usage.as_ref().unwrap()["total_tokens"], 15);
        assert_eq!(a.tool_call_names.as_deref().unwrap(), ["bash", "read"]);
        assert_eq!(a.metadata, Some(json!({"env": "prod"})));
        assert!(s.get_log("zzz").await.unwrap().is_none());
        assert_eq!(s.delete_logs(&["a".into(), "b".into()]).await.unwrap(), 2);
        assert!(s.get_log("a").await.unwrap().is_none());
        assert!(s.has_logs().await.unwrap());
    }

    #[tokio::test]
    async fn search_filters_sort_and_stats() {
        let s = seeded().await;
        let p = Pagination::default();
        let all = s.search(&SearchFilters::default(), &p).await.unwrap();
        assert_eq!(all.pagination.total_count, 3);
        assert_eq!(
            all.logs.iter().map(|l| l.id.as_str()).collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        assert_eq!(all.stats.total_requests, 3);
        assert!((all.stats.success_rate - 66.666).abs() < 0.1);
        assert_eq!(all.stats.total_tokens, 45);

        let f = SearchFilters {
            providers: vec!["openai".into()],
            ..Default::default()
        };
        assert_eq!(s.search(&f, &p).await.unwrap().pagination.total_count, 2);

        let f = SearchFilters {
            status: vec!["error".into()],
            ..Default::default()
        };
        assert_eq!(s.search(&f, &p).await.unwrap().logs[0].id, "b");

        let f = SearchFilters {
            content_search: Some("from c".into()),
            ..Default::default()
        };
        assert_eq!(s.search(&f, &p).await.unwrap().logs[0].id, "c");

        let f = SearchFilters {
            virtual_key_ids: vec!["vk1".into()],
            tool_call_names: vec!["read".into()],
            metadata: vec![("env".into(), vec!["prod".into()])],
            guardrail_outcomes: vec!["blocked".into()],
            ..Default::default()
        };
        assert_eq!(s.search(&f, &p).await.unwrap().logs[0].id, "a");

        let f = SearchFilters {
            start_time: Some(Utc::now() - Duration::seconds(150)),
            ..Default::default()
        };
        assert_eq!(s.search(&f, &p).await.unwrap().pagination.total_count, 2);

        let asc = Pagination {
            sort_by: "latency".into(),
            order: "asc".into(),
            limit: 1,
            ..Default::default()
        };
        let r = s.search(&SearchFilters::default(), &asc).await.unwrap();
        assert_eq!(r.logs.len(), 1);
        assert_eq!(r.logs[0].id, "a");
        assert_eq!(r.pagination.total_count, 3);

        let f = SearchFilters {
            request_id: Some("c".into()),
            providers: vec!["anthropic".into()],
            ..Default::default()
        };
        assert_eq!(s.search(&f, &p).await.unwrap().logs[0].id, "c");
    }

    #[tokio::test]
    async fn histograms_and_rankings() {
        let s = seeded().await;
        let now = Utc::now();
        let f = SearchFilters {
            start_time: Some(now - Duration::hours(1)),
            end_time: Some(now),
            ..Default::default()
        };
        let size = default_bucket_size(f.start_time, f.end_time);
        assert_eq!(size, 60);
        let h = s.histogram(&f, size).await.unwrap();
        let buckets = h["buckets"].as_array().unwrap();
        assert!(buckets.len() >= 60);
        let total: i64 = buckets.iter().map(|b| b["count"].as_i64().unwrap()).sum();
        assert_eq!(total, 3);
        assert!(buckets[0]["timestamp"].as_str().unwrap().ends_with('Z'));

        let c = s.cost_histogram(&f, size).await.unwrap();
        assert_eq!(c["models"], json!(["claude", "gpt-4o", "gpt-4o-mini"]));
        let l = s.provider_latency_histogram(&f, size).await.unwrap();
        assert_eq!(l["providers"], json!(["anthropic", "openai"]));

        let r = s.model_rankings(&f, None).await.unwrap();
        assert_eq!(r["rankings"].as_array().unwrap().len(), 3);
        assert_eq!(r["rankings"][0]["trend"]["has_previous_period"], false);

        let d = s
            .dimension_rankings(&f, "team", None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(d["rankings"][0]["id"], "t1");
        assert_eq!(d["rankings"][0]["name"], "Team 1");
        assert!(
            s.dimension_rankings(&f, "bogus", None)
                .await
                .unwrap()
                .is_none()
        );

        let fd = s.filter_data(&[], None).await.unwrap();
        assert_eq!(fd["models"], json!(["claude", "gpt-4o", "gpt-4o-mini"]));
        assert_eq!(fd["virtual_keys"], json!([{"id":"vk1","name":"Key One"}]));
        assert_eq!(fd["metadata_keys"], json!({"env": ["prod"]}));
        assert_eq!(fd["tool_call_names"], json!(["bash", "read"]));
    }

    #[tokio::test]
    async fn mcp_logs() {
        let s = LogStore::open_memory().await.unwrap();
        // Stored with millisecond precision.
        let now = Utc
            .timestamp_millis_opt(Utc::now().timestamp_millis())
            .unwrap();
        let m = McpToolLog {
            id: "m1".into(),
            request_id: "r1".into(),
            timestamp: now,
            created_at: now,
            tool_name: "create_issue".into(),
            server_label: "github".into(),
            arguments: Some(json!({"title": "bug"})),
            result: Some(json!({"content": []})),
            latency: Some(12.0),
            status: STATUS_SUCCESS.into(),
            ..Default::default()
        };
        s.insert_mcp_log(&m).await.unwrap();
        assert_eq!(s.get_mcp_log("m1").await.unwrap().unwrap(), m);
        let f = McpSearchFilters {
            content_search: Some("bug".into()),
            ..Default::default()
        };
        let r = s.search_mcp(&f, &Pagination::default()).await.unwrap();
        assert_eq!(r.pagination.total_count, 1);
        let st = s.mcp_stats(&McpSearchFilters::default()).await.unwrap();
        assert_eq!(st.success_count, 1);
        assert_eq!(st.success_rate, 100.0);
        let top = s
            .mcp_top_tools(&McpSearchFilters::default(), 10)
            .await
            .unwrap();
        assert_eq!(top["tools"][0]["tool_name"], "create_issue");
        assert_eq!(s.delete_mcp_logs(&["m1".into()]).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn writer_batches_publishes_and_retains() {
        let s = LogStore::open_memory().await.unwrap();
        let w = LogWriter::spawn(s.clone(), WriterConfig::default());
        let mut rx = w.subscribe();
        for i in 0..10 {
            w.enqueue(log(&format!("l{i}"), "openai", "m", STATUS_SUCCESS, 0));
        }
        let mut old = log("old", "openai", "m", STATUS_SUCCESS, 0);
        old.timestamp = Utc.with_ymd_and_hms(2020, 1, 1, 0, 0, 0).unwrap();
        w.enqueue(old);
        w.flush().await;
        assert_eq!(
            s.search(&SearchFilters::default(), &Pagination::default())
                .await
                .unwrap()
                .pagination
                .total_count,
            11
        );
        assert!(matches!(rx.recv().await.unwrap(), LogEvent::Log(_)));
        assert_eq!(w.dropped(), 0);
        let n = s
            .delete_older_than(Utc::now() - Duration::days(30))
            .await
            .unwrap();
        assert_eq!(n, 1);
    }

    #[tokio::test]
    async fn writer_drops_when_full() {
        let s = LogStore::open_memory().await.unwrap();
        let w = LogWriter::spawn(
            s,
            WriterConfig {
                queue_capacity: 1,
                ..Default::default()
            },
        );
        for i in 0..50 {
            w.enqueue(log(&format!("l{i}"), "p", "m", STATUS_SUCCESS, 0));
        }
        assert!(w.dropped() > 0);
    }

    #[test]
    fn periods() {
        let now = Utc.with_ymd_and_hms(2026, 11, 12, 15, 0, 0).unwrap(); // Thursday
        let (s, e) = resolve_period("today", now).unwrap();
        assert_eq!(s, Utc.with_ymd_and_hms(2026, 11, 12, 0, 0, 0).unwrap());
        assert_eq!(e, now);
        let (s, _) = resolve_period("this_week", now).unwrap();
        assert_eq!(s, Utc.with_ymd_and_hms(2026, 11, 9, 0, 0, 0).unwrap());
        let (s, _) = resolve_period("this_month", now).unwrap();
        assert_eq!(s, Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap());
        assert_eq!(
            resolve_period("1h", now).unwrap().0,
            now - Duration::hours(1)
        );
        assert!(resolve_period("nope", now).is_none());
    }
}
