#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Ctx,
    Add,
    Del,
    /// The `[+N more lines]` trailer; never part of the file's content.
    Trailer,
}

impl Op {
    pub fn as_str(self) -> &'static str {
        match self {
            Op::Ctx => "ctx",
            Op::Add => "add",
            Op::Del => "del",
            Op::Trailer => "trailer",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        [Op::Ctx, Op::Add, Op::Del, Op::Trailer]
            .into_iter()
            .find(|op| op.as_str() == word)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub op: Op,
    pub text: String,
}

impl DiffLine {
    pub fn new(op: Op, text: impl Into<String>) -> Self {
        DiffLine {
            op,
            text: text.into(),
        }
    }

    pub fn to_row(&self) -> crate::ext::DiffRow {
        crate::ext::DiffRow {
            op: self.op.as_str().to_string(),
            text: hotl_types::sanitize::show_hidden(&self.text),
        }
    }
}
