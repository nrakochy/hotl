use hotl_tools::ask::QuestionOption;

use crate::app::DiffLine;

pub const ASK_QUIET_MS: u64 = 500;

pub const CARD_DIFF_LINES: usize = 40;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Modal {
    Ask(AskModal),
    Question(QuestionModal),
    Egress(EgressModal),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskModal {
    pub req_id: u64,
    pub summary: String,
    pub protected_why: Option<String>,
    pub input: String,
    pub denying: bool,
    pub diff: Vec<DiffLine>,
    pub diff_open: bool,
    pub shell: Option<ShellAsk>,
    pub session_grant: Option<String>,
    pub turn_bound: bool,
    pub shown_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShellAsk {
    pub command: Vec<String>,
    pub sandbox_note: Option<String>,
    pub background: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionModal {
    pub req_id: u64,
    pub header: String,
    pub prompt: String,
    pub options: Vec<QuestionOption>,
    pub input: String,
    pub selected: usize,
    pub turn_bound: bool,
    pub shown_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressModal {
    pub req_id: u64,
    pub host: String,
    pub turn_bound: bool,
    pub shown_ms: u64,
}

impl Modal {
    pub fn req_id(&self) -> u64 {
        match self {
            Modal::Ask(m) => m.req_id,
            Modal::Question(m) => m.req_id,
            Modal::Egress(m) => m.req_id,
        }
    }

    pub fn turn_bound(&self) -> bool {
        match self {
            Modal::Ask(m) => m.turn_bound,
            Modal::Question(m) => m.turn_bound,
            Modal::Egress(m) => m.turn_bound,
        }
    }

    pub fn shown_ms(&self) -> u64 {
        match self {
            Modal::Ask(m) => m.shown_ms,
            Modal::Question(m) => m.shown_ms,
            Modal::Egress(m) => m.shown_ms,
        }
    }

    pub fn set_shown_ms(&mut self, at: u64) {
        match self {
            Modal::Ask(m) => m.shown_ms = at,
            Modal::Question(m) => m.shown_ms = at,
            Modal::Egress(m) => m.shown_ms = at,
        }
    }
}
