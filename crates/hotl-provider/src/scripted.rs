use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use futures_util::stream::BoxStream;
use hotl_types::{StopReason, TokenUsage};
use serde_json::Value;

use crate::{Provider, ProviderError, SamplingRequest, StreamEvent};

/// The honest "second impl" (D9): a scripted provider driving the real engine
/// in tests. Each `stream()` call pops the next script.
pub struct ScriptedProvider {
    /// `Arc` so a handed-out stream can give its script back on drop —
    /// see [`ScriptedStream`].
    scripts: ScriptQueue,
    /// Every request the engine made, for test assertions on what the model saw.
    requests: Mutex<Vec<SamplingRequest>>,
    /// What every `max_tokens: 1` request (a cache keep-alive ping, 0073)
    /// gets instead of the next queued script. `None` = a ping pops the
    /// queue like any sample.
    ping: Mutex<Option<Script>>,
}

/// One sample's worth of scripted events.
type Script = Vec<Result<StreamEvent, ProviderError>>;
/// The scripts a [`ScriptedProvider`] has left to hand out, shared with
/// every stream it hands out so an abandoned one can give its script back.
type ScriptQueue = Arc<Mutex<VecDeque<Script>>>;

/// One scripted sample, in flight.
///
/// **A stream abandoned before end-of-stream returns its script** to the
/// front of the queue. That is what makes optimistic dispatch (S2c) testable:
/// a speculative sample cancelled on a mispredict must not eat the reply the
/// sequential rebuild is about to ask for. A stream the consumer drove to
/// `None` restores nothing — that script was really consumed — so every
/// ordinary scenario is unaffected, and an engine that abandons a stream
/// mid-flight (a cancelled turn, a mispredict) leaves the queue exactly as
/// it found it.
struct ScriptedStream {
    script: Script,
    pos: usize,
    /// Set when `poll_next` has answered `None`: the script is spent.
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
            // The hang marker: stay open forever, like a socket that only
            // pings. Spent, not restored on drop — the watchdog that drops
            // it must get the next script, as a real retry gets a new socket.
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

    /// Answer every keep-alive ping (`max_tokens: 1`) with this script,
    /// leaving the queue to the real samples — a ping count is timing.
    pub fn set_ping_reply(&self, script: Vec<Result<StreamEvent, ProviderError>>) {
        *self.ping.lock().expect("ping mutex") = Some(script);
    }

    /// Requests that were keep-alive pings.
    pub fn ping_count(&self) -> usize {
        self.requests
            .lock()
            .expect("requests mutex")
            .iter()
            .filter(|r| r.max_tokens == 1)
            .count()
    }

    /// Every captured request. Cheap since a request's history/tools are
    /// shared (`Arc`) — the clone copies pointers, not items.
    pub fn requests(&self) -> Vec<SamplingRequest> {
        self.requests.lock().expect("requests mutex").clone()
    }

    /// The most recent request, if any.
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

    /// Append a script after construction (tests that need the harness's
    /// paths before the scripts can be written).
    pub fn push_script(&self, script: Vec<Result<StreamEvent, ProviderError>>) {
        self.scripts
            .lock()
            .expect("scripted provider mutex")
            .push_back(script);
    }

    /// Convenience: a one-sample script that answers with plain text.
    pub fn text_reply(text: &str) -> Vec<Result<StreamEvent, ProviderError>> {
        Self::text_reply_with_stop(text, StopReason::EndTurn)
    }

    /// [`Self::text_reply`] with the final stop reason chosen by the test —
    /// the same events, ended however the scenario needs (MaxTokens, …).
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

    /// A sample that streams `events` and then dies. The engine's mid-stream
    /// re-sample (0050 T3) only exists for this shape: bytes arrived, so the
    /// pre-stream retry ladder is long past, and the turn used to end there.
    pub fn error_after(
        events: Vec<Result<StreamEvent, ProviderError>>,
        err: ProviderError,
    ) -> Vec<Result<StreamEvent, ProviderError>> {
        let mut script = events;
        script.push(Err(err));
        script
    }

    /// The marker `hang_after` plants: a stream that never yields again and
    /// never ends.
    pub const HANG: &'static str = "scripted: hang forever";

    /// A sample that streams `events` and then stays open without another
    /// byte — the shape a stalled thinking block has (0071 T2).
    pub fn hang_after(
        events: Vec<Result<StreamEvent, ProviderError>>,
    ) -> Vec<Result<StreamEvent, ProviderError>> {
        let mut script = events;
        script.push(Err(ProviderError::Transport(Self::HANG.into())));
        script
    }

    /// `Started`, a `thinking` block start and one delta — then nothing is
    /// sealed. Pair with [`Self::hang_after`].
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

    /// `n` text deltas inside an open block — a stream that has started but
    /// sealed nothing. Pair with [`Self::error_after`].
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

    /// Convenience: a sample that calls one tool.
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
                // A throwaway queue: an abandoned ping stream must not hand
                // its script to the next real sample.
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
