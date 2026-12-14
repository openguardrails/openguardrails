//! Agent cards: fetch, normalize, inspect, pick upstream interfaces, and
//! rewrite the card the gateway serves (Bifrost `resolveCard`, `inspectCard`,
//! `gatewayCardWithExtensions`).
//!
//! Cards are handled as JSON (A2A v1 ProtoJSON). OpenAPI-style security
//! declarations (`securitySchemes.*.type`, `security`) are normalized to the
//! v1 wrapper shape (`{"httpAuthSecurityScheme": {...}}`, `securityRequirements`).

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};
use url::Url;

use crate::config::{UpstreamAuth, origin_of};
use crate::protocol::Binding;

/// Cards larger than this are rejected.
pub const MAX_CARD_BYTES: usize = 1 << 20;
const MAX_EXTENSIONS: usize = 32;
const MAX_EXTENSION_URI: usize = 2048;
const MAX_EXTENSION_PARAMS: usize = 64 * 1024;
/// Security scheme name the gateway adds for its own virtual key.
pub const VK_SCHEME: &str = "ogrVirtualKey";

const WRAPPERS: &[(&str, &str)] = &[
    ("apiKey", "apiKeySecurityScheme"),
    ("http", "httpAuthSecurityScheme"),
    ("mutualTLS", "mtlsSecurityScheme"),
    ("oauth2", "oauth2SecurityScheme"),
    ("openIdConnect", "openIdConnectSecurityScheme"),
];

/// Normalize OpenAPI-style security declarations to the A2A v1 wrapper shape.
pub fn normalize(mut card: Value) -> Value {
    let Some(o) = card.as_object_mut() else {
        return card;
    };
    if let Some(Value::Object(schemes)) = o.get_mut("securitySchemes") {
        for (_, scheme) in schemes.iter_mut() {
            let Some(so) = scheme.as_object_mut() else {
                continue;
            };
            let Some(t) = so.get("type").and_then(Value::as_str).map(String::from) else {
                continue;
            };
            let Some((_, wrapper)) = WRAPPERS.iter().find(|(k, _)| *k == t) else {
                continue;
            };
            let mut inner = so.clone();
            inner.remove("type");
            if t == "apiKey"
                && let Some(loc) = inner.remove("in")
            {
                inner.insert("location".into(), loc);
            }
            let mut w = Map::new();
            w.insert((*wrapper).to_string(), Value::Object(inner));
            *scheme = Value::Object(w);
        }
    }
    if let Some(Value::Array(reqs)) = o.remove("security") {
        let wrapped: Vec<Value> = reqs.into_iter().map(|r| json!({"schemes": r})).collect();
        o.entry("securityRequirements")
            .or_insert(Value::Array(wrapped));
    }
    card
}

fn s(v: &Value, k: &str) -> String {
    v.get(k)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn str_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// `securityRequirements` as sorted lists of scheme names (outer = OR, inner = AND).
pub fn requirements(v: Option<&Value>) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = v
        .and_then(Value::as_array)
        .map(|reqs| {
            reqs.iter()
                .map(|r| {
                    let schemes = r.get("schemes").unwrap_or(r);
                    let mut names: Vec<String> = schemes
                        .as_object()
                        .map(|m| m.keys().cloned().collect())
                        .unwrap_or_default();
                    names.sort();
                    names
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort_by_key(|a| a.join("\u{0}"));
    out
}

/// One upstream interface the gateway can call.
#[derive(Debug, Clone, PartialEq)]
pub struct Interface {
    pub url: String,
    pub binding: Binding,
    pub protocol_version: String,
    pub tenant: String,
}

fn is_loopback_host(h: &str) -> bool {
    h.eq_ignore_ascii_case("localhost")
        || h.trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Eligible upstream interfaces in card order: A2A v1, JSON-RPC or HTTP+JSON,
/// absolute http(s) URL without credentials; an https card cannot downgrade
/// to plaintext except on loopback. gRPC is recognized but not proxied yet.
pub fn interfaces(card: &Value, card_url: &str) -> Vec<Interface> {
    let require_tls = card_url.to_ascii_lowercase().starts_with("https://");
    card.get("supportedInterfaces")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|i| {
                    let version = s(i, "protocolVersion");
                    if version.split('.').next() != Some("1") {
                        return None;
                    }
                    let binding = Binding::parse(&s(i, "protocolBinding"))?;
                    let url = s(i, "url");
                    let u = Url::parse(&url).ok()?;
                    if !matches!(u.scheme(), "http" | "https")
                        || u.host_str().is_none()
                        || !u.username().is_empty()
                        || u.password().is_some()
                    {
                        return None;
                    }
                    if require_tls
                        && u.scheme() == "http"
                        && !is_loopback_host(u.host_str().unwrap_or_default())
                    {
                        return None;
                    }
                    Some(Interface {
                        url,
                        binding,
                        protocol_version: version,
                        tenant: s(i, "tenant"),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Origins of advertised interfaces outside the card's origin that are not yet
/// permitted (shown as warnings when inspecting).
pub fn foreign_origins(card: &Value, card_url: &str, permitted: &[String]) -> Vec<String> {
    let Ok(cu) = Url::parse(card_url) else {
        return vec![];
    };
    let own = origin_of(&cu);
    let mut out = BTreeSet::new();
    for i in interfaces(card, card_url) {
        if let Ok(u) = Url::parse(&i.url) {
            let o = origin_of(&u);
            if o != own && !permitted.contains(&o) {
                out.insert(o);
            }
        }
    }
    out.into_iter().collect()
}

/// Whether configured `security_schemes` satisfy one complete card requirement.
pub fn validate_auth_match(card: &Value, auth: Option<&UpstreamAuth>) -> Result<(), String> {
    let Some(auth) = auth else {
        return Ok(());
    };
    if auth.kind == crate::config::AuthType::None || auth.security_schemes.is_empty() {
        return Ok(());
    }
    let declared = card.get("securitySchemes").and_then(Value::as_object);
    for name in &auth.security_schemes {
        if !declared.is_some_and(|d| d.contains_key(name)) {
            return Err(format!(
                "configured upstream auth security scheme {name:?} is not declared by the agent card"
            ));
        }
    }
    let mut want = auth.security_schemes.clone();
    want.sort();
    want.dedup();
    if requirements(card.get("securityRequirements")).contains(&want) {
        Ok(())
    } else {
        Err(format!(
            "configured upstream auth security schemes {:?} do not satisfy one complete agent card security requirement",
            auth.security_schemes
        ))
    }
}

fn inspect_scheme(name: &str, scheme: &Value, warnings: &mut Vec<String>) -> Value {
    let mut out = Map::new();
    out.insert("name".into(), json!(name));
    let (kind, inner) = WRAPPERS
        .iter()
        .find_map(|(t, w)| scheme.get(*w).map(|i| (*t, i)))
        .unwrap_or(("unknown", scheme));
    out.insert("type".into(), json!(kind));
    out.insert("definition".into(), scheme.clone());
    let put = |out: &mut Map<String, Value>, k: &str, v: String| {
        if !v.is_empty() {
            out.insert(k.into(), json!(v));
        }
    };
    put(&mut out, "description", s(inner, "description"));
    match kind {
        "apiKey" => {
            let loc = s(inner, "location");
            if loc == "header" {
                put(&mut out, "header", s(inner, "name"));
            }
            put(&mut out, "in", loc);
        }
        "http" => {
            put(&mut out, "scheme", s(inner, "scheme"));
            put(&mut out, "bearer_format", s(inner, "bearerFormat"));
        }
        "oauth2" => {
            if let Some(flows) = inner.get("flows").and_then(Value::as_object) {
                let mut scopes = BTreeSet::new();
                for (_, f) in flows {
                    for k in ["authorizationUrl", "deviceAuthorizationUrl"] {
                        if !out.contains_key("authorization_url") {
                            put(&mut out, "authorization_url", s(f, k));
                        }
                    }
                    if !out.contains_key("token_url") {
                        put(&mut out, "token_url", s(f, "tokenUrl"));
                    }
                    if let Some(sc) = f.get("scopes").and_then(Value::as_object) {
                        scopes.extend(sc.keys().cloned());
                    }
                }
                if !scopes.is_empty() {
                    out.insert("scopes".into(), json!(scopes));
                }
            }
        }
        "openIdConnect" => put(&mut out, "authorization_url", s(inner, "openIdConnectUrl")),
        "mutualTLS" => {}
        _ => warnings.push(format!("security scheme {name:?} has an unsupported type")),
    }
    Value::Object(out)
}

/// `POST /api/agents/inspect` response (Bifrost `InspectResponse`).
pub fn inspect(card: &Value, card_url: &str) -> Value {
    let mut warnings: Vec<String> = Vec::new();
    let capabilities: Map<String, Value> = card
        .get("capabilities")
        .and_then(Value::as_object)
        .map(|c| {
            c.iter()
                .filter(|(_, v)| v.is_boolean())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default();
    let interfaces: Vec<Value> = card
        .get("supportedInterfaces")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|i| {
                    let mut o = json!({
                        "url": s(i, "url"),
                        "protocol_binding": s(i, "protocolBinding"),
                        "protocol_version": s(i, "protocolVersion"),
                    });
                    let t = s(i, "tenant");
                    if !t.is_empty() {
                        o["tenant"] = json!(t);
                    }
                    o
                })
                .collect()
        })
        .unwrap_or_default();
    let skills: Vec<Value> = card
        .get("skills")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|sk| {
                    let mut o = Map::new();
                    o.insert("id".into(), json!(s(sk, "id")));
                    o.insert("name".into(), json!(s(sk, "name")));
                    let d = s(sk, "description");
                    if !d.is_empty() {
                        o.insert("description".into(), json!(d));
                    }
                    for (src, dst) in [
                        ("tags", "tags"),
                        ("examples", "examples"),
                        ("inputModes", "input_modes"),
                        ("outputModes", "output_modes"),
                    ] {
                        let l = str_list(sk.get(src));
                        if !l.is_empty() {
                            o.insert(dst.into(), json!(l));
                        }
                    }
                    let r = requirements(sk.get("securityRequirements"));
                    if !r.is_empty() {
                        o.insert("security_requirements".into(), json!(r));
                    }
                    Value::Object(o)
                })
                .collect()
        })
        .unwrap_or_default();
    let extensions: Vec<Value> = card
        .pointer("/capabilities/extensions")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|e| {
                    let mut o = json!({"uri": s(e, "uri")});
                    let d = s(e, "description");
                    if !d.is_empty() {
                        o["description"] = json!(d);
                    }
                    if e.get("required").and_then(Value::as_bool) == Some(true) {
                        o["required"] = json!(true);
                    }
                    if let Some(p) = e.get("params").filter(|p| p.is_object()) {
                        o["params"] = p.clone();
                    }
                    o
                })
                .collect()
        })
        .unwrap_or_default();
    let mut schemes: Vec<Value> = card
        .get("securitySchemes")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| inspect_scheme(k, v, &mut warnings))
                .collect()
        })
        .unwrap_or_default();
    schemes.sort_by_key(|v| s(v, "name"));
    let signatures = card
        .get("signatures")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if self::interfaces(card, card_url).is_empty() {
        warnings.push(
            "the card advertises no A2A v1 JSON-RPC or HTTP+JSON interface the gateway can proxy"
                .into(),
        );
    }
    let mut out = json!({
        "card": card,
        "capabilities": capabilities,
        "interfaces": interfaces,
        "skills": skills,
        "extensions": extensions,
        "signature_count": signatures.len(),
        "security_schemes": schemes,
        "security_requirements": requirements(card.get("securityRequirements")),
    });
    if !signatures.is_empty() {
        out["signatures"] = json!(signatures);
    }
    for (src, dst) in [
        ("name", "name"),
        ("description", "description"),
        ("version", "version"),
        ("documentationUrl", "documentation_url"),
        ("iconUrl", "icon_url"),
    ] {
        let v = s(card, src);
        if !v.is_empty() {
            out[dst] = json!(v);
        }
    }
    if let Some(p) = card.get("provider") {
        let org = s(p, "organization");
        if !org.is_empty() {
            out["provider"] = json!(org);
        }
        let u = s(p, "url");
        if !u.is_empty() {
            out["provider_url"] = json!(u);
        }
    }
    for (src, dst) in [
        ("defaultInputModes", "default_input_modes"),
        ("defaultOutputModes", "default_output_modes"),
    ] {
        let l = str_list(card.get(src));
        if !l.is_empty() {
            out[dst] = json!(l);
        }
    }
    if !warnings.is_empty() {
        out["warnings"] = json!(warnings);
    }
    out
}

/// Extensions the gateway relays (bounded count, absolute URIs, small params).
fn allowed_extensions(card: &Value) -> Result<Vec<Value>, String> {
    let exts = card
        .pointer("/capabilities/extensions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if exts.len() > MAX_EXTENSIONS {
        return Err("upstream agent declares more than 32 extensions".into());
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for e in exts {
        let uri = s(&e, "uri");
        let required = e.get("required").and_then(Value::as_bool) == Some(true);
        let ok_uri = Url::parse(&uri).is_ok() && uri.len() <= MAX_EXTENSION_URI;
        let ok_params = e
            .get("params")
            .map(|p| p.to_string().len() <= MAX_EXTENSION_PARAMS)
            .unwrap_or(true);
        if !ok_uri || !ok_params {
            if required {
                return Err(format!(
                    "upstream agent requires untranslatable extension {uri:?}"
                ));
            }
            continue;
        }
        if !seen.insert(uri.clone()) {
            return Err(format!(
                "upstream agent declares duplicate extension {uri:?}"
            ));
        }
        out.push(e);
    }
    Ok(out)
}

/// The card served at `/agents/a2a/{name}/.well-known/agent-card.json`:
/// gateway interfaces, relayed capabilities, no upstream signatures, and the
/// gateway's virtual-key scheme (required on every option when inference
/// authentication is enforced).
pub fn gateway_card(
    upstream: &Value,
    external_url: &str,
    name: &str,
    enforce_auth: bool,
    push_supported: bool,
) -> Result<Value, String> {
    let mut card = upstream.as_object().cloned().unwrap_or_default();
    let base = format!("{}/agents/a2a/{name}", external_url.trim_end_matches('/'));
    card.insert(
        "supportedInterfaces".into(),
        json!([
            {"url": format!("{base}/json-rpc"), "protocolBinding": "JSONRPC", "protocolVersion": "1.0"},
            {"url": format!("{base}/rest"), "protocolBinding": "HTTP+JSON", "protocolVersion": "1.0"},
        ]),
    );
    // Pre-v1 single-endpoint fields would point clients at the upstream.
    for k in [
        "url",
        "preferredTransport",
        "additionalInterfaces",
        "signatures",
    ] {
        card.remove(k);
    }
    let caps = upstream.get("capabilities");
    let flag = |k: &str| caps.and_then(|c| c.get(k)).and_then(Value::as_bool) == Some(true);
    let mut capabilities = json!({
        "streaming": flag("streaming"),
        "extendedAgentCard": flag("extendedAgentCard"),
        "pushNotifications": push_supported && flag("pushNotifications"),
    });
    let exts = allowed_extensions(upstream)?;
    if !exts.is_empty() {
        capabilities["extensions"] = json!(exts);
    }
    card.insert("capabilities".into(), capabilities);
    let mut schemes = upstream
        .get("securitySchemes")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    schemes.insert(
        VK_SCHEME.into(),
        json!({"apiKeySecurityScheme": {
            "name": "x-ogr-vk",
            "location": "header",
            "description": "OpenGuardrails virtual key for gateway governance (optional unless the gateway enforces authentication)",
        }}),
    );
    card.insert("securitySchemes".into(), Value::Object(schemes));
    let upstream_reqs = upstream
        .get("securityRequirements")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let reqs = if enforce_auth {
        if upstream_reqs.is_empty() {
            let mut only = Map::new();
            only.insert(VK_SCHEME.into(), json!({"list": []}));
            vec![json!({"schemes": Value::Object(only)})]
        } else {
            upstream_reqs
                .into_iter()
                .map(|mut r| {
                    let target = if r.get("schemes").is_some() {
                        &mut r["schemes"]
                    } else {
                        &mut r
                    };
                    if let Some(o) = target.as_object_mut() {
                        o.insert(VK_SCHEME.into(), json!({"list": []}));
                    }
                    r
                })
                .collect()
        }
    } else {
        upstream_reqs
    };
    if reqs.is_empty() {
        card.remove("securityRequirements");
    } else {
        card.insert("securityRequirements".into(), Value::Array(reqs));
    }
    Ok(Value::Object(card))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card() -> Value {
        normalize(json!({
            "name": "Research",
            "description": "Answers library questions",
            "version": "1.2.0",
            "provider": {"organization": "Acme", "url": "https://acme.example"},
            "supportedInterfaces": [
                {"url": "https://r.example/rpc", "protocolBinding": "JSONRPC", "protocolVersion": "1.0"},
                {"url": "http://r.example/rest", "protocolBinding": "HTTP+JSON", "protocolVersion": "1.0"},
                {"url": "r.example:443", "protocolBinding": "GRPC", "protocolVersion": "1.0"},
                {"url": "https://old.example", "protocolBinding": "JSONRPC", "protocolVersion": "0.3"}
            ],
            "capabilities": {"streaming": true, "pushNotifications": true, "extensions": [{"uri": "https://ext.example/v1", "required": false}]},
            "securitySchemes": {"bearer": {"type": "http", "scheme": "Bearer"}, "key": {"type": "apiKey", "in": "header", "name": "X-Key"}},
            "security": [{"bearer": []}, {"bearer": [], "key": []}],
            "skills": [{"id": "s1", "name": "Search", "tags": ["docs"], "inputModes": ["text/plain"]}],
            "signatures": [{"protected": "x", "signature": "y"}]
        }))
    }

    #[test]
    fn normalize_and_inspect() {
        let c = card();
        assert!(c["securitySchemes"]["bearer"]["httpAuthSecurityScheme"].is_object());
        assert_eq!(
            c["securitySchemes"]["key"]["apiKeySecurityScheme"]["location"],
            "header"
        );
        let ifs = interfaces(&c, "https://r.example/.well-known/agent-card.json");
        assert_eq!(
            ifs.len(),
            1,
            "plaintext downgrade, gRPC and v0.3 are excluded"
        );
        assert_eq!(ifs[0].binding, Binding::JsonRpc);
        let ifs = interfaces(&c, "http://r.example/.well-known/agent-card.json");
        assert_eq!(ifs.len(), 2);

        let i = inspect(&c, "https://r.example/card");
        assert_eq!(i["name"], "Research");
        assert_eq!(i["provider"], "Acme");
        assert_eq!(i["signature_count"], 1);
        assert_eq!(
            i["capabilities"],
            json!({"streaming": true, "pushNotifications": true})
        );
        assert_eq!(
            i["security_requirements"],
            json!([["bearer"], ["bearer", "key"]])
        );
        assert_eq!(i["security_schemes"][0]["name"], "bearer");
        assert_eq!(i["security_schemes"][0]["type"], "http");
        assert_eq!(i["security_schemes"][1]["header"], "X-Key");
        assert_eq!(i["skills"][0]["input_modes"], json!(["text/plain"]));
        assert_eq!(i["interfaces"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn auth_match() {
        let c = card();
        let a: UpstreamAuth = serde_json::from_value(
            json!({"type": "headers", "headers": {"Authorization": "x"}, "security_schemes": ["bearer"]}),
        )
        .unwrap();
        assert!(validate_auth_match(&c, Some(&a)).is_ok());
        let a: UpstreamAuth = serde_json::from_value(
            json!({"type": "headers", "headers": {"X-Key": "x"}, "security_schemes": ["key"]}),
        )
        .unwrap();
        assert!(validate_auth_match(&c, Some(&a)).is_err());
    }

    #[test]
    fn rewrite() {
        let c = card();
        let g = gateway_card(&c, "https://gw.example/", "research", true, false).unwrap();
        assert_eq!(
            g["supportedInterfaces"][0]["url"],
            "https://gw.example/agents/a2a/research/json-rpc"
        );
        assert_eq!(
            g["supportedInterfaces"][1]["url"],
            "https://gw.example/agents/a2a/research/rest"
        );
        assert!(g.get("signatures").is_none());
        assert_eq!(g["capabilities"]["pushNotifications"], false);
        assert_eq!(g["capabilities"]["streaming"], true);
        assert_eq!(
            g["securitySchemes"][VK_SCHEME]["apiKeySecurityScheme"]["name"],
            "x-ogr-vk"
        );
        for r in g["securityRequirements"].as_array().unwrap() {
            assert!(r["schemes"].get(VK_SCHEME).is_some());
        }
        let open = gateway_card(&c, "https://gw.example", "research", false, true).unwrap();
        assert_eq!(open["capabilities"]["pushNotifications"], true);
        assert!(
            open["securityRequirements"][0]["schemes"]
                .get(VK_SCHEME)
                .is_none()
        );
    }
}
