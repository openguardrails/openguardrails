//! Adaptive routing settings (Bifrost `load_balancer_config`).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const RETENTION_DAYS: std::ops::RangeInclusive<u64> = 1..=30;
pub const SNAPSHOT_SECS: std::ops::RangeInclusive<u64> = 5..=86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RerouteTarget {
    /// The best healthy provider for the model.
    Pool,
    /// The first of the request's own fallbacks that is not failing.
    Fallbacks,
}

impl RerouteTarget {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pool => "pool",
            Self::Fallbacks => "fallbacks",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    pub direction_selection_enabled: bool,
    pub route_selection_enabled: bool,
    pub append_fallbacks_to_pinned: bool,
    pub reroute_failed_directions: bool,
    pub reroute_target: RerouteTarget,
    pub prune_failed_fallbacks: bool,
    pub history_enabled: bool,
    pub history_retention_days: u64,
    pub snapshot_persist_interval_seconds: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            direction_selection_enabled: true,
            route_selection_enabled: true,
            append_fallbacks_to_pinned: false,
            reroute_failed_directions: false,
            reroute_target: RerouteTarget::Pool,
            prune_failed_fallbacks: false,
            history_enabled: true,
            history_retention_days: 7,
            snapshot_persist_interval_seconds: 300,
        }
    }
}

const SWITCHES: [&str; 6] = [
    "direction_selection_enabled",
    "route_selection_enabled",
    "append_fallbacks_to_pinned",
    "reroute_failed_directions",
    "prune_failed_fallbacks",
    "history_enabled",
];

impl Settings {
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    fn set_switch(&mut self, name: &str, on: bool) {
        match name {
            "direction_selection_enabled" => self.direction_selection_enabled = on,
            "route_selection_enabled" => self.route_selection_enabled = on,
            "append_fallbacks_to_pinned" => self.append_fallbacks_to_pinned = on,
            "reroute_failed_directions" => self.reroute_failed_directions = on,
            "prune_failed_fallbacks" => self.prune_failed_fallbacks = on,
            "history_enabled" => self.history_enabled = on,
            _ => {}
        }
    }

    /// `PUT` body: every setting. A switch left out is off; a missing or
    /// out-of-range number is an error.
    pub fn from_put(body: &Map<String, Value>) -> Result<Self, String> {
        let mut s = Settings::default();
        for name in SWITCHES {
            let on = match body.get(name) {
                None | Some(Value::Null) => false,
                Some(Value::Bool(b)) => *b,
                Some(_) => return Err(format!("{name} must be a boolean")),
            };
            s.set_switch(name, on);
        }
        s.reroute_target = match body.get("reroute_target") {
            None | Some(Value::Null) => RerouteTarget::Pool,
            Some(Value::String(t)) if t == "pool" => RerouteTarget::Pool,
            Some(Value::String(t)) if t == "fallbacks" => RerouteTarget::Fallbacks,
            Some(_) => return Err("reroute_target must be \"pool\" or \"fallbacks\"".into()),
        };
        let num = |name: &str, range: &std::ops::RangeInclusive<u64>| -> Result<u64, String> {
            let v = body
                .get(name)
                .and_then(Value::as_u64)
                .ok_or_else(|| format!("{name} is required (a whole number)"))?;
            if !range.contains(&v) {
                return Err(format!(
                    "{name} must be between {} and {}",
                    range.start(),
                    range.end()
                ));
            }
            Ok(v)
        };
        s.history_retention_days = num("history_retention_days", &RETENTION_DAYS)?;
        s.snapshot_persist_interval_seconds =
            num("snapshot_persist_interval_seconds", &SNAPSHOT_SECS)?;
        Ok(s)
    }

    /// `config.json` `load_balancer_config`: only the keys listed apply;
    /// numbers are brought into range, a non-positive one is ignored.
    pub fn from_config_file(block: &Map<String, Value>) -> Self {
        let mut s = Settings::default();
        for name in SWITCHES {
            if let Some(b) = block.get(name).and_then(Value::as_bool) {
                s.set_switch(name, b);
            }
        }
        match block.get("reroute_target").and_then(Value::as_str) {
            Some("fallbacks") => s.reroute_target = RerouteTarget::Fallbacks,
            Some("pool") => s.reroute_target = RerouteTarget::Pool,
            _ => {}
        }
        let clamp = |v: Option<&Value>, range: &std::ops::RangeInclusive<u64>| {
            let n = v?.as_f64()?;
            (n > 0.0).then(|| (n as u64).clamp(*range.start(), *range.end()))
        };
        if let Some(d) = clamp(block.get("history_retention_days"), &RETENTION_DAYS) {
            s.history_retention_days = d;
        }
        if let Some(d) = clamp(
            block.get("snapshot_persist_interval_seconds"),
            &SNAPSHOT_SECS,
        ) {
            s.snapshot_persist_interval_seconds = d;
        }
        s
    }

    /// Stored settings (lenient: missing fields keep their defaults).
    pub fn from_stored(v: &Value) -> Option<Self> {
        let mut base = Settings::default().to_json();
        if let (Value::Object(b), Value::Object(o)) = (&mut base, v) {
            for (k, val) in o {
                b.insert(k.clone(), val.clone());
            }
        }
        serde_json::from_value(base).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn put_replaces_every_setting() {
        let o = |v: Value| v.as_object().unwrap().clone();
        let s = Settings::from_put(&o(json!({
            "reroute_failed_directions": true,
            "reroute_target": "fallbacks",
            "history_retention_days": 14,
            "snapshot_persist_interval_seconds": 60
        })))
        .unwrap();
        // Switches left out are off.
        assert!(!s.direction_selection_enabled && !s.history_enabled);
        assert!(s.reroute_failed_directions);
        assert_eq!(s.reroute_target, RerouteTarget::Fallbacks);
        assert_eq!(s.history_retention_days, 14);
        for bad in [
            json!({"snapshot_persist_interval_seconds": 60}),
            json!({"history_retention_days": 0, "snapshot_persist_interval_seconds": 60}),
            json!({"history_retention_days": 7, "snapshot_persist_interval_seconds": 1}),
            json!({"history_retention_days": 7, "snapshot_persist_interval_seconds": 60, "reroute_target": "x"}),
            json!({"history_retention_days": 7, "snapshot_persist_interval_seconds": 60, "history_enabled": "yes"}),
        ] {
            assert!(Settings::from_put(&o(bad.clone())).is_err(), "{bad}");
        }
    }

    #[test]
    fn config_file_applies_listed_keys_and_clamps() {
        let s = Settings::from_config_file(
            json!({"reroute_failed_directions": true, "history_retention_days": 90,
                   "snapshot_persist_interval_seconds": -3})
            .as_object()
            .unwrap(),
        );
        assert!(s.reroute_failed_directions && s.direction_selection_enabled);
        assert_eq!(s.history_retention_days, 30);
        assert_eq!(s.snapshot_persist_interval_seconds, 300);
        assert_eq!(
            Settings::from_stored(&json!({"history_enabled": false})).unwrap(),
            Settings {
                history_enabled: false,
                ..Settings::default()
            }
        );
    }
}
