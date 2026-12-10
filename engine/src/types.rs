//! The contract's named values, each serialized as the exact string the Python engine uses.

use std::fmt;

use serde::{Deserialize, Serialize};

macro_rules! str_enum {
    ($(#[$m:meta])* $name:ident { $($(#[$vm:meta])* $var:ident = $s:literal),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        pub enum $name {
            $($(#[$vm])* #[serde(rename = $s)] $var),+
        }

        impl $name {
            /// Every value, in the order the Python tuple lists them.
            pub const ALL: &'static [$name] = &[$($name::$var),+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $($name::$var => $s),+
                }
            }

            /// The value for its contract string.
            pub fn parse(s: &str) -> ::core::option::Option<Self> {
                match s {
                    $($s => ::core::option::Option::Some($name::$var),)+
                    _ => ::core::option::Option::None,
                }
            }

            pub fn names() -> Vec<&'static str> {
                Self::ALL.iter().map(|v| v.as_str()).collect()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

str_enum!(
    /// `threads.STATUSES`.
    #[derive(Default)]
    Status {
        Starting = "starting",
        Running = "running",
        Waiting = "waiting",
        Paused = "paused",
        #[default] Idle = "idle",
        Stopped = "stopped",
        Interrupted = "interrupted",
        Error = "error",
    }
);

impl Status {
    /// `threads.BUSY`: a turn is in flight.
    pub const BUSY: &'static [Status] = &[Status::Starting, Status::Running, Status::Waiting];

    pub fn is_busy(self) -> bool {
        Self::BUSY.contains(&self)
    }

    /// `threads.NEXT`: the statuses this one may become.
    pub fn next(self) -> &'static [Status] {
        use Status::*;
        const FROM_BUSY: &[Status] = &[Running, Waiting, Idle, Stopped, Paused, Interrupted, Error];
        match self {
            Starting | Running | Waiting => FROM_BUSY,
            Paused => &[Running, Paused, Idle, Error],
            // idle to waiting: background work asks after the turn ended (Claude subagents)
            Idle => &[Running, Waiting, Idle, Error],
            Stopped => &[Running, Stopped, Error],
            Interrupted => &[Running, Interrupted, Error],
            Error => &[Running, Error],
        }
    }

    pub fn can_become(self, to: Status) -> bool {
        self.next().contains(&to)
    }
}

str_enum!(
    /// `threads.ORIGINS`.
    #[derive(Default)]
    Origin { #[default] Awaito = "awaito", Outside = "outside" }
);

str_enum!(
    /// `engine.SEND_MODES`: what a message sent mid-turn may do.
    SendMode { Queue = "queue", Steer = "steer", Restart = "restart" }
);

str_enum!(
    /// `engine.INTERRUPT_LEVELS`.
    InterruptLevel { Soft = "soft", Hard = "hard" }
);

str_enum!(
    /// `engine.ACCESS`, narrowest first (the derived order is the ceiling order).
    #[derive(Default)]
    Access {
        ReadOnly = "read-only",
        #[default] Supervised = "supervised",
        AcceptEdits = "accept-edits",
        Auto = "auto",
        Full = "full",
    }
);

str_enum!(
    /// `engine.REQUEST_TYPES`.
    RequestType { Permission = "permission", Question = "question", Auth = "auth" }
);

impl RequestType {
    /// `engine.DECISIONS`: the decisions this type of request takes.
    pub fn decisions(self) -> &'static [Decision] {
        use Decision::*;
        match self {
            RequestType::Permission => &[Accept, AcceptForSession, Decline, Cancel],
            RequestType::Auth => &[Accept, Decline, Cancel],
            RequestType::Question => &[ChooseOption, Answer, Decline, Cancel],
        }
    }

    /// `engine.EXPIRE_DECISION`: never a grant.
    pub fn expire_decision(self) -> Decision {
        match self {
            RequestType::Question => Decision::Cancel,
            _ => Decision::Decline,
        }
    }
}

str_enum!(
    /// `engine.RESPONSE_CAPS`.
    #[derive(Default)]
    ResponseCapability { #[default] Live = "live", Message = "message", NotResumable = "not_resumable" }
);

str_enum!(
    /// A decision on an open request (`engine.DECISIONS` values).
    Decision {
        Accept = "accept",
        AcceptForSession = "accept_for_session",
        Decline = "decline",
        Cancel = "cancel",
        ChooseOption = "option",
        Answer = "answer",
    }
);

str_enum!(
    /// `engine.STOP_REASONS`.
    StopReason {
        EndTurn = "end_turn",
        Stopped = "stopped",
        Interrupted = "interrupted",
        Limit = "limit",
        MaxTurns = "max_turns",
        Error = "error",
        Cancelled = "cancelled",
    }
);

str_enum!(
    /// `EngineError.code`.
    ErrorCode {
        UnknownAgent = "unknown_agent",
        Unavailable = "unavailable",
        NotFound = "not_found",
        ReadOnly = "read_only",
        Busy = "busy",
        BadRequest = "bad_request",
        Adapter = "adapter",
        Stale = "stale",
        Forbidden = "forbidden",
    }
);

str_enum!(
    /// Capability `fork`: `tip` and `checkpoint` branch the agent's own session; `transcript` starts
    /// a fresh session that gets the conversation as text on its first turn.
    ForkMode { None = "none", Tip = "tip", Checkpoint = "checkpoint", Transcript = "transcript" }
);

str_enum!(
    /// Capability `resume`.
    ResumeMode { None = "none", Warm = "warm", Cold = "cold" }
);

str_enum!(
    /// Capabilities `approvals` and `questions`: how prompts reach Awaito.
    Channel { None = "none", Protocol = "protocol", Hook = "hook" }
);

str_enum!(
    /// Capability `usage_events`.
    UsageEvents { None = "none", Text = "text", Structured = "structured" }
);

str_enum!(
    /// Capability `status_authority`.
    StatusAuthority { Protocol = "protocol", Hooks = "hooks", Screen = "screen", Process = "process" }
);

str_enum!(
    /// `limit.state` on a record.
    #[derive(Default)]
    LimitState { #[default] Warning = "warning", Blocked = "blocked", Cleared = "cleared" }
);

str_enum!(
    /// `answerPolicy`: who may answer this thread's questions.
    #[derive(Default)]
    AnswerPolicy { #[default] Human = "human", Parent = "parent" }
);

str_enum!(
    /// Who answers a request (`Engine.respond(source=...)`).
    Source { Human = "human", Parent = "parent" }
);

str_enum!(
    /// `Engine.view()["stalled"]`.
    Stall { Quiet = "quiet", Stalled = "stalled" }
);
