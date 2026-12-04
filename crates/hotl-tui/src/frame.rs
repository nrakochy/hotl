use hotl_wire::ext::{AcpOnlyUpdate, ReplayUpdate};
use hotl_wire::stream::Frame;
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    Stream(Frame),
    Replay(ReplayUpdate),
    Report(AcpOnlyUpdate),
    Workflows(Value),
    ModeChanged {
        mode: String,
    },
    PlanChanged {
        plan: bool,
    },
    EffortChanged {
        effort: Option<String>,
    },
    ContextUsed {
        used: u64,
    },
    ServerNotice {
        text: String,
    },
    ConfigOptions {
        plan: Option<bool>,
        effort: Option<String>,
    },
    ConfigReloaded(ConfigReloaded),
    Unreadable {
        kind: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ConfigReloaded {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub plan: bool,
    #[serde(default, alias = "contextWindow")]
    pub context_window: Option<u64>,
    #[serde(skip)]
    pub skills: Vec<(String, String)>,
    #[serde(skip)]
    pub workflows: Vec<(String, String)>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Local {
    ModeChanged {
        #[serde(default)]
        mode: String,
    },
    PlanChanged {
        #[serde(default)]
        plan: bool,
    },
    EffortChanged {
        #[serde(default)]
        effort: Option<String>,
    },
    ContextUsed {
        #[serde(default)]
        used: u64,
    },
    ServerNotice {
        #[serde(default)]
        text: String,
    },
    ConfigOptions {
        #[serde(default)]
        plan: Option<bool>,
        #[serde(default)]
        effort: Option<String>,
    },
}

impl Update {
    pub fn read(v: Value) -> Update {
        if let Ok(frame) = Frame::deserialize(&v) {
            return Update::Stream(frame);
        }
        if let Ok(replay) = ReplayUpdate::deserialize(&v) {
            return Update::Replay(replay);
        }
        if let Ok(report) = AcpOnlyUpdate::deserialize(&v) {
            return Update::Report(report);
        }
        if let Ok(local) = Local::deserialize(&v) {
            return match local {
                Local::ModeChanged { mode } => Update::ModeChanged { mode },
                Local::PlanChanged { plan } => Update::PlanChanged { plan },
                Local::EffortChanged { effort } => Update::EffortChanged { effort },
                Local::ContextUsed { used } => Update::ContextUsed { used },
                Local::ServerNotice { text } => Update::ServerNotice { text },
                Local::ConfigOptions { plan, effort } => Update::ConfigOptions { plan, effort },
            };
        }
        let kind = match v.get("type") {
            Some(Value::String(kind)) => kind.clone(),
            _ => String::new(),
        };
        match kind.as_str() {
            "workflows_report" if v.get("runs").is_some_and(Value::is_array) => {
                Update::Workflows(v)
            }
            "config_reloaded" => match ConfigReloaded::deserialize(&v) {
                Ok(mut reloaded) => {
                    reloaded.skills = crate::client::parse_skills(&v);
                    reloaded.workflows = crate::client::parse_workflows(&v);
                    Update::ConfigReloaded(reloaded)
                }
                Err(_) => Update::Unreadable { kind },
            },
            _ => Update::Unreadable { kind },
        }
    }

    pub fn kind(&self) -> &str {
        match self {
            Update::Stream(frame) => frame.kind(),
            Update::Replay(replay) => replay.kind(),
            Update::Report(report) => report.kind(),
            Update::Workflows(_) => "workflows_report",
            Update::ModeChanged { .. } => "mode_changed",
            Update::PlanChanged { .. } => "plan_changed",
            Update::EffortChanged { .. } => "effort_changed",
            Update::ContextUsed { .. } => "context_used",
            Update::ServerNotice { .. } => "server_notice",
            Update::ConfigOptions { .. } => "config_options",
            Update::ConfigReloaded(_) => "config_reloaded",
            Update::Unreadable { kind } => kind,
        }
    }
}

impl From<Value> for Update {
    fn from(v: Value) -> Self {
        Update::read(v)
    }
}
