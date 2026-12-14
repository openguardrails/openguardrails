//! Agent Gateway: A2A (Agent2Agent) proxy with registrations, access control,
//! push-notification relay and Agent Logs (mirrors Bifrost `core/agent`).
//!
//! * [`config`]: registration model (`/api/agents` bodies, `config.json` `agents`).
//! * [`card`]: card fetch/normalize/inspect and the rewritten gateway card.
//! * [`protocol`]: A2A v1 JSON-RPC and HTTP+JSON bindings, normalized to one
//!   [`protocol::Operation`] so client- and agent-facing bindings can differ.
//! * [`upstream`]: unary and SSE calls with failover classification.
//! * [`gateway::AgentGateway`]: the runtime: management, dispatch, the
//!   [`ogr_core::A2aPlugin`] hook chain, push relay, logging.
//! * [`store`] (config DB) and [`logs`] (log DB, `agent_logs`).

pub mod card;
pub mod config;
pub mod gateway;
pub mod logs;
pub mod net;
pub mod oplog;
pub mod protocol;
pub mod store;
pub mod upstream;

pub use config::{AgentRegistration, CreateRequest, InspectRequest, UpdateRequest};
pub use gateway::{AgentGateway, ManageError, Outcome, Settings, SettingsProvider};
pub use logs::{AgentLogStore, HistoryFilter, Page};
pub use oplog::Caller;
pub use protocol::{A2aError, Binding, Method, Operation};
