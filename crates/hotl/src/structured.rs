//! `hotl -p "…" --json-schema <file>` — structured output with validation and
//! bounded retry. The schema rides into context as a
//! tagged instruction item; the final answer is validated against it; a
//! validation error feeds back as `RetryFeedback` for up to 2 retries
//! (LangChain `ToolStrategy.handle_errors` shape). Valid JSON → stdout;
//! exhaustion → non-zero exit.

use hotl_engine::{EngineEvent, Outcome, SessionHandle};
use hotl_types::{Item, SyntheticReason, TokenUsage};
use serde_json::Value;

/// Fence stripping, validation and the contract text live in `hotl-workflow`
/// (0044) so the workflow runner's per-agent schemas and `--json-schema` share
/// one validator; re-exported here for the existing call sites.
pub(crate) use hotl_workflow::structured::{validate, MAX_RETRIES};

/// The schema as a tagged instruction item pushed into the session's context.
pub(crate) fn contract_item(schema: &Value) -> Item {
    Item::User {
        text: hotl_workflow::structured::contract_text(schema),
        synthetic: Some(SyntheticReason::SystemReminder),
        images: Vec::new(),
    }
}

/// Drive the session: prompt, validate the answer, and on a validation error
/// feed it back (tagged `RetryFeedback`) up to `max_retries` times.
pub(crate) async fn run_structured(
    handle: &mut SessionHandle,
    schema: &Value,
    prompt: &str,
    max_retries: u32,
) -> Result<Value, String> {
    handle.prompt(prompt.to_string()).await;
    structured_loop(handle, schema, max_retries, wait_for_done)
        .await
        .map(|(value, _)| value)
}

/// The validate-and-retry loop behind [`run_structured`], for a caller that
/// has already issued the first prompt and drains the session its own way
/// (`wait` answers asks, forwards events, whatever the surface needs). Usage
/// is summed across every attempt.
pub(crate) async fn structured_loop<H, F>(
    handle: &mut H,
    schema: &Value,
    max_retries: u32,
    mut wait: F,
) -> Result<(Value, TokenUsage), String>
where
    H: crate::spawn::ChildSession + ?Sized,
    F: AsyncFnMut(&mut H) -> Result<(String, TokenUsage), String>,
{
    let validator = jsonschema::validator_for(schema)
        .map_err(|e| format!("the --json-schema file is not a valid JSON Schema: {e}"))?;
    let mut attempts = 0;
    let mut total = TokenUsage::default();
    loop {
        let (text, usage) = wait(handle).await?;
        total += usage;
        match validate(&validator, &text) {
            Ok(value) => return Ok((value, total)),
            Err(e) if attempts < max_retries => {
                attempts += 1;
                let feedback = hotl_workflow::structured::retry_feedback(&e);
                // 0073 D8: the retry turn asks the API for the schema too, when
                // the grammar can take it; the check above keeps the original.
                match hotl_workflow::structured::api_schema(schema) {
                    Some(adapted) => {
                        handle
                            .prompt_structured(
                                feedback,
                                SyntheticReason::RetryFeedback,
                                std::sync::Arc::new(adapted),
                            )
                            .await
                    }
                    None => {
                        handle
                            .prompt_tagged(feedback, SyntheticReason::RetryFeedback)
                            .await
                    }
                }
            }
            Err(e) => {
                return Err(format!(
                    "output did not validate after {max_retries} retries: {e}"
                ))
            }
        }
    }
}

/// Wait for the turn to complete, returning the assistant text and the turn's
/// usage, or an error for a non-`Done` outcome. Ask events cannot occur
/// (headless default-deny), but are denied defensively.
async fn wait_for_done(handle: &mut SessionHandle) -> Result<(String, TokenUsage), String> {
    while let Some(event) = handle.events.recv().await {
        match event {
            EngineEvent::Ask { summary, reply, .. } => {
                let message = crate::agent::scaffold::headless_bash_denial(
                    &summary,
                    &hotl_tools::sandbox::probe(),
                    hotl_tools::sandbox::reachable_daemon_socket().is_some(),
                );
                let _ = reply.send(hotl_engine::AskReply::Deny { message });
            }
            // Headless never installs the egress sink, so this should be
            // unreachable — answered explicitly anyway, because "unreachable
            // and therefore fine to drop" is how a fail-closed path turns into
            // a 120-second hang (0026 Step 4.5).
            EngineEvent::EgressAsk { reply, .. } => {
                let _ = reply.send(hotl_tools::net::EgressDecision::NoAnswer);
            }
            EngineEvent::TurnDone { outcome, usage, .. } => return turn_result(outcome, usage),
            _ => {}
        }
    }
    Err("session ended before the turn completed".into())
}

fn turn_result(outcome: Outcome, usage: TokenUsage) -> Result<(String, TokenUsage), String> {
    match outcome {
        Outcome::Done { text } => Ok((text, usage)),
        Outcome::Refused => Err("the model refused the request".into()),
        Outcome::TurnLimit => Err("hit the turn limit before answering".into()),
        other => Err(format!(
            "the turn did not complete: {}",
            hotl_engine::outcome_sentence(&other)
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validate_reports_instructive_errors_and_strips_fences() {
        let schema = json!({"type":"object","required":["name"],
            "properties":{"name":{"type":"string"}}});
        let v = jsonschema::validator_for(&schema).unwrap();
        let err = validate(&v, r#"{"nome": "x"}"#).unwrap_err();
        assert!(err.contains("name"), "names the violation: {err}");
        assert!(validate(&v, "not json").unwrap_err().contains("JSON"));
        assert!(
            validate(&v, "```json\n{\"name\":\"x\"}\n```").is_ok(),
            "fences stripped"
        );
        assert_eq!(validate(&v, r#"{"name":"ok"}"#).unwrap()["name"], "ok");
    }

    #[test]
    fn a_structured_run_that_is_cancelled_says_interrupted() {
        let err = turn_result(Outcome::Cancelled, TokenUsage::default()).unwrap_err();
        assert_eq!(err, "the turn did not complete: interrupted");
        let err = turn_result(
            Outcome::DenialSpiral {
                consecutive: 3,
                total: 4,
            },
            TokenUsage::default(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "the turn did not complete: stopped — 3 calls denied in a row (4 this turn)"
        );
    }

    #[test]
    fn contract_item_is_tagged() {
        let item = contract_item(&json!({"type":"object"}));
        let Item::User {
            text, synthetic, ..
        } = item
        else {
            panic!()
        };
        assert_eq!(synthetic, Some(SyntheticReason::SystemReminder));
        assert!(text.contains("output-contract"));
    }

    /// A session whose first sample is invalid (`{}` — missing `name`) and
    /// whose second is valid. The guard is the log's directory.
    fn invalid_then_valid() -> (
        SessionHandle,
        std::sync::Arc<hotl_provider::ScriptedProvider>,
        tempfile::TempDir,
    ) {
        use hotl_engine::{spawn_session, EngineConfig};

        use hotl_provider::ScriptedProvider;
        use hotl_store::{Masker, SessionLog};

        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 0).unwrap();
        let provider = Arc::new(ScriptedProvider::new(vec![
            ScriptedProvider::text_reply("{}"),
            ScriptedProvider::text_reply(r#"{"name":"ok"}"#),
        ]));
        let mut deps = hotl_testkit::session_deps(provider.clone(), log);
        deps.system = "sys".into();
        deps.config = EngineConfig {
            max_turns: 4,
            ..Default::default()
        };
        let handle = spawn_session(deps);
        (handle, provider, dir)
    }

    #[hotl_test_macros::test]
    async fn retries_on_invalid_then_succeeds() {
        let (mut handle, provider, _dir) = invalid_then_valid();
        let schema = json!({"type":"object","required":["name"]});
        let out = run_structured(&mut handle, &schema, "give me a name", 2)
            .await
            .unwrap();
        assert_eq!(out["name"], "ok");
        // The retry request carried tagged feedback, not bare user text.
        let second = &provider.requests()[1];
        assert!(
            second.items.iter().any(|i| matches!(
                &**i,
                Item::User {
                    synthetic: Some(SyntheticReason::RetryFeedback),
                    ..
                }
            )),
            "the retry must feed back as a tagged RetryFeedback item"
        );
    }

    /// D8: the first attempt is today's bytes — no `output_format` — and the
    /// retry carries the **adapted** schema (`additionalProperties: false`
    /// added, the constraint keywords stripped), not the file's.
    #[hotl_test_macros::test]
    async fn a_validation_miss_retries_with_the_adapted_schema() {
        let (mut handle, provider, _dir) = invalid_then_valid();
        let schema = json!({
            "type": "object",
            "required": ["name"],
            "properties": {"name": {"type": "string", "minLength": 1}}
        });
        run_structured(&mut handle, &schema, "give me a name", 2)
            .await
            .unwrap();
        let reqs = provider.requests();
        assert_eq!(reqs.len(), 2);
        assert!(
            reqs[0].output_format.is_none(),
            "the first attempt sends no format"
        );
        let adapted = hotl_workflow::structured::api_schema(&schema).unwrap();
        assert_eq!(reqs[1].output_format.as_deref(), Some(&adapted));
        assert_eq!(adapted["additionalProperties"], false);
        assert!(adapted["properties"]["name"].get("minLength").is_none());
        assert_ne!(adapted, schema, "adapted, not the file's schema");
    }

    /// A schema the grammar cannot take (`$ref`) retries as before: tagged
    /// feedback, no format.
    #[hotl_test_macros::test]
    async fn a_ref_schema_retries_without_a_format() {
        let (mut handle, provider, _dir) = invalid_then_valid();
        let schema = json!({
            "type": "object",
            "required": ["name"],
            "properties": {"name": {"$ref": "#/$defs/s"}},
            "$defs": {"s": {"type": "string"}}
        });
        run_structured(&mut handle, &schema, "give me a name", 2)
            .await
            .unwrap();
        let reqs = provider.requests();
        assert_eq!(reqs.len(), 2);
        assert!(
            reqs.iter().all(|r| r.output_format.is_none()),
            "no format anywhere"
        );
        assert!(reqs[1].items.iter().any(|i| matches!(
            &**i,
            Item::User {
                synthetic: Some(SyntheticReason::RetryFeedback),
                ..
            }
        )));
    }

    /// The loop itself, driven by a caller-issued prompt: usage is the sum
    /// over every attempt, not the last one's.
    #[hotl_test_macros::test]
    async fn structured_loop_sums_usage_across_attempts() {
        let (mut handle, _provider, _dir) = invalid_then_valid();
        let schema = json!({"type":"object","required":["name"]});
        handle.prompt("give me a name".into()).await;
        let (out, usage) = structured_loop(&mut handle, &schema, 2, wait_for_done)
            .await
            .unwrap();
        assert_eq!(out["name"], "ok");
        // `text_reply` bills 10 in / 5 out per sample; two samples ran.
        assert_eq!(usage.input_tokens, 20);
        assert_eq!(usage.output_tokens, 10);
    }
}
