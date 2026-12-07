use super::*;

pub(crate) enum Request {
    Ask {
        session_id: String,
        asked: Box<crate::acp_map::Asked>,
        options: Vec<hotl_wire::acp::PermissionOption>,
    },
    Question {
        session_id: String,
        question: hotl_types::Question,
    },
    Egress {
        session_id: String,
        host: String,
    },
}

impl Request {
    pub(super) fn build(&self, id: u64, caps: &ClientCaps) -> Option<Vec<u8>> {
        let line = match self {
            Request::Ask {
                session_id,
                asked,
                options,
            } => hotl_rpc::encode(&hotl_rpc::Request::new(
                id,
                "session/request_permission",
                RequestPermissionRequest {
                    session_id: session_id.clone(),
                    tool_call: asked.wire(caps),
                    options: options.clone(),
                    meta: None,
                },
            )),
            Request::Egress { session_id, host } => hotl_rpc::encode(&hotl_rpc::Request::new(
                id,
                "session/request_permission",
                RequestPermissionRequest {
                    session_id: session_id.clone(),
                    tool_call: crate::acp_map::egress_tool_call(id, host, caps),
                    options: crate::acp_map::egress_options(),
                    meta: None,
                },
            )),
            Request::Question {
                session_id,
                question,
            } if caps.elicitation_form => hotl_rpc::encode(&hotl_rpc::Request::new(
                id,
                "elicitation/create",
                crate::acp_map::question_form(session_id, question, caps.ext),
            )),
            Request::Question {
                session_id,
                question,
            } if caps.ext => hotl_rpc::encode(&hotl_rpc::Request::new(
                id,
                "_hotl/session/request_question",
                RequestQuestionParams {
                    session_id: session_id.clone(),
                    header: question.header.clone(),
                    prompt: question.prompt.clone(),
                    options: question.options.clone(),
                    multi: question.multi,
                },
            )),
            Request::Question { .. } => return None,
        };
        line.ok()
    }

    pub(super) fn announce(&self, id: u64, caps: &ClientCaps) -> Option<Vec<u8>> {
        let (session_id, call) = match self {
            Request::Ask {
                session_id, asked, ..
            } => (session_id, asked.wire(caps)),
            Request::Egress { session_id, host } => {
                (session_id, crate::acp_map::egress_tool_call(id, host, caps))
            }
            Request::Question { .. } => return None,
        };
        let params = SessionNotification {
            session_id: session_id.clone(),
            update: crate::acp_map::announce(&call),
        };
        hotl_rpc::encode(&hotl_rpc::Notification::new("session/update", &params)).ok()
    }
}

pub(super) fn form_of(question: &hotl_types::Question, caps: &ClientCaps) -> Option<FormAsk> {
    caps.elicitation_form.then(|| FormAsk {
        offered: question.options.iter().map(|o| o.label.clone()).collect(),
        multi: question.multi,
    })
}

#[derive(Clone)]
pub(crate) struct ShownTo(Arc<std::sync::atomic::AtomicU64>);

impl ShownTo {
    pub(crate) fn new(client: u64) -> Self {
        ShownTo(Arc::new(std::sync::atomic::AtomicU64::new(client)))
    }

    pub(super) fn get(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn set(&self, client: u64) {
        self.0.store(client, std::sync::atomic::Ordering::SeqCst);
    }
}

pub(crate) struct Sent {
    pub(crate) what: Request,
    pub(crate) at: std::time::Instant,
    pub(crate) client: ShownTo,
}

impl Sent {
    pub(super) fn to(what: Request, client: ShownTo) -> Self {
        Sent {
            what,
            at: std::time::Instant::now(),
            client,
        }
    }
}

pub(crate) struct AskSlot {
    pub(crate) reply: oneshot::Sender<AskReply>,
    pub(super) offered: Vec<hotl_wire::acp::PermissionOption>,
    pub(super) ext: bool,
    pub(crate) sent: Sent,
}

pub(crate) enum Parked {
    Ask(AskSlot),
    Question(QuestionSlot),
    Egress(EgressSlot),
}

impl Parked {
    pub(super) fn sent(&self) -> &Sent {
        match self {
            Parked::Ask(slot) => &slot.sent,
            Parked::Question(slot) => &slot.sent,
            Parked::Egress(slot) => &slot.sent,
        }
    }

    pub(super) fn answered(&self) -> bool {
        match self {
            Parked::Ask(slot) => slot.reply.is_closed(),
            Parked::Question(slot) => slot.reply.is_closed(),
            Parked::Egress(slot) => slot.reply.is_closed(),
        }
    }

    pub(super) fn settle(self) {
        match self {
            Parked::Ask(slot) => {
                let _ = slot.reply.send(AskReply::Deny { message: None });
            }
            Parked::Question(slot) => {
                let _ = slot.reply.send(hotl_types::QuestionAnswer::NoHuman);
            }
            Parked::Egress(slot) => {
                let _ = slot.reply.send(hotl_tools::net::EgressDecision::NoAnswer);
            }
        }
    }
}

pub(super) type ParkedMap = Arc<hotl_rpc::Pending<Parked>>;

pub(super) fn park(parked: &ParkedMap, make: impl FnOnce(u64) -> Parked) -> Option<u64> {
    let (id, guard) = parked.insert_with(make).ok()?;
    guard.disarm();
    Some(id)
}

pub(crate) struct QuestionSlot {
    pub(crate) reply: oneshot::Sender<hotl_types::QuestionAnswer>,
    pub(super) form: Option<FormAsk>,
    pub(crate) sent: Sent,
}

pub(super) struct FormAsk {
    pub(super) offered: Vec<String>,
    pub(super) multi: bool,
}

pub(super) fn question_reply_of(msg: &Value, slot: &QuestionSlot) -> hotl_types::QuestionAnswer {
    match &slot.form {
        None => question_answer_from_result(msg.get("result")),
        Some(form) => msg
            .get("result")
            .and_then(|r| {
                serde_json::from_value::<hotl_wire::acp::CreateElicitationResponse>(r.clone()).ok()
            })
            .map_or(hotl_types::QuestionAnswer::NoHuman, |r| {
                crate::acp_map::question_answer(&r, &form.offered, form.multi)
            }),
    }
}
pub(crate) struct EgressSlot {
    pub(crate) reply: oneshot::Sender<hotl_tools::net::EgressDecision>,
    pub(crate) sent: Sent,
}

fn permission_response(msg: &Value) -> Option<hotl_wire::acp::RequestPermissionResponse> {
    serde_json::from_value(msg.get("result")?.clone()).ok()
}

pub(super) fn ask_reply_of(msg: &Value, slot: &AskSlot) -> AskReply {
    match permission_response(msg) {
        Some(r) => crate::acp_map::ask_reply(&r.outcome, r.meta.as_ref(), slot.ext, &slot.offered),
        None => AskReply::Deny { message: None },
    }
}

pub(super) fn egress_decision_of(msg: &Value) -> hotl_tools::net::EgressDecision {
    match permission_response(msg) {
        Some(r) => crate::acp_map::egress_decision(&r.outcome),
        None => hotl_tools::net::EgressDecision::NoAnswer,
    }
}

/// Map an ACP client's `session/request_question` `result` to a
/// `QuestionAnswer`: `{"selected":["label", ...]}` or `{"freeText":"..."}`.
/// Anything else (including a missing/malformed result, or a client that
/// hangs up before replying) resolves to `NoHuman` — never a hang, and
/// never anything that could be mistaken for a permission grant.
pub(super) fn question_answer_from_result(result: Option<&Value>) -> hotl_types::QuestionAnswer {
    let Some(r) = result else {
        return hotl_types::QuestionAnswer::NoHuman;
    };
    if let Some(text) = r.get("freeText").and_then(Value::as_str) {
        return hotl_types::QuestionAnswer::FreeText(text.to_string());
    }
    if let Some(arr) = r.get("selected").and_then(Value::as_array) {
        let labels: Vec<String> = arr
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect();
        if !labels.is_empty() {
            return hotl_types::QuestionAnswer::Selected(labels);
        }
    }
    hotl_types::QuestionAnswer::NoHuman
}

impl Connection {
    pub(crate) fn parked_requests(&self) -> Vec<Vec<u8>> {
        let caps = match self.session.as_ref() {
            Some(state) => *lock_caps(&state.caps),
            None => self.client_caps,
        };
        let client = self.writer.client();
        let fresh = |sent: &Sent| sent.client.get() != client;
        let mut parked: Vec<(u64, Vec<u8>)> = Vec::new();
        self.parked.retain(|_, slot| !slot.answered());
        self.parked.each_mut(|id, slot| {
            if !fresh(slot.sent()) {
                return;
            }
            let Some(request) = slot.sent().what.build(id, &caps) else {
                return;
            };
            match slot {
                Parked::Ask(ask) => ask.ext = caps.ext,
                Parked::Question(question) => {
                    if let Request::Question { question: q, .. } = &question.sent.what {
                        question.form = form_of(q, &caps);
                    }
                }
                Parked::Egress(_) => {}
            }
            slot.sent().client.set(client);
            parked.extend(slot.sent().what.announce(id, &caps).map(|a| (id, a)));
            parked.push((id, request));
        });
        parked.sort_by_key(|(id, _)| *id);
        parked.into_iter().map(|(_, request)| request).collect()
    }

    pub(crate) fn side_requests(&self, caps: &ClientCaps) -> Vec<Vec<u8>> {
        let mut parked: Vec<(u64, Vec<u8>)> = Vec::new();
        self.parked.each_mut(|id, slot| {
            if slot.answered() {
                return;
            }
            parked.extend(slot.sent().what.build(id, caps).map(|r| (id, r)));
        });
        parked.sort_by_key(|(id, _)| *id);
        parked.into_iter().map(|(_, request)| request).collect()
    }

    fn adopt_side_caps(&self, id: u64, caps: &ClientCaps) -> Option<&'static str> {
        let mut kind = None;
        self.parked.each_mut(|slot_id, slot| {
            if slot_id != id {
                return;
            }
            kind = Some(match slot {
                Parked::Ask(ask) => {
                    ask.ext = caps.ext;
                    "ask"
                }
                Parked::Question(question) => {
                    if let Request::Question { question: q, .. } = &question.sent.what {
                        question.form = form_of(q, caps);
                    }
                    "question"
                }
                Parked::Egress(_) => "ask",
            });
        });
        kind
    }

    pub(crate) async fn answer_from_side(
        &mut self,
        msg: &Value,
        caps: &ClientCaps,
    ) -> Option<(&'static str, u64)> {
        if msg.get("method").is_some() {
            return None;
        }
        let id = msg.get("id").and_then(Value::as_u64)?;
        let kind = self.adopt_side_caps(id, caps)?;
        self.on_message(msg).await;
        Some((kind, id))
    }

    pub(crate) fn expire_parked(&self, after: std::time::Duration) -> Vec<u64> {
        if after.is_zero() {
            return Vec::new();
        }
        let message = format!("expired after {} s with no human", after.as_secs());
        let now = std::time::Instant::now();
        let expired = |sent: &Sent| now.duration_since(sent.at) >= after;
        let mut closed = Vec::new();
        let gone = self.parked.retain(|_, slot| !expired(slot.sent()));
        for (id, slot) in gone {
            match slot {
                Parked::Ask(slot) => {
                    let _ = slot.reply.send(AskReply::Deny {
                        message: Some(message.clone()),
                    });
                }
                Parked::Egress(slot) => {
                    let _ = slot.reply.send(hotl_tools::net::EgressDecision::NoAnswer);
                }
                Parked::Question(slot) => {
                    let _ = slot.reply.send(hotl_types::QuestionAnswer::NoHuman);
                }
            }
            closed.push(id);
        }
        closed.sort_unstable();
        closed
    }
}
