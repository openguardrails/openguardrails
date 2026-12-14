//! Membership, failure detection and leader election (pure state; the
//! runtime in `mod.rs` drives it).
//!
//! Every node heartbeats every known peer each interval and piggybacks its
//! member list, so a node that knows one seed learns the whole cluster. A
//! peer is:
//!
//! * `joining` until `success_threshold` consecutive heartbeats succeed;
//! * `alive` afterwards;
//! * `suspect` after `failure_threshold` consecutive failures (it keeps any
//!   leadership it holds, so a blip does not move it);
//! * `dead` when nothing succeeded for `dead_after`;
//! * `left` after a graceful shutdown notice.
//!
//! The leader is the lexicographically smallest node id among this node and
//! its alive or suspect peers; the regional leader is the same within a region.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// What a node says about itself.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NodeInfo {
    pub node_id: String,
    #[serde(default)]
    pub region: String,
    /// Gateway version.
    #[serde(default)]
    pub version: String,
    /// Cluster protocol features (`ack:v1`, `replicate:v1`, …).
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Cluster address; a leading `:` means "the address you see me at".
    #[serde(default)]
    pub addr: String,
    /// Process instance (changes on restart; tells duplicates apart).
    #[serde(default)]
    pub instance: String,
    #[serde(default)]
    pub started_at: String,
}

impl NodeInfo {
    pub fn can(&self, cap: &str) -> bool {
        self.capabilities.iter().any(|c| c == cap)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Joining,
    Alive,
    Suspect,
    Dead,
    Left,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Joining => "joining",
            Self::Alive => "alive",
            Self::Suspect => "suspect",
            Self::Dead => "dead",
            Self::Left => "left",
        }
    }

    /// Counts for leader election and data exchange.
    pub fn live(self) -> bool {
        matches!(self, Self::Alive | Self::Suspect)
    }
}

#[derive(Debug, Clone)]
pub struct Member {
    pub info: NodeInfo,
    pub state: State,
    pub ok_streak: u32,
    pub fail_streak: u32,
    pub last_ok: Option<Instant>,
    pub last_ok_at: Option<chrono::DateTime<chrono::Utc>>,
    pub since: chrono::DateTime<chrono::Utc>,
    pub rtt_ms: Option<u64>,
    pub last_error: Option<String>,
}

/// A membership change worth reporting.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    State {
        node: String,
        from: Option<State>,
        to: State,
    },
    Duplicate {
        node: String,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct Thresholds {
    pub success: u32,
    pub failure: u32,
    pub dead_after: Duration,
}

/// Gossiped summary of one member.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Peer {
    pub node_id: String,
    pub addr: String,
    pub state: State,
}

pub struct Membership {
    pub me: NodeInfo,
    pub members: BTreeMap<String, Member>,
    /// Addresses to probe that are not (yet) tied to a member.
    pub seeds: BTreeSet<String>,
    /// Addresses that turned out to be this node.
    pub own_addrs: BTreeSet<String>,
    th: Thresholds,
}

impl Membership {
    pub fn new(me: NodeInfo, th: Thresholds) -> Self {
        Self {
            me,
            members: BTreeMap::new(),
            seeds: BTreeSet::new(),
            own_addrs: BTreeSet::new(),
            th,
        }
    }

    pub fn add_seeds(&mut self, addrs: impl IntoIterator<Item = String>) {
        for a in addrs {
            let known =
                self.own_addrs.contains(&a) || self.members.values().any(|m| m.info.addr == a);
            if !known {
                self.seeds.insert(a);
            }
        }
    }

    /// Where to send heartbeats: members not gone, plus unknown seeds.
    pub fn targets(&self) -> Vec<(Option<String>, String)> {
        let mut out: Vec<(Option<String>, String)> = self
            .members
            .values()
            .filter(|m| m.state != State::Left && !m.info.addr.is_empty())
            .map(|m| (Some(m.info.node_id.clone()), m.info.addr.clone()))
            .collect();
        out.extend(self.seeds.iter().map(|a| (None, a.clone())));
        out
    }

    /// A heartbeat round trip (or an incoming heartbeat) with `info`.
    pub fn contact(
        &mut self,
        info: NodeInfo,
        via: Option<&str>,
        rtt_ms: Option<u64>,
    ) -> Vec<Change> {
        let mut changes = Vec::new();
        if info.node_id == self.me.node_id {
            if info.instance != self.me.instance {
                changes.push(Change::Duplicate { node: info.node_id });
            } else if let Some(a) = via {
                self.seeds.remove(a);
                self.own_addrs.insert(a.to_string());
            }
            return changes;
        }
        if let Some(a) = via {
            self.seeds.remove(a);
        }
        self.seeds.remove(&info.addr);
        let now = chrono::Utc::now();
        let th = self.th;
        let is_new = !self.members.contains_key(&info.node_id);
        let m = self
            .members
            .entry(info.node_id.clone())
            .or_insert_with(|| Member {
                info: info.clone(),
                state: State::Joining,
                ok_streak: 0,
                fail_streak: 0,
                last_ok: None,
                last_ok_at: None,
                since: now,
                rtt_ms: None,
                last_error: None,
            });
        if is_new {
            changes.push(Change::State {
                node: info.node_id.clone(),
                from: None,
                to: State::Joining,
            });
        }
        if m.state == State::Left && m.info.instance != info.instance {
            // Restarted after leaving: a new join.
            m.state = State::Joining;
            m.ok_streak = 0;
        }
        m.info = info;
        m.ok_streak += 1;
        m.fail_streak = 0;
        m.last_ok = Some(Instant::now());
        m.last_ok_at = Some(now);
        m.last_error = None;
        if rtt_ms.is_some() {
            m.rtt_ms = rtt_ms;
        }
        let to = match m.state {
            State::Suspect => State::Alive,
            State::Joining | State::Dead | State::Left if m.ok_streak >= th.success => State::Alive,
            s => s,
        };
        if to != m.state {
            changes.push(Change::State {
                node: m.info.node_id.clone(),
                from: Some(m.state),
                to,
            });
            m.state = to;
            m.since = now;
        }
        changes
    }

    /// A heartbeat to a member failed.
    pub fn failed(&mut self, node: &str, error: String) -> Vec<Change> {
        let Some(m) = self.members.get_mut(node) else {
            return Vec::new();
        };
        m.fail_streak += 1;
        m.ok_streak = 0;
        m.last_error = Some(error);
        if m.state == State::Alive && m.fail_streak >= self.th.failure {
            m.state = State::Suspect;
            m.since = chrono::Utc::now();
            return vec![Change::State {
                node: node.into(),
                from: Some(State::Alive),
                to: State::Suspect,
            }];
        }
        Vec::new()
    }

    /// The peer said it is leaving.
    pub fn left(&mut self, node: &str) -> Vec<Change> {
        let Some(m) = self.members.get_mut(node) else {
            return Vec::new();
        };
        if m.state == State::Left {
            return Vec::new();
        }
        let from = m.state;
        m.state = State::Left;
        m.since = chrono::Utc::now();
        vec![Change::State {
            node: node.into(),
            from: Some(from),
            to: State::Left,
        }]
    }

    /// Time-based transitions: members silent for `dead_after` die.
    pub fn tick(&mut self, now: Instant) -> Vec<Change> {
        let mut out = Vec::new();
        for m in self.members.values_mut() {
            let silent = m
                .last_ok
                .is_none_or(|t| now.duration_since(t) >= self.th.dead_after);
            if matches!(m.state, State::Alive | State::Suspect | State::Joining)
                && silent
                && m.fail_streak > 0
            {
                let from = m.state;
                m.state = State::Dead;
                m.since = chrono::Utc::now();
                out.push(Change::State {
                    node: m.info.node_id.clone(),
                    from: Some(from),
                    to: State::Dead,
                });
            }
        }
        out
    }

    /// Members to exchange data with (alive or suspect).
    pub fn live(&self) -> impl Iterator<Item = &Member> {
        self.members.values().filter(|m| m.state.live())
    }

    pub fn leader(&self) -> String {
        self.live()
            .map(|m| m.info.node_id.as_str())
            .chain([self.me.node_id.as_str()])
            .min()
            .unwrap_or_default()
            .to_string()
    }

    pub fn regional_leader(&self, region: &str) -> Option<String> {
        let mine = (self.me.region == region).then_some(self.me.node_id.as_str());
        self.live()
            .filter(|m| m.info.region == region)
            .map(|m| m.info.node_id.as_str())
            .chain(mine)
            .min()
            .map(String::from)
    }

    /// What this node gossips about its members.
    pub fn summary(&self) -> Vec<Peer> {
        self.members
            .values()
            .filter(|m| m.state != State::Dead)
            .map(|m| Peer {
                node_id: m.info.node_id.clone(),
                addr: m.info.addr.clone(),
                state: m.state,
            })
            .collect()
    }

    /// Learn addresses from a peer's member list.
    pub fn learn(&mut self, peers: &[Peer]) {
        let addrs: Vec<String> = peers
            .iter()
            .filter(|p| {
                p.node_id != self.me.node_id && p.state != State::Left && !p.addr.starts_with(':')
            })
            .filter(|p| !self.members.contains_key(&p.node_id))
            .map(|p| p.addr.clone())
            .collect();
        self.add_seeds(addrs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(id: &str, region: &str) -> NodeInfo {
        NodeInfo {
            node_id: id.into(),
            region: region.into(),
            version: "v1".into(),
            capabilities: vec!["ack:v1".into()],
            addr: format!("{id}:10101"),
            instance: format!("{id}-1"),
            started_at: String::new(),
        }
    }

    fn th() -> Thresholds {
        Thresholds {
            success: 2,
            failure: 2,
            dead_after: Duration::from_millis(50),
        }
    }

    fn state(m: &Membership, id: &str) -> State {
        m.members[id].state
    }

    #[test]
    fn join_suspect_dead_and_back() {
        let mut m = Membership::new(info("b", "eu"), th());
        m.add_seeds(["a:10101".to_string()]);
        assert_eq!(m.targets(), vec![(None, "a:10101".to_string())]);
        m.contact(info("a", "eu"), Some("a:10101"), Some(3));
        assert_eq!(state(&m, "a"), State::Joining);
        assert!(m.seeds.is_empty());
        let ch = m.contact(info("a", "eu"), None, None);
        assert_eq!(state(&m, "a"), State::Alive);
        assert_eq!(ch.len(), 1);
        assert_eq!(m.leader(), "a");

        assert!(m.failed("a", "timeout".into()).is_empty());
        let ch = m.failed("a", "timeout".into());
        assert_eq!(
            ch[0],
            Change::State {
                node: "a".into(),
                from: Some(State::Alive),
                to: State::Suspect
            }
        );
        assert_eq!(m.leader(), "a", "suspects keep leadership");
        m.contact(info("a", "eu"), None, None);
        assert_eq!(state(&m, "a"), State::Alive, "one success clears suspicion");

        m.failed("a", "x".into());
        m.failed("a", "x".into());
        std::thread::sleep(Duration::from_millis(60));
        let ch = m.tick(Instant::now());
        assert_eq!(ch.len(), 1);
        assert_eq!(state(&m, "a"), State::Dead);
        assert_eq!(m.leader(), "b", "leadership fails over");
        m.contact(info("a", "eu"), None, None);
        assert_eq!(state(&m, "a"), State::Dead, "needs success_threshold");
        m.contact(info("a", "eu"), None, None);
        assert_eq!(state(&m, "a"), State::Alive);
    }

    #[test]
    fn leaders_and_regions() {
        let mut m = Membership::new(info("c", "us"), th());
        for (id, r) in [("a", "eu"), ("b", "us"), ("d", "eu")] {
            m.contact(info(id, r), None, None);
            m.contact(info(id, r), None, None);
        }
        assert_eq!(m.leader(), "a");
        assert_eq!(m.regional_leader("us").as_deref(), Some("b"));
        assert_eq!(m.regional_leader("eu").as_deref(), Some("a"));
        m.left("a");
        assert_eq!(m.leader(), "b");
        assert_eq!(m.regional_leader("eu").as_deref(), Some("d"));
        assert_eq!(m.regional_leader("ap"), None);
        assert!(m.left("a").is_empty());
    }

    #[test]
    fn self_and_duplicates() {
        let mut m = Membership::new(info("a", "eu"), th());
        m.add_seeds(["me:1".to_string()]);
        assert!(m.contact(info("a", "eu"), Some("me:1"), None).is_empty());
        assert!(m.seeds.is_empty() && m.members.is_empty());
        m.add_seeds(["me:1".to_string()]);
        assert!(m.seeds.is_empty(), "own address is not probed again");
        let mut other = info("a", "eu");
        other.instance = "someone-else".into();
        assert_eq!(
            m.contact(other, None, None),
            vec![Change::Duplicate { node: "a".into() }]
        );
    }

    #[test]
    fn gossip_spreads_addresses() {
        let mut m = Membership::new(info("a", "eu"), th());
        m.learn(&[
            Peer {
                node_id: "a".into(),
                addr: "a:1".into(),
                state: State::Alive,
            },
            Peer {
                node_id: "b".into(),
                addr: "b:1".into(),
                state: State::Alive,
            },
            Peer {
                node_id: "c".into(),
                addr: "c:1".into(),
                state: State::Left,
            },
            Peer {
                node_id: "d".into(),
                addr: ":1".into(),
                state: State::Alive,
            },
        ]);
        assert_eq!(m.seeds.iter().cloned().collect::<Vec<_>>(), vec!["b:1"]);
    }
}
