use hotl_tools::ask::QuestionOption;

use crate::app::DiffLine;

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
    pub turn_bound: bool,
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressModal {
    pub req_id: u64,
    pub host: String,
    pub turn_bound: bool,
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
}
