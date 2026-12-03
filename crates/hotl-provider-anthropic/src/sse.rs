//! SSE line parsing + Messages-API stream assembly.
//!
//! `SseParser` turns raw byte chunks into `data:` payload strings (chunks can
//! split mid-line; a UTF-8 code point can split mid-chunk, so bytes are
//! buffered, not lossily decoded). `Assembler` folds the Messages-API event
//! sequence into `StreamEvent`s and the final verbatim block list.

use hotl_provider::{ProviderError, SseAssembler, StreamEvent};
use hotl_types::{StopReason, TokenUsage};
use serde_json::Value;

#[derive(Default)]
pub(crate) struct Assembler {
    blocks: Vec<Value>,
    /// Accumulated partial_json per tool_use block index.
    partial_json: std::collections::HashMap<usize, String>,
    open_tool_blocks: std::collections::BTreeSet<usize>,
    usage: TokenUsage,
    stop: Option<StopReason>,
    done: Option<StreamEvent>,
    request_id: Option<String>,
}

impl SseAssembler for Assembler {
    /// Dispatch one wire event; unknown kinds (ping, future events) are ignored.
    fn handle(&mut self, data: &str) -> Result<Vec<StreamEvent>, ProviderError> {
        let v: Value = serde_json::from_str(data)
            .map_err(|e| ProviderError::Parse(format!("bad SSE json: {e}")))?;
        match v.get("type").and_then(Value::as_str).unwrap_or("") {
            "message_start" => {
                let Some(u) = v.pointer("/message/usage") else {
                    return Ok(vec![]);
                };
                crate::merge_usage(&mut self.usage, u);
                Ok(vec![StreamEvent::UsageSoFar { usage: self.usage }])
            }
            "content_block_start" => Ok(vec![self.on_block_start(&v)?]),
            "content_block_delta" => self.on_block_delta(&v),
            "content_block_stop" => self.on_block_stop(&v),
            "message_delta" => {
                self.on_message_delta(&v);
                Ok(vec![])
            }
            "message_stop" => {
                let cut = self.seal_unfinished_tool_inputs()?;
                self.seal();
                Ok(cut)
            }
            "error" => {
                let msg = v
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                // Map the wire error type to the status it would have carried
                // pre-stream, so retry/fallback classification treats an
                // in-stream overload exactly like an HTTP-level one (a 200
                // here would make the fallback-model chain unreachable for
                // the most common availability signal).
                let status = match v.pointer("/error/type").and_then(Value::as_str) {
                    Some("overloaded_error") => 529,
                    Some("rate_limit_error") => 429,
                    Some("api_error") => 500,
                    _ => 400,
                };
                Err(ProviderError::Http {
                    status,
                    message: format!("in-stream error: {msg}"),
                    retry_after: None,
                    request_id: self.request_id.clone(),
                })
            }
            _ => Ok(vec![]),
        }
    }

    fn finish(mut self) -> Result<StreamEvent, ProviderError> {
        self.done
            .take()
            .ok_or_else(|| ProviderError::Truncated("the stream ended before message_stop".into()))
    }
}

impl Assembler {
    pub(crate) fn with_request_id(request_id: Option<&str>) -> Self {
        Self {
            request_id: request_id.map(String::from),
            ..Self::default()
        }
    }

    fn on_block_start(&mut self, v: &Value) -> Result<StreamEvent, ProviderError> {
        let index =
            hotl_provider::bounded_index(v.get("index").and_then(Value::as_u64), "block index")?;
        let block = v.get("content_block").cloned().unwrap_or(Value::Null);
        let kind = block
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if self.blocks.len() <= index {
            self.blocks.resize(index + 1, Value::Null);
        }
        if kind == "tool_use" {
            self.open_tool_blocks.insert(index);
        }
        self.blocks[index] = block;
        Ok(StreamEvent::BlockStart { index, kind })
    }

    fn on_block_delta(&mut self, v: &Value) -> Result<Vec<StreamEvent>, ProviderError> {
        let index =
            hotl_provider::bounded_index(v.get("index").and_then(Value::as_u64), "block index")?;
        let delta = v.get("delta").cloned().unwrap_or(Value::Null);
        let text_of = |field: &str| {
            delta
                .get(field)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        match delta.get("type").and_then(Value::as_str).unwrap_or("") {
            "text_delta" => {
                let text = text_of("text");
                self.append_str(index, "text", &text)?;
                Ok(vec![StreamEvent::TextDelta { index, text }])
            }
            "thinking_delta" => {
                let text = text_of("thinking");
                self.append_str(index, "thinking", &text)?;
                Ok(vec![StreamEvent::ThinkingDelta { index, text }])
            }
            "input_json_delta" => {
                // `partial_json` is a HashMap and would accept any index, so
                // placement is checked explicitly to keep the same guarantee.
                if index >= self.blocks.len() {
                    return Err(ProviderError::Parse(format!(
                        "tool input delta for block {index} arrived before its \
                         content_block_start; the stream is malformed"
                    )));
                }
                let json = text_of("partial_json");
                self.partial_json.entry(index).or_default().push_str(&json);
                Ok(vec![StreamEvent::ToolInputDelta { index, json }])
            }
            "signature_delta" => {
                self.append_str(index, "signature", &text_of("signature"))?;
                Ok(vec![])
            }
            // Unknown delta kinds: skipped, not fatal (forward compat).
            _ => Ok(vec![]),
        }
    }

    /// Seal accumulated tool input into the block's `input`.
    fn on_block_stop(&mut self, v: &Value) -> Result<Vec<StreamEvent>, ProviderError> {
        let index =
            hotl_provider::bounded_index(v.get("index").and_then(Value::as_u64), "block index")?;
        self.open_tool_blocks.remove(&index);
        let mut out = Vec::new();
        if let Some(partial) = self.partial_json.remove(&index) {
            if let Some(id) = self.seal_tool_input(index, &partial, false)? {
                out.push(StreamEvent::ToolInputCutOff { id });
            }
        }
        out.push(StreamEvent::BlockEnd { index });
        Ok(out)
    }

    fn seal_tool_input(
        &mut self,
        index: usize,
        partial: &str,
        unfinished: bool,
    ) -> Result<Option<String>, ProviderError> {
        if partial.trim().is_empty() {
            if !unfinished {
                return Ok(None);
            }
            return Ok(Some(self.tool_id(index)));
        }
        let parsed = hotl_provider::repair::parse_args(partial).ok_or_else(|| {
            ProviderError::Parse(format!("tool input didn't parse at block {index}"))
        })?;
        let block = self.blocks.get_mut(index).ok_or_else(|| {
            ProviderError::Parse(format!(
                "tool input for block {index} arrived with no content_block_start; \
                 the stream is malformed"
            ))
        })?;
        block["input"] = parsed.value;
        if !(parsed.cut_off || unfinished) {
            return Ok(None);
        }
        Ok(Some(self.tool_id(index)))
    }

    fn tool_id(&self, index: usize) -> String {
        self.blocks
            .get(index)
            .and_then(|b| b.get("id"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    fn seal_unfinished_tool_inputs(&mut self) -> Result<Vec<StreamEvent>, ProviderError> {
        let mut pending: std::collections::BTreeMap<usize, String> =
            self.partial_json.drain().collect();
        for index in std::mem::take(&mut self.open_tool_blocks) {
            pending.entry(index).or_default();
        }
        let mut out = Vec::new();
        for (index, partial) in pending {
            if let Some(id) = self.seal_tool_input(index, &partial, true)? {
                out.push(StreamEvent::ToolInputCutOff { id });
            }
        }
        Ok(out)
    }

    fn on_message_delta(&mut self, v: &Value) {
        if let Some(u) = v.get("usage") {
            crate::merge_usage(&mut self.usage, u);
        }
        if let Some(s) = v.pointer("/delta/stop_reason").and_then(Value::as_str) {
            self.stop = Some(crate::stop_reason_from_wire(s));
        }
    }

    fn seal(&mut self) {
        if self.done.is_some() {
            return;
        }
        self.done = Some(StreamEvent::Completed {
            stop: self.stop.unwrap_or(StopReason::EndTurn),
            usage: self.usage,
            blocks: std::mem::take(&mut self.blocks)
                .into_iter()
                .filter(|b| !b.is_null())
                .collect(),
        });
    }

    /// INVARIANT (T2-11): text that reaches the UI also reaches the final
    /// block list — an unplaceable delta is an error, never a silent drop.
    /// Enforced by `a_delta_before_its_block_start_is_a_parse_error`.
    fn append_str(&mut self, index: usize, field: &str, s: &str) -> Result<(), ProviderError> {
        let block = self.blocks.get_mut(index).ok_or_else(|| {
            ProviderError::Parse(format!(
                "delta for block {index} arrived before its content_block_start; \
                 the stream is malformed"
            ))
        })?;
        match block.get_mut(field) {
            Some(Value::String(existing)) => existing.push_str(s),
            _ => {
                block[field] = Value::String(s.to_string());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clean_early_end_is_truncated_not_unreadable() {
        let mut a = Assembler::with_request_id(None);
        a.handle(r#"{"type":"message_start","message":{"usage":{"input_tokens":3}}}"#)
            .unwrap();
        match a.finish() {
            Err(ProviderError::Truncated(m)) => {
                assert_eq!(m, "the stream ended before message_stop")
            }
            other => panic!("expected a cut-off reply, got {other:?}"),
        }
    }

    #[test]
    fn a_second_message_stop_keeps_the_blocks() {
        let mut a = Assembler::default();
        a.handle(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        )
        .unwrap();
        a.handle(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
        )
        .unwrap();
        a.handle(r#"{"type":"content_block_stop","index":0}"#)
            .unwrap();
        a.handle(r#"{"type":"message_stop"}"#).unwrap();
        a.handle(r#"{"type":"message_stop"}"#).unwrap();
        let StreamEvent::Completed { blocks, .. } = a.finish().unwrap() else {
            panic!("wrong terminal event")
        };
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["text"], "hi");
    }

    #[test]
    fn an_in_stream_error_carries_the_request_id() {
        let mut a = Assembler::with_request_id(Some("req-7"));
        let err = a
            .handle(
                r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
            )
            .unwrap_err();
        match &err {
            ProviderError::Http {
                status, request_id, ..
            } => {
                assert_eq!(*status, 529);
                assert_eq!(request_id.as_deref(), Some("req-7"));
            }
            other => panic!("{other:?}"),
        }
        assert!(err.to_string().ends_with(" (request-id req-7)"), "{err}");
    }

    /// INVARIANT (T2-9): a wire-supplied block index above `MAX_BLOCK_INDEX` is a
    /// parse error, never an allocation. `"index": 4000000000` used to ask for
    /// four billion `Value`s.
    #[test]
    fn an_absurd_wire_index_is_a_parse_error_not_an_allocation() {
        let mut a = Assembler::default();
        let data = r#"{"type":"content_block_start","index":4000000000,
                       "content_block":{"type":"text","text":""}}"#;
        match a.handle(data) {
            Err(ProviderError::Parse(m)) => assert!(m.contains("index"), "{m}"),
            other => panic!("expected a parse error, got {other:?}"),
        }
    }

    #[test]
    fn indices_at_the_cap_still_work() {
        let mut a = Assembler::default();
        let idx = hotl_provider::MAX_BLOCK_INDEX;
        let data = format!(
            r#"{{"type":"content_block_start","index":{idx},"content_block":{{"type":"text","text":""}}}}"#
        );
        assert!(a.handle(&data).is_ok());
    }

    /// INVARIANT (T2-11): a delta the assembler cannot place in a block is a
    /// parse error. It must never be emitted to the UI and then dropped from
    /// history — the user would read text the model never sees again.
    #[test]
    fn a_delta_before_its_block_start_is_a_parse_error() {
        let mut a = Assembler::default();
        let data = r#"{"type":"content_block_delta","index":0,
                       "delta":{"type":"text_delta","text":"orphan"}}"#;
        match a.handle(data) {
            Err(ProviderError::Parse(m)) => assert!(m.contains("block 0"), "{m}"),
            other => panic!("expected a parse error, got {other:?}"),
        }
    }

    /// Same for an index inside the cap but past the blocks actually opened.
    #[test]
    fn an_out_of_range_delta_is_a_parse_error() {
        let mut a = Assembler::default();
        a.handle(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        )
        .unwrap();
        let data = r#"{"type":"content_block_delta","index":5,
                       "delta":{"type":"text_delta","text":"x"}}"#;
        assert!(matches!(a.handle(data), Err(ProviderError::Parse(_))));
    }

    /// The expensive variant: repair succeeds, the block is missing, and today
    /// `BlockEnd` returns Ok — so the tool call ships with `input: {}`.
    #[test]
    fn healed_tool_input_with_no_block_is_a_parse_error_not_an_empty_call() {
        let mut a = Assembler::default();
        // No content_block_start for index 3; only a partial_json delta would
        // normally precede the stop, so drive the partial buffer directly.
        let delta = r#"{"type":"content_block_delta","index":3,
                        "delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a.rs\"}"}}"#;
        // The delta itself is already unplaceable, and that is the first error.
        assert!(matches!(a.handle(delta), Err(ProviderError::Parse(_))));
    }

    /// A block that *was* opened still seals normally — the loud path must not
    /// break the happy path.
    #[test]
    fn an_opened_tool_block_still_seals_its_healed_input() {
        let mut a = Assembler::default();
        a.handle(r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"read","input":{}}}"#).unwrap();
        a.handle(r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\": \"a.rs"}}"#).unwrap();
        a.handle(r#"{"type":"content_block_stop","index":0}"#)
            .unwrap();
        a.handle(r#"{"type":"message_stop"}"#).unwrap();
        let StreamEvent::Completed { blocks, .. } = a.finish().unwrap() else {
            panic!("wrong terminal event")
        };
        assert_eq!(blocks[0]["input"]["path"], "a.rs", "repair must still land");
    }

    fn run_events(lines: &[&str]) -> (Vec<StreamEvent>, StreamEvent) {
        let mut a = Assembler::default();
        let mut events = Vec::new();
        for line in lines {
            events.extend(a.handle(line).unwrap());
        }
        (events, a.finish().unwrap())
    }

    #[test]
    fn a_cut_off_tool_call_is_reported_before_completed() {
        let start = r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t9","name":"write","input":{}}}"#;
        let delta = r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\": \"a.rs\", \"content\": \"fn ma"}}"#;
        let block_stop = r#"{"type":"content_block_stop","index":0}"#;
        let stop_reason = r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":9}}"#;
        let message_stop = r#"{"type":"message_stop"}"#;
        for order in [
            [start, delta, block_stop, stop_reason, message_stop],
            [start, delta, stop_reason, block_stop, message_stop],
        ] {
            let (events, done) = run_events(&order);
            let cut: Vec<&str> = events
                .iter()
                .filter_map(|e| match e {
                    StreamEvent::ToolInputCutOff { id } => Some(id.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(cut, vec!["t9"]);
            let StreamEvent::Completed { stop, blocks, .. } = done else {
                panic!("wrong terminal event")
            };
            assert_eq!(stop, StopReason::MaxTokens);
            assert_eq!(blocks[0]["input"]["content"], "fn ma");
        }
    }

    #[test]
    fn a_complete_tool_call_is_not_reported_as_cut_off() {
        let (events, _) = run_events(&[
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"read","input":{}}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\": \"a.rs\",}"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_stop"}"#,
        ]);
        assert!(!events
            .iter()
            .any(|e| matches!(e, StreamEvent::ToolInputCutOff { .. })));
    }

    #[test]
    fn a_tool_block_that_never_stopped_is_reported_as_cut_off() {
        let (events, done) = run_events(&[
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t2","name":"bash","input":{}}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\": \"rm -rf /tmp/x"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}"#,
            r#"{"type":"message_stop"}"#,
        ]);
        assert!(events
            .iter()
            .any(|e| matches!(e, StreamEvent::ToolInputCutOff { id } if id == "t2")));
        let StreamEvent::Completed { blocks, .. } = done else {
            panic!("wrong terminal event")
        };
        assert_eq!(blocks[0]["input"]["command"], "rm -rf /tmp/x");
    }

    #[test]
    fn an_unfinished_tool_block_with_no_input_is_reported_as_cut_off() {
        for lines in [
            vec![
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t3","name":"bash","input":{}}}"#,
                r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}"#,
                r#"{"type":"message_stop"}"#,
            ],
            vec![
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t3","name":"bash","input":{}}}"#,
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":""}}"#,
                r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}"#,
                r#"{"type":"message_stop"}"#,
            ],
        ] {
            let (events, _) = run_events(&lines);
            assert!(events
                .iter()
                .any(|e| matches!(e, StreamEvent::ToolInputCutOff { id } if id == "t3")));
        }
    }

    #[test]
    fn a_finished_tool_block_with_no_input_is_not_cut_off() {
        let (events, _) = run_events(&[
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t4","name":"list","input":{}}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_stop"}"#,
        ]);
        assert!(!events
            .iter()
            .any(|e| matches!(e, StreamEvent::ToolInputCutOff { .. })));
    }

    #[test]
    fn in_stream_errors_carry_availability_statuses() {
        let cases = [
            ("overloaded_error", 529),
            ("rate_limit_error", 429),
            ("api_error", 500),
            ("invalid_request_error", 400),
        ];
        for (etype, want) in cases {
            let mut a = Assembler::default();
            let data =
                format!(r#"{{"type":"error","error":{{"type":"{etype}","message":"boom"}}}}"#);
            let Err(ProviderError::Http { status, .. }) = a.handle(&data) else {
                panic!("expected an Http error for {etype}");
            };
            assert_eq!(status, want, "{etype}");
        }
        // The overload must classify as availability so fallback models fire.
        let mut a = Assembler::default();
        let err = a
            .handle(r#"{"type":"error","error":{"type":"overloaded_error","message":"o"}}"#)
            .unwrap_err();
        assert!(hotl_provider::retry::is_availability(&err));
    }

    #[test]
    fn parses_split_chunks_and_assembles_blocks() {
        let mut p = hotl_provider::SseParser::default();
        let mut a = Assembler::default();
        // A realistic stream, deliberately split mid-line across chunks.
        let wire = concat!(
            "event: message_start\n",
            r#"data: {"type":"message_start","message":{"usage":{"input_tokens":12,"cache_read_input_tokens":3}}}"#,
            "\n\n",
            "event: content_block_start\n",
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            "\n\n",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}}"#,
            "\n\n",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"lo"}}"#,
            "\n\n",
            r#"data: {"type":"content_block_stop","index":0}"#,
            "\n\n",
            r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t1","name":"read","input":{}}}"#,
            "\n\n",
            r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}"#,
            "\n\n",
            r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"\"a.rs\"}"}}"#,
            "\n\n",
            r#"data: {"type":"content_block_stop","index":1}"#,
            "\n\n",
            r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}"#,
            "\n\n",
            // Deliberately no trailing newline: the terminal event must
            // survive the flush path (it was silently dropped before R3).
            r#"data: {"type":"message_stop"}"#,
        );
        let bytes = wire.as_bytes();
        let mut events = Vec::new();
        // Feed in awkward 17-byte chunks to prove reassembly.
        for chunk in bytes.chunks(17) {
            for data in p.feed(chunk).unwrap() {
                events.extend(a.handle(&data).unwrap());
            }
        }
        for data in p.finish().unwrap() {
            events.extend(a.handle(&data).unwrap());
        }
        let done = a.finish().expect("completed");
        let StreamEvent::Completed {
            stop,
            usage,
            blocks,
        } = done
        else {
            panic!("wrong terminal event")
        };
        assert_eq!(stop, StopReason::ToolUse);
        assert_eq!(usage.input_tokens, 12);
        assert_eq!(usage.output_tokens, 7);
        assert_eq!(usage.cache_read_input_tokens, 3);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["text"], "Hello");
        assert_eq!(blocks[1]["input"]["path"], "a.rs");
        // Delta events surfaced for display.
        assert!(events
            .iter()
            .any(|e| matches!(e, StreamEvent::TextDelta { .. })));
    }

    #[test]
    fn message_start_reports_usage_so_far() {
        let mut a = Assembler::default();
        let events = a
            .handle(
                r#"{"type":"message_start","message":{"usage":{
                    "input_tokens":20,"cache_read_input_tokens":300,
                    "cache_creation_input_tokens":150,"output_tokens":1
                }}}"#,
            )
            .unwrap();
        let [StreamEvent::UsageSoFar { usage }] = events.as_slice() else {
            panic!("expected one UsageSoFar, got {events:?}")
        };
        assert_eq!(usage.input_tokens, 20);
        assert_eq!(usage.cache_read_input_tokens, 300);
        assert_eq!(usage.cache_creation_input_tokens, 150);
        assert_eq!(usage.output_tokens, 1);
        let none = a
            .handle(r#"{"type":"message_start","message":{"id":"m"}}"#)
            .unwrap();
        assert!(none.is_empty(), "no usage, nothing to report: {none:?}");
    }

    #[test]
    fn message_start_usage_carries_both_cache_fields() {
        let mut a = Assembler::default();
        a.handle(
            r#"{"type":"message_start","message":{"usage":{
                "input_tokens":20,"cache_read_input_tokens":300,
                "cache_creation_input_tokens":150
            }}}"#,
        )
        .unwrap();
        a.handle(r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":9}}"#)
            .unwrap();
        a.handle(r#"{"type":"message_stop"}"#).unwrap();
        let StreamEvent::Completed { usage, .. } = a.finish().expect("completed") else {
            panic!("wrong terminal event")
        };
        assert_eq!(usage.input_tokens, 20);
        assert_eq!(usage.cache_read_input_tokens, 300);
        assert_eq!(usage.cache_creation_input_tokens, 150);
        assert_eq!(usage.output_tokens, 9);
    }

    /// The wire's per-TTL creation breakdown (Task 5): when `cache_creation`
    /// carries the ephemeral 5m/1h fields, both buckets land distinctly from
    /// the flat `cache_creation_input_tokens` total.
    #[test]
    fn message_start_usage_carries_the_per_ttl_cache_creation_breakdown() {
        let mut a = Assembler::default();
        a.handle(
            r#"{"type":"message_start","message":{"usage":{
                "input_tokens":20,"cache_read_input_tokens":300,
                "cache_creation_input_tokens":450,
                "cache_creation":{
                    "ephemeral_5m_input_tokens":150,
                    "ephemeral_1h_input_tokens":300
                }
            }}}"#,
        )
        .unwrap();
        a.handle(r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":9}}"#)
            .unwrap();
        a.handle(r#"{"type":"message_stop"}"#).unwrap();
        let StreamEvent::Completed { usage, .. } = a.finish().expect("completed") else {
            panic!("wrong terminal event")
        };
        assert_eq!(usage.cache_creation_input_tokens, 450);
        assert_eq!(usage.cache_creation_5m_input_tokens, 150);
        assert_eq!(usage.cache_creation_1h_input_tokens, 300);
    }

    /// The same breakdown, arriving on `message_delta` instead. Both events
    /// carry `usage` and both fold through `merge_usage`, but only
    /// `message_start` was ever covered — and `message_delta` is where the
    /// *final* usage lands, so a breakdown that only arrived there would have
    /// been silently dropped from the per-TTL cost split.
    #[test]
    fn message_delta_usage_carries_the_per_ttl_cache_creation_breakdown() {
        let mut a = Assembler::default();
        // message_start reports the flat total only — no breakdown yet.
        a.handle(
            r#"{"type":"message_start","message":{"usage":{
                "input_tokens":20,"cache_creation_input_tokens":450
            }}}"#,
        )
        .unwrap();
        a.handle(
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{
                "output_tokens":9,
                "cache_creation":{
                    "ephemeral_5m_input_tokens":150,
                    "ephemeral_1h_input_tokens":300
                }
            }}"#,
        )
        .unwrap();
        a.handle(r#"{"type":"message_stop"}"#).unwrap();
        let StreamEvent::Completed { usage, .. } = a.finish().expect("completed") else {
            panic!("wrong terminal event")
        };
        assert_eq!(
            usage.cache_creation_input_tokens, 450,
            "the flat total holds"
        );
        assert_eq!(usage.cache_creation_5m_input_tokens, 150);
        assert_eq!(usage.cache_creation_1h_input_tokens, 300);
        assert_eq!(usage.output_tokens, 9);
    }

    /// The common case today: no `cache_creation` object at all. The buckets
    /// must stay zero (never guessed) while the flat total is unaffected —
    /// `catalog::cost_usd`'s fallback path depends on exactly this shape.
    #[test]
    fn message_start_usage_without_a_breakdown_leaves_ttl_buckets_zero() {
        let mut a = Assembler::default();
        a.handle(
            r#"{"type":"message_start","message":{"usage":{
                "input_tokens":20,"cache_creation_input_tokens":450
            }}}"#,
        )
        .unwrap();
        a.handle(r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":9}}"#)
            .unwrap();
        a.handle(r#"{"type":"message_stop"}"#).unwrap();
        let StreamEvent::Completed { usage, .. } = a.finish().expect("completed") else {
            panic!("wrong terminal event")
        };
        assert_eq!(usage.cache_creation_input_tokens, 450);
        assert_eq!(usage.cache_creation_5m_input_tokens, 0);
        assert_eq!(usage.cache_creation_1h_input_tokens, 0);
    }
}
