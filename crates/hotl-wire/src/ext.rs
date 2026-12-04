use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const EXT_PREFIX: &str = "_hotl/";

pub const META_EXT: &str = "hotl.dev/extensions";

pub const META_FRAMES: &str = "hotl.dev/frames";

pub const META_SOCKET_TOKEN: &str = "hotl.dev/socketToken";

pub const META_SIDE: &str = "hotl.dev/side";

pub const SIDE_READY: &str = "_hotl/side/ready";

pub const META_CLOSED: &str = "hotl.dev/closed";

pub fn ext(method: &str) -> String {
    format!("{EXT_PREFIX}{method}")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ModelChange {
    #[serde(default)]
    #[schemars(!default)]
    pub model: String,
    #[serde(default)]
    #[schemars(!default)]
    pub previous: String,
    #[serde(default)]
    #[schemars(!default)]
    pub context_tokens: u64,
    #[serde(default)]
    #[schemars(!default)]
    pub context_window: u64,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Flagged {
    pub why: String,
    pub denied: bool,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Egress {
    pub host: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AskDetail {
    pub summary: String,
    pub protected_why: Option<String>,
    #[schemars(
        description = "write and edit only: the change as rows, up to 2000, then one trailer row counting the rest"
    )]
    pub diff: Vec<DiffRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(
        description = "bash only: the whole command, one entry per line; control characters, escape sequences, zero-width and direction characters are shown as escapes such as \\x1b or \\u{202e}, never removed; lines longer than 2000 characters are cut with …, and a \"[+N more lines]\" entry past 400 lines"
    )]
    pub command: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(description = "bash only: one line saying what the sandbox limits")]
    pub sandbox_note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(
        description = "present when the allow_session option is offered: what that option allows, in words, for example \"this exact command text, whatever it runs, until hotl exits\""
    )]
    pub session_grant: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DiffRow {
    #[schemars(description = "ctx, add, del, or trailer (the \"[+N more lines]\" row)")]
    #[serde(default)]
    #[schemars(!default)]
    pub op: String,
    #[serde(default)]
    #[schemars(!default)]
    pub text: String,
}

// --- Typed payloads (0076 D2) -------------------------------------------------
//
// Every result and notification body this server writes, as types, so the
// published schema (`acp_ext::schema`) is generated from what is actually sent.
// Field order is the wire order (`preserve_order` serializes declaration order).

/// `{name, description}` — a skill or workflow in a roster.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct RosterEntry {
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HotlInit {
    pub skills: Vec<RosterEntry>,
    pub workflows: Vec<RosterEntry>,
    pub default_mode: String,
    pub default_plan: bool,
    pub context_window: u64,
    pub stream_idle_secs: u64,
    pub acp_schema: String,
}

pub const META_INIT: &str = "hotl.dev/init";

/// `{path, branch}` of a session's worktree.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct WorktreeInfo {
    pub path: String,
    pub branch: String,
}

pub const META_OPEN: &str = "hotl.dev/open";
pub const META_SESSION: &str = "hotl.dev/session";
pub const META_MODEL: &str = "hotl.dev/model";

/// Absent keys mean something different from `null` (probe failed / never
/// set / same model).
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SessionOpenExtras {
    pub name: Option<String>,
    pub plan: bool,
    pub default_effort: Option<String>,
    pub goal: Option<String>,
    /// Feature detection: an old server never sends it.
    pub images: bool,
    pub todos: Vec<hotl_types::Todo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    /// Absent = never set; `null` = explicitly cleared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort_schedule: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

pub const META_TURN: &str = "hotl.dev/turn";

pub const META_OUTPUT_SCHEMA: &str = "hotl.dev/outputSchema";

pub const META_OUTPUT: &str = "hotl.dev/output";

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TurnMeta {
    pub outcome: crate::stream::OutcomeFrame,
    pub usage: crate::stream::UsageFrame,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mispredictions: Option<u32>,
}

/// `{"ok": true}`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Ack {
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ModelAck {
    pub ok: bool,
    pub model: String,
    /// `false` = parked until the running turn ends.
    pub applied: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct GoalAck {
    pub ok: bool,
    pub goal: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct StoppedAck {
    pub ok: bool,
    pub stopped: bool,
}

/// `_hotl/session/reload_config` with no open session.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ReloadAck {
    pub ok: bool,
    pub model: String,
    pub warnings: Vec<String>,
}

/// `_hotl/session/reload_config` with an open session (it is re-opened).
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ReloadSessionAck {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub ok: bool,
    pub session_id: String,
    pub model: String,
    pub mode: String,
    pub plan: bool,
    pub context_window: u64,
    pub skills: Vec<RosterEntry>,
    pub workflows: Vec<RosterEntry>,
    pub warnings: Vec<String>,
}

/// `_hotl/session/steer` and `_hotl/session/aside`: `false` = there was no turn to queue on.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Queued {
    pub queued: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MemoryEntryRow {
    #[serde(default)]
    #[schemars(!default)]
    pub date: String,
    #[serde(default)]
    #[schemars(!default)]
    pub note: String,
}

/// One background job in a `jobs_report`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct JobRow {
    #[serde(default)]
    #[schemars(!default)]
    pub id: String,
    #[serde(default)]
    #[schemars(!default)]
    pub pid: u32,
    #[serde(default)]
    #[schemars(!default)]
    pub command: String,
    #[serde(default)]
    #[schemars(!default)]
    pub started_ms: u64,
    #[serde(default)]
    #[schemars(!default)]
    pub detached: bool,
    /// `running` | `done`.
    #[serde(default)]
    #[schemars(!default)]
    pub state: String,
    /// The exit status once `done`; `null` while running.
    pub rc: Option<String>,
    #[serde(default)]
    #[schemars(!default)]
    pub secs: u64,
}

/// One sub-agent in a `children_report`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct ChildRow {
    #[serde(default)]
    #[schemars(!default)]
    pub id: String,
    pub call_id: Option<String>,
    #[serde(default)]
    #[schemars(!default)]
    pub agent_type: String,
    #[serde(default)]
    #[schemars(!default)]
    pub summary: String,
    #[serde(default)]
    #[schemars(!default)]
    pub started_ms: u64,
    #[serde(default)]
    #[schemars(!default)]
    pub background: bool,
    #[serde(default)]
    #[schemars(!default)]
    pub isolated: bool,
    /// `running` | `done` | `closed`.
    #[serde(default)]
    #[schemars(!default)]
    pub state: String,
    /// Set once `done`.
    pub ok: Option<bool>,
    #[serde(default)]
    #[schemars(!default)]
    pub secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Running,
    Done,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Running => "running",
            JobState::Done => "done",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        [JobState::Running, JobState::Done]
            .into_iter()
            .find(|s| s.as_str() == word)
    }
}

impl JobRow {
    pub fn state(&self) -> Option<JobState> {
        JobState::parse(&self.state)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildState {
    Running,
    Done,
    Closed,
}

impl ChildState {
    pub fn as_str(self) -> &'static str {
        match self {
            ChildState::Running => "running",
            ChildState::Done => "done",
            ChildState::Closed => "closed",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        [ChildState::Running, ChildState::Done, ChildState::Closed]
            .into_iter()
            .find(|s| s.as_str() == word)
    }
}

impl ChildRow {
    pub fn state(&self) -> Option<ChildState> {
        ChildState::parse(&self.state)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(
    description = "One allow or deny rule from config.toml or the admin file, in a permissions_report"
)]
pub struct RuleRow {
    #[schemars(description = "allow or deny")]
    #[serde(default)]
    #[schemars(!default)]
    pub kind: String,
    #[schemars(description = "admin (the admin file) or user (config.toml)")]
    #[serde(default)]
    #[schemars(!default)]
    pub source: String,
    #[serde(default)]
    #[schemars(!default)]
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(
    description = "One allow-for-this-session pass; id is the number /permissions forget takes"
)]
pub struct GrantRow {
    #[serde(default)]
    #[schemars(!default)]
    pub id: u32,
    #[serde(default)]
    #[schemars(!default)]
    pub tool: String,
    #[serde(default)]
    #[schemars(!default)]
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(description = "One host a person allowed or denied at a network ask in this session")]
pub struct HostRow {
    #[serde(default)]
    #[schemars(!default)]
    pub host: String,
    #[serde(default)]
    #[schemars(!default)]
    pub allowed: bool,
}

/// `session/update` bodies only the ACP surface sends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AcpOnlyUpdate {
    MemoryReport {
        #[serde(default)]
        #[schemars(!default)]
        mode: String,
        #[serde(default)]
        #[schemars(!default)]
        path: String,
        #[serde(default)]
        #[schemars(!default)]
        bytes: usize,
        #[serde(default)]
        #[schemars(!default)]
        cap: usize,
        #[serde(default)]
        #[schemars(!default)]
        entries: Vec<MemoryEntryRow>,
    },
    ConfigReloadFailed {
        #[serde(default)]
        #[schemars(!default)]
        reason: String,
    },
    ContextReport {
        #[serde(default)]
        #[schemars(!default, with = "u64")]
        window: Option<u64>,
        rows: Vec<hotl_types::ContextRow>,
    },
    JobsReport {
        jobs: Vec<JobRow>,
    },
    ChildrenReport {
        children: Vec<ChildRow>,
    },
    #[schemars(
        description = "The reply to _hotl/session/permissions: the mode, the rules, the session passes and the hosts answered at a network ask"
    )]
    PermissionsReport {
        #[serde(default)]
        #[schemars(!default, with = "String")]
        mode: Option<String>,
        #[serde(default)]
        #[schemars(!default, with = "bool")]
        plan: Option<bool>,
        rules: Vec<RuleRow>,
        grants: Vec<GrantRow>,
        hosts: Vec<HostRow>,
    },
    #[schemars(
        description = "The reply to _hotl/session/permissions/forget: what was removed; both lists are empty when nothing matched the target"
    )]
    PermissionsForgot {
        #[serde(default)]
        #[schemars(!default)]
        target: String,
        #[serde(default)]
        #[schemars(!default)]
        grants: Vec<GrantRow>,
        #[serde(default)]
        #[schemars(!default)]
        hosts: Vec<HostRow>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReplayUpdate {
    #[schemars(
        description = "A stored ! command note, replayed as a finished shell card by session/load and by a session/resume that asked for replayTurns"
    )]
    ShellReplay {
        #[serde(default)]
        #[schemars(!default)]
        command: String,
        #[serde(default)]
        #[schemars(!default)]
        output: String,
        exit_code: Option<i32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[schemars(description = "One of exited, signaled, failed, timed_out, cancelled")]
        end: Option<String>,
    },
    #[schemars(
        description = "Sent first by a session/resume that asked for replayTurns when earlier turns were left out"
    )]
    ReplayGap {
        #[serde(default)]
        #[schemars(!default)]
        turns: usize,
    },
    #[schemars(
        description = "A stored prompt, replayed by a session/resume that asked for replayTurns"
    )]
    UserReplay {
        #[serde(default)]
        #[schemars(!default)]
        text: String,
        #[serde(default)]
        #[schemars(!default)]
        steer: bool,
    },
    #[schemars(
        description = "A stored answer, replayed by a session/resume that asked for replayTurns"
    )]
    AssistantReplay {
        #[serde(default)]
        #[schemars(!default)]
        text: String,
    },
    #[schemars(
        description = "A stored tool call, replayed by a session/resume that asked for replayTurns; it carries the counts of the result, never the result"
    )]
    ToolReplay {
        #[serde(default)]
        #[schemars(!default)]
        id: String,
        #[serde(default)]
        #[schemars(!default)]
        name: String,
        #[serde(default)]
        #[schemars(!default)]
        summary: String,
        #[serde(default)]
        #[schemars(!default)]
        ok: bool,
        #[serde(default)]
        #[schemars(!default, with = "u64")]
        lines: Option<u64>,
        #[serde(default)]
        #[schemars(!default, with = "u64")]
        bytes: Option<u64>,
    },
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum ExtUpdate {
    Stream(crate::stream::Frame),
    Replay(ReplayUpdate),
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ExtSessionUpdateParams {
    pub session_id: String,
    pub update: ExtUpdate,
}

/// Server → client `_hotl/session/request_question` params.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RequestQuestionParams {
    pub session_id: String,
    pub header: String,
    pub prompt: String,
    pub options: Vec<hotl_types::QuestionOption>,
    pub multi: bool,
}

/// What a client answers `_hotl/session/request_question` with. Schema only.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum QuestionReply {
    /// Option labels, as shown.
    Selected { selected: Vec<String> },
    FreeText {
        #[serde(rename = "freeText")]
        free_text: String,
    },
}

impl AcpOnlyUpdate {
    pub fn kind(&self) -> &'static str {
        match self {
            AcpOnlyUpdate::MemoryReport { .. } => "memory_report",
            AcpOnlyUpdate::ConfigReloadFailed { .. } => "config_reload_failed",
            AcpOnlyUpdate::ContextReport { .. } => "context_report",
            AcpOnlyUpdate::JobsReport { .. } => "jobs_report",
            AcpOnlyUpdate::ChildrenReport { .. } => "children_report",
            AcpOnlyUpdate::PermissionsReport { .. } => "permissions_report",
            AcpOnlyUpdate::PermissionsForgot { .. } => "permissions_forgot",
        }
    }
}

impl ReplayUpdate {
    pub fn kind(&self) -> &'static str {
        match self {
            ReplayUpdate::ShellReplay { .. } => "shell_replay",
            ReplayUpdate::ReplayGap { .. } => "replay_gap",
            ReplayUpdate::UserReplay { .. } => "user_replay",
            ReplayUpdate::AssistantReplay { .. } => "assistant_replay",
            ReplayUpdate::ToolReplay { .. } => "tool_replay",
        }
    }
}
