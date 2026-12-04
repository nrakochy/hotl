use super::*;

/// The auto-title call (0071 T4): six words, no reasoning.
pub(super) const TITLE_MAX_TOKENS: u32 = 24;

pub(super) const TITLE_SYSTEM: &str =
    "Name this conversation in at most six words. Output only the name.";

/// Bytes of the first prompt and the first answer shown to the titler.
pub(super) const TITLE_EXCERPT_BYTES: usize = 2 * 1024;

/// Wall-clock bound on a `/btw` aside (0071 T5).
pub(super) const ASIDE_BOUND: std::time::Duration = std::time::Duration::from_secs(120);

/// The goal evaluator's output is two short lines; the bound is generous.
pub(super) const GOAL_EVAL_MAX_TOKENS: u32 = 300;

pub(super) const GOAL_EVAL_ATTEMPTS: u32 = 2;

/// Auto-title bookkeeping (0071 T4). `armed` is the config flag, cleared the
/// moment the one call is spawned; `renamed` records a `/rename` so the
/// title arm can yield to it.
pub(super) struct TitleState {
    pub(super) armed: bool,
    pub(super) renamed: bool,
}

/// The first real prompt and the first assistant text after it, each capped
/// — what the titler reads. `None` until both exist.
pub(super) fn title_material(items: &[Arc<Item>]) -> Option<String> {
    let mut prompt: Option<&str> = None;
    for item in items {
        match &**item {
            Item::User {
                text,
                synthetic: None,
                ..
            } if prompt.is_none() => prompt = Some(text),
            Item::Assistant { blocks, .. } if prompt.is_some() => {
                let answer = assistant_text(blocks);
                if answer.trim().is_empty() {
                    continue;
                }
                let cap = |s| hotl_types::text::clip_bytes(s, TITLE_EXCERPT_BYTES);
                return Some(format!(
                    "User:\n{}\n\nAssistant:\n{}",
                    cap(prompt.unwrap_or_default()),
                    cap(&answer)
                ));
            }
            _ => {}
        }
    }
    None
}

/// `/btw` (0071 T5): one sample over the turn's exact request plus the
/// question on the ephemeral tail. The durable prefix is byte-identical by
/// construction, so the whole history is cache-read priced. Detached: the
/// loop stays responsive, and the answer comes back as `AsideResult`.
pub(super) fn spawn_aside(
    shared: &Arc<SharedDeps>,
    cmd_tx: &mpsc::WeakSender<SessionCmd>,
    events: &mpsc::Sender<EngineEvent>,
    head: &Head,
    question: String,
) {
    let snapshot = head.snapshot();
    let mut tail: Vec<Arc<Item>> = (*snapshot.tail).clone();
    tail.push(Arc::new(Item::User {
        text: format!(
            "<aside>Side question from the operator. Answer briefly. This exchange is not \
             part of the task and will not be remembered.\n{question}</aside>"
        ),
        synthetic: None,
        images: Vec::new(),
    }));
    let request = SamplingRequest {
        // The session model, not the utility one: the point is the cached
        // prefix, and only the session model has it.
        model: shared.active().model.clone(),
        max_tokens: shared.active().profile.max_tokens,
        system: Arc::clone(&shared.system),
        items: Arc::clone(&snapshot.durable),
        ephemeral_tail: Arc::new(tail),
        tools: Arc::clone(shared.current_tool_defs()),
        thinking: false,
        effort: None,
        cache: if shared.config.cache_static {
            hotl_provider::CachePolicy::Static {
                prefix_ttl: shared.config.cache_ttl,
            }
        } else {
            hotl_provider::CachePolicy::Off
        },
        turn_context: None,
        cache_key: Some(Arc::clone(&shared.session_id)),
        output_format: None,
    };
    let shared = Arc::clone(shared);
    let cmd_tx = cmd_tx.clone();
    let events = events.clone();
    tokio::spawn(async move {
        let result = match tokio::time::timeout(
            ASIDE_BOUND,
            aside_sample(&shared, request, &events),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => Err(format!(
                "the aside took longer than {}s and was dropped",
                ASIDE_BOUND.as_secs()
            )),
        };
        if let Some(tx) = cmd_tx.upgrade() {
            let _ = tx.send(SessionCmd::AsideResult { question, result }).await;
        }
    });
}

/// One aside sample. A `tool_use` stop is reported, never run — an aside has
/// no permission context.
pub(super) async fn aside_sample(
    shared: &SharedDeps,
    request: SamplingRequest,
    events: &mpsc::Sender<EngineEvent>,
) -> Result<(String, TokenUsage), String> {
    let mut usage = TokenUsage::default();
    match sample_once(
        shared,
        request,
        Some(events),
        crate::RetryScope::Aside,
        &mut usage,
        None,
    )
    .await
    {
        Sampled::Answered { stop, mut text } => {
            if stop == hotl_types::StopReason::ToolUse {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(
                    "(the aside wanted to run a tool — asides can't; ask in the main prompt)",
                );
            }
            Ok((text, usage))
        }
        Sampled::Failed(e) => Err(e),
        Sampled::Ended => Err("the aside's stream ended without an answer".into()),
    }
}

/// Spawn the one auto-title call after the first completed turn, detached
/// so the loop stays responsive; the answer comes back as `SetTitle`.
pub(super) fn spawn_title(
    shared: &Arc<SharedDeps>,
    cmd_tx: &mpsc::WeakSender<SessionCmd>,
    head: &Head,
) {
    let Some(material) = title_material(&head.snapshot().durable) else {
        return;
    };
    let request = SamplingRequest {
        model: shared.housekeeping_model(),
        max_tokens: TITLE_MAX_TOKENS,
        system: TITLE_SYSTEM.into(),
        items: Arc::new(vec![Arc::new(Item::User {
            text: material,
            synthetic: None,
            images: Vec::new(),
        })]),
        ephemeral_tail: empty_tail(),
        tools: Vec::new().into(),
        thinking: false,
        effort: None,
        cache: hotl_provider::CachePolicy::Off,
        turn_context: None,
        cache_key: None,
        output_format: None,
    };
    let shared = Arc::clone(shared);
    let cmd_tx = cmd_tx.clone();
    tokio::spawn(async move {
        let (text, usage) = title_sample(&shared, request, None).await;
        let title = text
            .as_deref()
            .and_then(|t| t.lines().next())
            .and_then(hotl_types::normalize_session_name);
        if let Some(tx) = cmd_tx.upgrade() {
            let _ = tx.send(SessionCmd::SetTitle { title, usage }).await;
        }
    });
}

pub(super) async fn title_sample(
    shared: &SharedDeps,
    request: SamplingRequest,
    events: Option<&mpsc::Sender<EngineEvent>>,
) -> (Option<String>, TokenUsage) {
    one_shot_text(
        shared,
        request,
        events,
        crate::RetryScope::Title,
        SUMMARIZE_ATTEMPTS,
        None,
        |t| (!t.trim().is_empty()).then_some(t),
    )
    .await
}

pub(super) enum Sampled {
    Answered {
        stop: hotl_types::StopReason,
        text: String,
    },
    Failed(String),
    Ended,
}

pub(super) async fn sample_once(
    shared: &SharedDeps,
    request: SamplingRequest,
    events: Option<&mpsc::Sender<EngineEvent>>,
    scope: crate::RetryScope,
    spent: &mut TokenUsage,
    billed: Option<&std::sync::Mutex<TokenUsage>>,
) -> Sampled {
    let publish = |usage: TokenUsage| {
        if let Some(billed) = billed {
            *billed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = usage;
        }
    };
    let mut stream = shared.active().provider.stream(request);
    let mut sampled = Sampled::Ended;
    let mut so_far = None;
    while let Some(event) = stream.next().await {
        match event {
            Ok(StreamEvent::UsageSoFar { usage }) if billed.is_some() => {
                so_far = Some(usage);
                let mut total = *spent;
                total += usage;
                publish(total);
            }
            Ok(StreamEvent::Completed {
                stop,
                blocks,
                usage,
            }) => {
                so_far = None;
                *spent += usage;
                publish(*spent);
                sampled = Sampled::Answered {
                    stop,
                    text: assistant_text(&blocks),
                };
            }
            Ok(StreamEvent::Retrying {
                attempt,
                max,
                reason,
                delay_ms,
                status,
                request_id,
            }) => {
                if let Some(events) = events {
                    let _ = events
                        .send(EngineEvent::Retrying {
                            attempt,
                            max,
                            reason,
                            delay_ms,
                            status,
                            request_id,
                            scope,
                            discarded_partial: false,
                        })
                        .await;
                }
            }
            Ok(_) => {}
            Err(e) => {
                sampled = Sampled::Failed(e.to_string());
                crate::turn::drain_to_end(&mut stream).await;
                break;
            }
        }
    }
    if let Some(usage) = so_far {
        *spent += usage;
        publish(*spent);
    }
    sampled
}

pub(crate) async fn one_shot_text<T>(
    shared: &SharedDeps,
    request: SamplingRequest,
    events: Option<&mpsc::Sender<EngineEvent>>,
    scope: crate::RetryScope,
    attempts: u32,
    billed: Option<&std::sync::Mutex<TokenUsage>>,
    mut accept: impl FnMut(String) -> Option<T>,
) -> (Option<T>, TokenUsage) {
    let mut spent = TokenUsage::default();
    for _ in 0..attempts {
        let sampled = sample_once(shared, request.clone(), events, scope, &mut spent, billed).await;
        if let Sampled::Answered { text, .. } = sampled {
            if let Some(value) = accept(text) {
                return (Some(value), spent);
            }
        }
    }
    (None, spent)
}

/// One goal evaluation against the durable projection (0034): `summarize`'s
/// shape — fast model with session-model fallback, no thinking, no cache,
/// bounded attempts. `None` = no parseable verdict (the gate fails open).
pub(super) async fn evaluate_goal(
    shared: &SharedDeps,
    items: &[Arc<Item>],
    condition: &str,
    progress: hotl_context::goal::GoalProgress,
    evidence: &[hotl_context::goal::EvidenceLine],
    events: &mpsc::Sender<EngineEvent>,
) -> (Option<(GoalVerdict, String)>, TokenUsage) {
    let model = shared.housekeeping_model();
    let request = SamplingRequest {
        model,
        max_tokens: GOAL_EVAL_MAX_TOKENS,
        system: hotl_context::goal::GOAL_EVAL_SYSTEM.into(),
        items: Arc::new(vec![Arc::new(Item::User {
            text: hotl_context::goal::eval_prompt(condition, progress, evidence, items),
            synthetic: None,
            images: Vec::new(),
        })]),
        // A one-shot call against a prompt that is different every time:
        // nothing to cache, and nothing ephemeral to append (`summarize`).
        ephemeral_tail: empty_tail(),
        tools: Vec::new().into(),
        thinking: false,
        effort: None,
        cache: hotl_provider::CachePolicy::Off,
        turn_context: None,
        // Keyless (0045 D2), as `summarize`.
        cache_key: None,
        output_format: None,
    };
    // The evaluator is not free: its tokens are the goal loop's, and every
    // attempt counts even when the reply is unparseable (0051 decision 6).
    one_shot_text(
        shared,
        request,
        Some(events),
        crate::RetryScope::GoalEval,
        GOAL_EVAL_ATTEMPTS,
        None,
        |t| hotl_context::goal::parse_verdict(&t),
    )
    .await
}
