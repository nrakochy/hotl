use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use futures_util::stream::BoxStream;
use hotl_types::{StopReason, TokenUsage};
use serde_json::Value;

use crate::{Provider, ProviderError, SamplingRequest, StreamEvent};

pub struct ScriptedProvider {
    scripts: ScriptQueue,
    requests: Mutex<Vec<SamplingRequest>>,
    ping: Mutex<Option<Script>>,
}

type Script = Vec<Result<StreamEvent, ProviderError>>;
type ScriptQueue = Arc<Mutex<VecDeque<Script>>>;

struct ScriptedStream {
    script: Script,
    pos: usize,
    exhausted: bool,
    scripts: ScriptQueue,
}

impl futures_util::Stream for ScriptedStream {
    type Item = Result<StreamEvent, ProviderError>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.script.get(this.pos) {
            Some(Err(ProviderError::Transport(m))) if m == ScriptedProvider::HANG => {
                this.exhausted = true;
                std::task::Poll::Pending
            }
            Some(event) => {
                this.pos += 1;
                std::task::Poll::Ready(Some(event.clone()))
            }
            None => {
                this.exhausted = true;
                std::task::Poll::Ready(None)
            }
        }
    }
}

impl Drop for ScriptedStream {
    fn drop(&mut self) {
        if self.exhausted {
            return;
        }
        self.scripts
            .lock()
            .expect("scripted provider mutex")
            .push_front(std::mem::take(&mut self.script));
    }
}

impl ScriptedProvider {
    pub fn new(scripts: Vec<Vec<Result<StreamEvent, ProviderError>>>) -> Self {
        Self {
            scripts: Arc::new(Mutex::new(scripts.into())),
            requests: Mutex::new(Vec::new()),
            ping: Mutex::new(None),
        }
    }

    pub fn set_ping_reply(&self, script: Vec<Result<StreamEvent, ProviderError>>) {
        *self.ping.lock().expect("ping mutex") = Some(script);
    }

    pub fn ping_count(&self) -> usize {
        self.requests
            .lock()
            .expect("requests mutex")
            .iter()
            .filter(|r| r.max_tokens == 1)
            .count()
    }

    pub fn requests(&self) -> Vec<SamplingRequest> {
        self.requests.lock().expect("requests mutex").clone()
    }

    pub fn last_request(&self) -> Option<SamplingRequest> {
        self.requests
            .lock()
            .expect("requests mutex")
            .last()
            .cloned()
    }

    pub fn request_count(&self) -> usize {
        self.requests.lock().expect("requests mutex").len()
    }

    pub fn push_script(&self, script: Vec<Result<StreamEvent, ProviderError>>) {
        self.scripts
            .lock()
            .expect("scripted provider mutex")
            .push_back(script);
    }

    pub fn text_reply(text: &str) -> Vec<Result<StreamEvent, ProviderError>> {
        Self::text_reply_with_stop(text, StopReason::EndTurn)
    }

    pub fn text_reply_with_stop(
        text: &str,
        stop: StopReason,
    ) -> Vec<Result<StreamEvent, ProviderError>> {
        vec![
            Ok(StreamEvent::Started { request_id: None }),
            Ok(StreamEvent::BlockStart {
                index: 0,
                kind: "text".into(),
            }),
            Ok(StreamEvent::TextDelta {
                index: 0,
                text: text.into(),
            }),
            Ok(StreamEvent::BlockEnd { index: 0 }),
            Ok(StreamEvent::Completed {
                stop,
                usage: TokenUsage {
                    input_tokens: 10,
                    output_tokens: 5,
                    ..Default::default()
                },
                blocks: vec![serde_json::json!({"type": "text", "text": text})],
            }),
        ]
    }

    pub fn error_after(
        events: Vec<Result<StreamEvent, ProviderError>>,
        err: ProviderError,
    ) -> Vec<Result<StreamEvent, ProviderError>> {
        let mut script = events;
        script.push(Err(err));
        script
    }

    pub const HANG: &'static str = "scripted: hang forever";

    pub fn hang_after(
        events: Vec<Result<StreamEvent, ProviderError>>,
    ) -> Vec<Result<StreamEvent, ProviderError>> {
        let mut script = events;
        script.push(Err(ProviderError::Transport(Self::HANG.into())));
        script
    }

    pub fn partial_thinking(text: &str) -> Vec<Result<StreamEvent, ProviderError>> {
        vec![
            Ok(StreamEvent::Started { request_id: None }),
            Ok(StreamEvent::BlockStart {
                index: 0,
                kind: "thinking".into(),
            }),
            Ok(StreamEvent::ThinkingDelta {
                index: 0,
                text: text.into(),
            }),
        ]
    }

    pub fn partial_text(text: &str) -> Vec<Result<StreamEvent, ProviderError>> {
        vec![
            Ok(StreamEvent::Started { request_id: None }),
            Ok(StreamEvent::BlockStart {
                index: 0,
                kind: "text".into(),
            }),
            Ok(StreamEvent::TextDelta {
                index: 0,
                text: text.into(),
            }),
        ]
    }

    pub fn tool_call(
        id: &str,
        name: &str,
        input: Value,
    ) -> Vec<Result<StreamEvent, ProviderError>> {
        let block = serde_json::json!({"type": "tool_use", "id": id, "name": name, "input": input});
        vec![
            Ok(StreamEvent::Started { request_id: None }),
            Ok(StreamEvent::BlockStart {
                index: 0,
                kind: "tool_use".into(),
            }),
            Ok(StreamEvent::BlockEnd { index: 0 }),
            Ok(StreamEvent::Completed {
                stop: StopReason::ToolUse,
                usage: TokenUsage {
                    input_tokens: 10,
                    output_tokens: 8,
                    ..Default::default()
                },
                blocks: vec![block],
            }),
        ]
    }
}

impl Provider for ScriptedProvider {
    fn stream(
        &self,
        req: SamplingRequest,
    ) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
        let is_ping = req.max_tokens == 1;
        self.requests.lock().expect("requests mutex").push(req);
        if is_ping {
            if let Some(script) = self.ping.lock().expect("ping mutex").clone() {
                return Box::pin(ScriptedStream {
                    script,
                    pos: 0,
                    exhausted: false,
                    scripts: Arc::new(Mutex::new(VecDeque::new())),
                });
            }
        }
        let script = self
            .scripts
            .lock()
            .expect("scripted provider mutex")
            .pop_front()
            .unwrap_or_else(|| {
                vec![Err(ProviderError::Transport(
                    "scripted provider exhausted".into(),
                ))]
            });
        Box::pin(ScriptedStream {
            script,
            pos: 0,
            exhausted: false,
            scripts: Arc::clone(&self.scripts),
        })
    }
}
