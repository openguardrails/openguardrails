//! Compiled relay: routes, header matchers, stream globs and the per-call
//! plan (Bifrost `core/relay/routes.go`, `endpoint.go`).

use std::collections::HashMap;

use crate::bodyoverrides::BodyOverrides;
use crate::config::RelayConfig;
use crate::glob::RouteGlob;
use crate::routeorder::{header_matches, is_header_glob};
use crate::usage::ResolvedUsage;

#[derive(Debug, Clone)]
pub struct HeaderMatch {
    pub name: String,
    pub glob: String,
    literal: bool,
}

#[derive(Debug, Clone)]
pub struct CompiledRoute {
    pub method: String,
    pub glob: RouteGlob,
    pub headers: Vec<HeaderMatch>,
    pub billable: bool,
    pub disabled: bool,
    pub stream: Option<bool>,
    pub usage: ResolvedUsage,
    pub body_overrides: BodyOverrides,
}

/// How a reply is relayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamMode {
    /// The reply's Content-Type decides (`text/event-stream` streams).
    Auto,
    On,
    Off,
}

/// The decision for one call.
#[derive(Debug, Clone)]
pub struct Plan {
    pub allowed: bool,
    /// Index into `routes[]`, `None` when no route matched.
    pub index: Option<usize>,
    pub disabled_match: bool,
    pub usage: ResolvedUsage,
    pub billing: bool,
    pub stream: StreamMode,
}

/// Only POST is billable by default.
pub fn billable_by_default(method: &str, explicit: Option<bool>) -> bool {
    explicit.unwrap_or_else(|| method.eq_ignore_ascii_case("POST"))
}

/// A relay compiled for serving.
#[derive(Debug, Clone)]
pub struct CompiledRelay {
    pub cfg: RelayConfig,
    pub usage: ResolvedUsage,
    /// By their index in the config.
    pub routes: Vec<CompiledRoute>,
    /// Indices into `routes` in the order they are tried: most specific first.
    order: Vec<usize>,
    pub stream_globs: Vec<RouteGlob>,
    /// Forced fields of calls no route matches (`skip_route_check`).
    pub body_overrides: BodyOverrides,
    /// Extra headers by lower-cased name, resolved (what the upstream receives).
    pub operator_headers: HashMap<String, String>,
    /// Extra headers by lower-cased name for log rows (env/vault values redacted).
    pub operator_log_headers: HashMap<String, String>,
}

impl CompiledRelay {
    pub fn new(cfg: RelayConfig) -> Self {
        let ignore = cfg.ignore_upstream_cost;
        let usage = ResolvedUsage::resolve(cfg.usage.as_ref(), None, ignore);
        let routes = cfg
            .routes
            .iter()
            .map(|r| {
                let mut headers: Vec<HeaderMatch> = r
                    .headers
                    .iter()
                    .map(|(n, g)| HeaderMatch {
                        name: n.to_ascii_lowercase(),
                        glob: g.clone(),
                        literal: !is_header_glob(g),
                    })
                    .collect();
                headers.sort_by(|a, b| a.name.cmp(&b.name));
                CompiledRoute {
                    method: r.method.to_ascii_uppercase(),
                    glob: RouteGlob::compile(&r.path),
                    headers,
                    billable: billable_by_default(&r.method, r.billable),
                    disabled: r.enabled == Some(false),
                    stream: r.stream,
                    usage: ResolvedUsage::resolve(cfg.usage.as_ref(), r.usage.as_ref(), ignore),
                    // Validated when the config was saved.
                    body_overrides: BodyOverrides::for_route(
                        &cfg.body_overrides,
                        &r.body_overrides,
                        r.inherit_body_overrides != Some(false),
                    )
                    .unwrap_or_default(),
                }
            })
            .collect();
        let stream_globs = cfg
            .streaming
            .as_ref()
            .map(|s| s.paths.iter().map(|p| RouteGlob::compile(p)).collect())
            .unwrap_or_default();
        let operator_headers = cfg
            .extra_headers
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.value()))
            .collect();
        let operator_log_headers = cfg
            .extra_headers
            .iter()
            .map(|(k, v)| {
                let shown = if v.is_ref() {
                    "<redacted>".to_string()
                } else {
                    v.value()
                };
                (k.to_ascii_lowercase(), shown)
            })
            .collect();
        let order = crate::routeorder::match_order(&cfg.routes);
        let body_overrides = BodyOverrides::compile(&cfg.body_overrides).unwrap_or_default();
        Self {
            cfg,
            body_overrides,
            usage,
            routes,
            order,
            stream_globs,
            operator_headers,
            operator_log_headers,
        }
    }

    /// The value a header carries upstream: the relay's extra header wins, else the caller's.
    pub fn header_value<'a>(
        &'a self,
        name: &str,
        headers: &'a HashMap<String, String>,
    ) -> Option<&'a str> {
        self.operator_headers
            .get(name)
            .or_else(|| headers.get(name))
            .map(String::as_str)
    }

    fn route_headers_match(
        &self,
        route: &CompiledRoute,
        headers: &HashMap<String, String>,
    ) -> bool {
        route.headers.iter().all(|h| {
            let Some(v) = self.header_value(&h.name, headers) else {
                return false;
            };
            if h.literal {
                return v == h.glob;
            }
            header_matches(&h.glob, v)
        })
    }

    /// The most specific route whose method, path and headers fit.
    pub fn match_route(
        &self,
        method: &str,
        path: &str,
        headers: &HashMap<String, String>,
    ) -> Option<usize> {
        let upper = method.to_ascii_uppercase();
        let segs: Vec<&str> = path.strip_prefix('/').unwrap_or(path).split('/').collect();
        self.order.iter().copied().find(|i| {
            let r = &self.routes[*i];
            r.method == upper
                && r.glob.matches_segments(&segs)
                && (r.headers.is_empty() || self.route_headers_match(r, headers))
        })
    }

    /// The forced body fields of a planned call.
    pub fn body_overrides(&self, route: Option<usize>) -> &BodyOverrides {
        match route {
            Some(i) => &self.routes[i].body_overrides,
            None => &self.body_overrides,
        }
    }

    /// `body` with the call's forced fields. An error refuses the call; `Some`
    /// replaces the body, and the flag says it was created, so the call needs
    /// a JSON content type.
    pub fn force_body(
        &self,
        route: Option<usize>,
        method: &str,
        content_type: &str,
        body: &[u8],
    ) -> Result<Option<(Vec<u8>, bool)>, String> {
        let out = self
            .body_overrides(route)
            .apply(method, content_type, body)?;
        if let (Some((_, true)), Some(ct)) = (&out, self.operator_headers.get("content-type"))
            && !crate::bodyoverrides::is_json_type(ct)
        {
            return Err(format!(
                "this route creates a JSON body for its forced fields, but the relay's extra headers set Content-Type to {ct:?}"
            ));
        }
        Ok(out)
    }

    /// For the log row: the value that selected the route, per matched header.
    pub fn matched_headers(
        &self,
        index: usize,
        headers: &HashMap<String, String>,
    ) -> HashMap<String, String> {
        self.routes[index]
            .headers
            .iter()
            .filter_map(|h| {
                let v = self
                    .operator_log_headers
                    .get(&h.name)
                    .or_else(|| headers.get(&h.name))?;
                Some((h.name.clone(), v.clone()))
            })
            .collect()
    }

    pub fn stream_mode(&self, route: Option<usize>, path: &str) -> StreamMode {
        if let Some(s) = route.and_then(|i| self.routes[i].stream) {
            return if s { StreamMode::On } else { StreamMode::Off };
        }
        if self.stream_globs.iter().any(|g| g.matches(path)) {
            return StreamMode::On;
        }
        StreamMode::Auto
    }

    pub fn plan(&self, method: &str, path: &str, headers: &HashMap<String, String>) -> Plan {
        let index = self.match_route(method, path, headers);
        let disabled_match = index.is_some_and(|i| self.routes[i].disabled);
        let allowed = (self.cfg.skip_route_check || index.is_some()) && !disabled_match;
        let (usage, billing) = match index {
            Some(i) => (self.routes[i].usage.clone(), self.routes[i].billable),
            None => (self.usage.clone(), billable_by_default(method, None)),
        };
        Plan {
            allowed,
            index,
            disabled_match,
            usage,
            billing,
            stream: self.stream_mode(index, path),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn relay(v: serde_json::Value) -> CompiledRelay {
        CompiledRelay::new(serde_json::from_value(v).unwrap())
    }

    #[test]
    fn first_match_wins_and_disabled_refuses() {
        let r = relay(json!({
            "name": "s", "base_url": "https://x",
            "routes": [
                {"method": "GET", "path": "/results/latest", "billable": true},
                {"method": "GET", "path": "/results/*"},
                {"method": "DELETE", "path": "/results/*", "enabled": false},
                {"method": "POST", "path": "/search"}
            ]
        }));
        let h = HashMap::new();
        let p = r.plan("GET", "/results/latest", &h);
        assert_eq!(p.index, Some(0));
        assert!(p.billing);
        let p = r.plan("get", "/results/abc", &h);
        assert_eq!(p.index, Some(1));
        assert!(!p.billing);
        let p = r.plan("DELETE", "/results/abc", &h);
        assert!(!p.allowed && p.disabled_match);
        let p = r.plan("POST", "/search", &h);
        assert!(p.allowed && p.billing);
        assert!(!r.plan("POST", "/other", &h).allowed);
    }

    #[test]
    fn header_matching_and_streaming() {
        let r = relay(json!({
            "name": "t", "base_url": "https://x",
            "extra_headers": {"X-Team": "research"},
            "streaming": {"paths": ["/v1/speech/*/stream"]},
            "routes": [
                {"method": "POST", "path": "/", "headers": {"X-Amz-Target": "Svc.Translate*"}},
                {"method": "POST", "path": "/", "headers": {"X-Amz-Target": "Svc.List*"}, "billable": false},
                {"method": "POST", "path": "/team", "headers": {"x-team": "research"}},
                {"method": "POST", "path": "/v1/speech/*"},
                {"method": "POST", "path": "/v1/speech/*/stream"},
                {"method": "POST", "path": "/never", "stream": false}
            ]
        }));
        let mut h = HashMap::new();
        h.insert("x-amz-target".to_string(), "Svc.ListLanguages".to_string());
        let p = r.plan("POST", "/", &h);
        assert_eq!(p.index, Some(1));
        assert!(!p.billing);
        h.insert("x-amz-target".to_string(), "Svc.TranslateText".to_string());
        assert_eq!(r.plan("POST", "/", &h).index, Some(0));
        h.clear();
        assert!(!r.plan("POST", "/", &h).allowed);
        // The relay's own extra header satisfies a matcher (and wins over the caller's).
        h.insert("x-team".to_string(), "other".to_string());
        assert_eq!(r.plan("POST", "/team", &h).index, Some(2));
        assert_eq!(r.plan("POST", "/v1/speech/a", &h).stream, StreamMode::Auto);
        assert_eq!(
            r.plan("POST", "/v1/speech/a/stream", &h).stream,
            StreamMode::On
        );
        assert_eq!(r.plan("POST", "/never", &h).stream, StreamMode::Off);
    }
}
