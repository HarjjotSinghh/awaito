//! Awaito engine (contract v1), ported from `core/engine.py` and `core/threads.py`.
//!
//! The engine owns the thread records in a [`ThreadStore`]; adapters run agents and report what
//! happens as JSON events. The on-disk format matches the Python store byte for byte where key order
//! allows (see `tests/PARITY.md`).

mod json;
mod sync;

pub mod adapter;
pub mod adapter_agy;
pub mod adapter_claude;
pub mod adapter_codex;
pub mod adapter_t3;
pub mod caps;
pub mod daemon;
pub mod engine;
pub mod fake;
pub mod health;
pub mod items;
pub mod store;
pub mod time;
pub mod types;
mod task_plan;
mod viewed_media;

pub use adapter::{
    Adapter, AdapterError, Answer, Availability, Branch, Emit, Fork, ForkPoint, Interrupt, Rehome,
    Respond, RunSpec, SessionInfo, Sessions, Steer, Waiting, fork_cut,
};
pub use adapter_agy::{AcpAdapter, AcpConfig, AgyAdapter, AgyConfig};
pub use adapter_claude::{
    ASK_PROMPT, AskTool, ClaudeAdapter, ClaudeConfig, REPORT_PROMPT, appended_prompt,
};
pub use adapter_codex::{CodexAdapter, CodexConfig};
pub use adapter_t3::{T3Adapter, T3Config};
pub use caps::{CAPS_VERSION, Capabilities, CapsError, check_caps, refine_caps};
pub use engine::{
    AgentInfo, Clock, Engine, EngineConfig, EngineError, SendArgs, StartArgs, SyncCount,
    TickResult, View,
};
pub use json::{pystr, truthy};
pub use store::{
    Filter, Limit, NewThread, Patch, Receipts, Record, Request, StoreError, ThreadStore,
};
pub use sync::Flag;
pub use types::*;
