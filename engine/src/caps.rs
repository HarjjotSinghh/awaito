//! Adapter capabilities (engine/ENGINE.md, "Capabilities"): the versioned declaration an adapter makes at
//! register, checked by `check_caps`, and narrowed per thread by what the running agent reports.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::adapter::Adapter;
use crate::json::{py_list, py_repr, py_tuple};
use crate::types::{
    Access, Channel, ForkMode, InterruptLevel, ResumeMode, SendMode, StatusAuthority, UsageEvents,
};

/// `engine.CAPS_VERSION`.
pub const CAPS_VERSION: u32 = 1;

/// The checked capability set. Field order is `engine.DEFAULT_CAPS` order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capabilities {
    pub version: u32,
    /// What a message sent mid-turn may do; empty means the engine answers busy.
    pub send_modes: Vec<SendMode>,
    pub default_send_mode: Option<SendMode>,
    /// Soft (end the turn, keep the process) and/or hard (end the process).
    pub interrupt: Vec<InterruptLevel>,
    pub fork: ForkMode,
    pub resume: ResumeMode,
    pub approvals: Channel,
    pub questions: Channel,
    pub usage_events: UsageEvents,
    pub status_authority: StatusAuthority,
    /// Every turn ends with one finished or error the agent itself sends.
    pub deterministic_turn_end: bool,
    /// Can list sessions started outside Awaito.
    pub sessions: bool,
    /// Accepts a session id chosen up front (Claude Code `--session-id`).
    pub preset_session: bool,
    /// Reports the agent's thinking as `thinking` events.
    pub thinking: bool,
    /// Streams the block being written as `partial` events (`View.partial`).
    pub partial: bool,
    pub models: Vec<String>,
    pub efforts: Vec<String>,
    /// Adapter option keys allowed in `RunSpec.options`.
    pub options: Vec<String>,
    /// Access ceilings the adapter can enforce.
    pub access: Vec<Access>,
}

impl Default for Capabilities {
    /// `engine.DEFAULT_CAPS`.
    fn default() -> Self {
        Capabilities {
            version: CAPS_VERSION,
            send_modes: vec![],
            default_send_mode: None,
            interrupt: vec![],
            fork: ForkMode::None,
            resume: ResumeMode::None,
            approvals: Channel::None,
            questions: Channel::None,
            usage_events: UsageEvents::None,
            status_authority: StatusAuthority::Process,
            deterministic_turn_end: false,
            sessions: false,
            preset_session: false,
            thinking: false,
            partial: false,
            models: vec![],
            efforts: vec![],
            options: vec![],
            access: vec![Access::Supervised],
        }
    }
}

/// A capability declaration the engine refuses (Python raises ValueError).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapsError(pub String);

impl fmt::Display for CapsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CapsError {}

const BOOLS: [&str; 5] = [
    "deterministic_turn_end",
    "sessions",
    "preset_session",
    "thinking",
    "partial",
];
const LISTS: [&str; 6] = [
    "send_modes",
    "interrupt",
    "models",
    "efforts",
    "options",
    "access",
];

/// `engine.CHOICES`, in Python's order.
fn choices(key: &str) -> Option<Vec<&'static str>> {
    Some(match key {
        "fork" => ForkMode::names(),
        "resume" => ResumeMode::names(),
        "approvals" | "questions" => vec!["none", "protocol", "hook"],
        "usage_events" => UsageEvents::names(),
        "status_authority" => StatusAuthority::names(),
        _ => return None,
    })
}

const CHOICE_KEYS: [&str; 6] = [
    "fork",
    "resume",
    "approvals",
    "questions",
    "usage_events",
    "status_authority",
];

/// `engine.ENGINE_OPTIONS`: option keys the engine itself takes.
pub const ENGINE_OPTIONS: [&str; 5] = [
    "access",
    "parent_thread_id",
    "delegation",
    "worktree",
    "handoff",
];

fn default_map() -> Map<String, Value> {
    match serde_json::to_value(Capabilities::default()) {
        Ok(Value::Object(m)) => m,
        _ => unreachable!("capabilities serialize to an object"),
    }
}

fn bad(msg: impl Into<String>) -> CapsError {
    CapsError(msg.into())
}

fn strs(v: &Value) -> Vec<&str> {
    v.as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// The full, checked capability set. Refuses an unknown key or value, or (with `adapter`) a declared
/// capability whose method the adapter does not have.
pub fn check_caps(caps: &Value, adapter: Option<&dyn Adapter>) -> Result<Capabilities, CapsError> {
    let Some(given) = caps.as_object() else {
        return Err(bad("capabilities must be a dict"));
    };
    if given.contains_key("send_while_running") {
        return Err(bad(
            "send_while_running is gone: declare send_modes ['queue'] instead",
        ));
    }
    let mut out = default_map();
    let mut unknown: Vec<&str> = given
        .keys()
        .map(String::as_str)
        .filter(|k| !out.contains_key(*k))
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        return Err(bad(format!("unknown capabilities: {}", py_list(&unknown))));
    }
    for (k, v) in given {
        out.insert(k.clone(), v.clone());
    }
    let version = &out["version"];
    if version.as_f64() != Some(f64::from(CAPS_VERSION)) {
        return Err(bad(format!(
            "capabilities version {}, engine speaks {CAPS_VERSION}",
            py_repr(version)
        )));
    }
    out.insert("version".into(), json!(CAPS_VERSION));
    for k in LISTS {
        let ok = out[k]
            .as_array()
            .is_some_and(|a| a.iter().all(Value::is_string));
        if !ok {
            return Err(bad(format!("{k} must be a list of strings")));
        }
    }
    for k in BOOLS {
        if !out[k].is_boolean() {
            return Err(bad(format!("{k} must be true or false")));
        }
    }
    for k in CHOICE_KEYS {
        let allowed = choices(k).unwrap_or_default();
        if !out[k].as_str().is_some_and(|s| allowed.contains(&s)) {
            return Err(bad(format!(
                "{k} must be one of {}, not {}",
                py_tuple(&allowed),
                py_repr(&out[k])
            )));
        }
    }
    let subset = |key: &str, names: &[&str]| strs(&out[key]).iter().all(|s| names.contains(s));
    if !subset("send_modes", &SendMode::names()) {
        return Err(bad(format!(
            "send_modes must be a subset of {}",
            py_tuple(&SendMode::names())
        )));
    }
    if !subset("interrupt", &InterruptLevel::names()) {
        return Err(bad(format!(
            "interrupt must be a subset of {}",
            py_tuple(&InterruptLevel::names())
        )));
    }
    if !subset("access", &Access::names()) || strs(&out["access"]).is_empty() {
        return Err(bad(format!(
            "access must be a non-empty subset of {}",
            py_tuple(&Access::names())
        )));
    }
    if strs(&out["options"])
        .iter()
        .any(|o| ENGINE_OPTIONS.contains(o))
    {
        return Err(bad(format!(
            "options may not name engine options {}",
            py_tuple(&ENGINE_OPTIONS)
        )));
    }
    let modes: Vec<String> = strs(&out["send_modes"])
        .into_iter()
        .map(String::from)
        .collect();
    if out["default_send_mode"].is_null()
        && let Some(first) = modes.first()
    {
        out.insert("default_send_mode".into(), json!(first));
    }
    let dsm = &out["default_send_mode"];
    if !dsm.is_null() && !dsm.as_str().is_some_and(|d| modes.iter().any(|m| m == d)) {
        return Err(bad("default_send_mode must be one of send_modes"));
    }
    if let Some(a) = adapter {
        let mut missing = vec![];
        if modes.iter().any(|m| m == "steer") && a.steerer().is_none() {
            missing.push("steer");
        }
        if !strs(&out["interrupt"]).is_empty() && a.interrupter().is_none() {
            missing.push("interrupt");
        }
        if (out["fork"] == "tip" || out["fork"] == "checkpoint") && a.forker().is_none() {
            missing.push("fork");
        }
        if (out["approvals"] != "none" || out["questions"] != "none") && a.responder().is_none() {
            missing.push("respond");
        }
        if out["sessions"] == true && a.lister().is_none() {
            missing.push("sessions");
        }
        if !missing.is_empty() {
            return Err(bad(format!(
                "declared capabilities need methods the adapter lacks: {}",
                py_list(&missing)
            )));
        }
    }
    serde_json::from_value(Value::Object(out)).map_err(|e| bad(e.to_string()))
}

/// What the running agent reports may only narrow what the adapter declared: lists intersect, flags can
/// only turn off, a choice can only drop to "none" (status_authority may name any valid source).
pub fn refine_caps(base: &Capabilities, reported: &Value) -> Capabilities {
    let Some(reported) = reported.as_object() else {
        return base.clone();
    };
    let base_map = match serde_json::to_value(base) {
        Ok(Value::Object(m)) => m,
        _ => return base.clone(),
    };
    let mut out = base_map.clone();
    for (k, v) in reported {
        if !base_map.contains_key(k) || k == "version" {
            continue;
        }
        let key = k.as_str();
        if LISTS.contains(&key) {
            if let Some(list) = v.as_array() {
                let kept: Vec<Value> = base_map[key]
                    .as_array()
                    .map(|b| b.iter().filter(|x| list.contains(x)).cloned().collect())
                    .unwrap_or_default();
                out.insert(k.clone(), Value::Array(kept));
            }
        } else if BOOLS.contains(&key) {
            if let Some(b) = v.as_bool() {
                out.insert(k.clone(), Value::Bool(base_map[key] == true && b));
            }
        } else if let Some(allowed) = choices(key)
            && v.as_str().is_some_and(|s| allowed.contains(&s))
            && (*v == base_map[key] || v == "none" || key == "status_authority")
        {
            out.insert(k.clone(), v.clone());
        }
    }
    let modes = out["send_modes"].as_array().cloned().unwrap_or_default();
    if !modes.contains(&out["default_send_mode"]) {
        out.insert(
            "default_send_mode".into(),
            modes.first().cloned().unwrap_or(Value::Null),
        );
    }
    serde_json::from_value(Value::Object(out)).unwrap_or_else(|_| base.clone())
}
