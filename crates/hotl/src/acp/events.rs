use super::*;

async fn read_before_off_thread(
    root: &std::path::Path,
    tool: &str,
    input: &Value,
) -> Option<hotl_tools::Before> {
    if tool != "write" {
        return None;
    }
    let (root, tool, input) = (root.to_path_buf(), tool.to_string(), input.clone());
    tokio::task::spawn_blocking(move || crate::acp_map::read_before(&root, &tool, &input))
        .await
        .ok()
        .flatten()
}

pub(super) struct EngineLink {
    pub(super) meter: hotl_engine::Meter,
    pub(super) engine: std::sync::Weak<SessionHandle>,
}

fn settle_on_answer<T: Send + 'static>(
    reply: oneshot::Sender<T>,
    writer: Writer,
    shown: ShownTo,
    session_id: String,
    tool_call_id: String,
    allowed: fn(&T) -> bool,
) -> oneshot::Sender<T> {
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let mut reply = reply;
        tokio::select! {
            answer = rx => {
                let Ok(answer) = answer else {
                    return;
                };
                let done = allowed(&answer);
                let _ = reply.send(answer);
                send_update(
                    &writer.stamped_for(shown.get()),
                    &session_id,
                    crate::acp_map::settled(tool_call_id, done),
                )
                .await;
            }
            () = reply.closed() => {
                send_update(
                    &writer.stamped_for(shown.get()),
                    &session_id,
                    crate::acp_map::settled(tool_call_id, false),
                )
                .await;
            }
        }
    });
    tx
}

/// Bounds one coalesced delta line's size; a burst that large is already a
/// caught-up backlog, not a live stream.
const DELTA_COALESCE_MAX: usize = 16 * 1024;

pub(super) struct Drain {
    pub(super) writer: Writer,
    pub(super) parked: ParkedMap,
    pub(super) pending_prompt: PendingPrompt,
    pub(super) session_id: String,
    pub(super) model: String,
    pub(super) prices: Arc<hotl_provider::catalog::PriceBook>,
    pub(super) config: SharedConfig,
    pub(super) link: EngineLink,
    pub(super) shared_caps: SharedCaps,
    pub(super) calls: crate::acp_map::ToolCalls,
    pub(super) signal: Option<RunSignal>,
}

impl Drain {
    /// Map engine events to `session/update` notifications, turn permission asks
    /// into `session/request_permission` requests, questions into
    /// `session/request_question` requests, and answer the pending prompt on
    /// TurnDone.
    pub(super) async fn run(self, mut events: mpsc::Receiver<EngineEvent>) {
        let Drain {
            writer,
            parked,
            pending_prompt,
            session_id,
            model,
            prices,
            config,
            link,
            shared_caps,
            mut calls,
            signal,
        } = self;
        let writer = writer.streaming();
        let mut held: Option<EngineEvent> = None;
        loop {
            let event = match held.take() {
                Some(e) => e,
                None => match events.recv().await {
                    Some(e) => e,
                    None => break,
                },
            };
            let out = writer.stamped();
            let caps = *lock_caps(&shared_caps);
            // Fold a burst that is already sitting in the queue into one frame —
            // one JSON line, one flush, one client parse. Cross-kind or control
            // events end the fold and are handled next iteration, in order.
            // Child prose folds per parent (0062 T1).
            let event = match event {
                EngineEvent::TextDelta(mut t) => {
                    while t.len() < DELTA_COALESCE_MAX {
                        match events.try_recv() {
                            Ok(EngineEvent::TextDelta(next)) => t.push_str(&next),
                            Ok(other) => {
                                held = Some(other);
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    EngineEvent::TextDelta(t)
                }
                EngineEvent::ThinkingDelta(mut t) => {
                    while t.len() < DELTA_COALESCE_MAX {
                        match events.try_recv() {
                            Ok(EngineEvent::ThinkingDelta(next)) => t.push_str(&next),
                            Ok(other) => {
                                held = Some(other);
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    EngineEvent::ThinkingDelta(t)
                }
                EngineEvent::ChildText {
                    parent_id,
                    text: mut t,
                } => {
                    while t.len() < DELTA_COALESCE_MAX {
                        match events.try_recv() {
                            Ok(EngineEvent::ChildText {
                                parent_id: p,
                                text: next,
                            }) if p == parent_id => t.push_str(&next),
                            Ok(other) => {
                                held = Some(other);
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    EngineEvent::ChildText { parent_id, text: t }
                }
                other => other,
            };
            if let EngineEvent::ModelChanged {
                model,
                previous,
                context_tokens,
                context_window,
            } = &event
            {
                let (config_options, ext) = {
                    let mut state = lock_config(&config);
                    state.model = model.clone();
                    state.context_window = *context_window;
                    (crate::acp_map::config_options(&state), state.ext)
                };
                let meta = ext.then(|| {
                    let mut m = serde_json::Map::new();
                    m.insert(
                        META_MODEL.into(),
                        to_json(&hotl_wire::ext::ModelChange {
                            model: model.clone(),
                            previous: previous.clone(),
                            context_tokens: *context_tokens,
                            context_window: *context_window,
                        }),
                    );
                    m
                });
                send_update(
                    &out,
                    &session_id,
                    SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate {
                        config_options,
                        meta,
                    }),
                )
                .await;
                continue;
            }
            let state_moves = matches!(
                event,
                EngineEvent::Ask { .. }
                    | EngineEvent::Question { .. }
                    | EngineEvent::EgressAsk { .. }
                    | EngineEvent::TurnDone { .. }
                    | EngineEvent::TurnStarted { .. }
            );
            match event {
                EngineEvent::Ask {
                    summary,
                    protected_why,
                    call_id,
                    tool,
                    input,
                    origin,
                    session_grant,
                    reply,
                } => {
                    let view = crate::acp_map::AskView {
                        call_id: &call_id,
                        tool: &tool,
                        input: &input,
                        summary: &summary,
                        protected_why: protected_why.as_deref(),
                        session_grant: session_grant.as_deref(),
                    };
                    let announced = calls.announced(&call_id);
                    let before = read_before_off_thread(calls.root(), &tool, &input).await;
                    let asked = calls.asked(&view, before);
                    let mut request = None;
                    if !announced {
                        let shown = asked.wire(&caps);
                        send_update(&out, &session_id, crate::acp_map::announce(&shown)).await;
                    }
                    let shown = ShownTo::new(out.client());
                    let reply = if origin.is_synthetic() {
                        settle_on_answer(
                            reply,
                            writer.clone(),
                            shown.clone(),
                            session_id.clone(),
                            asked.tool_call_id(),
                            |r: &AskReply| {
                                matches!(
                                    r,
                                    AskReply::Allow
                                        | AskReply::AllowWithSecretReads
                                        | AskReply::AllowForSession
                                )
                            },
                        )
                    } else {
                        reply
                    };
                    let options = crate::acp_map::ask_options(&summary, session_grant.is_some());
                    park(&parked, |id| {
                        let what = Request::Ask {
                            session_id: session_id.clone(),
                            asked: Box::new(asked),
                            options: options.clone(),
                        };
                        request = what.build(id, &caps);
                        Parked::Ask(AskSlot {
                            reply,
                            offered: options,
                            ext: caps.ext,
                            sent: Sent::to(what, shown),
                        })
                    });
                    if let Some(request) = request {
                        send_line(&out, request).await;
                    }
                }
                EngineEvent::Question {
                    question, reply, ..
                } => {
                    let form = form_of(&question, &caps);
                    let mut request = None;
                    let id = park(&parked, |id| {
                        let what = Request::Question {
                            session_id: session_id.clone(),
                            question,
                        };
                        request = what.build(id, &caps);
                        Parked::Question(QuestionSlot {
                            reply,
                            form,
                            sent: Sent::to(what, ShownTo::new(out.client())),
                        })
                    });
                    match (request, id) {
                        (Some(request), _) => send_line(&out, request).await,
                        (None, Some(id)) => {
                            if let Some(slot) = parked.take(id) {
                                slot.settle();
                            }
                        }
                        (None, None) => {}
                    }
                }
                // Plan 0026. Both surfaces already carried a two-way allow/deny
                // reply and already defaulted to deny, so excluding ACP would only
                // mean the eventual egress default flip silently breaks every
                // editor integration with no in-protocol recourse.
                EngineEvent::EgressAsk { host, reply } => {
                    let shown = ShownTo::new(out.client());
                    let mut call = None;
                    let mut request = None;
                    park(&parked, |id| {
                        let announce = crate::acp_map::egress_tool_call(id, &host, &caps);
                        let reply = settle_on_answer(
                            reply,
                            writer.clone(),
                            shown.clone(),
                            session_id.clone(),
                            announce.tool_call_id.clone(),
                            |d: &hotl_tools::net::EgressDecision| {
                                *d == hotl_tools::net::EgressDecision::Allow
                            },
                        );
                        let what = Request::Egress {
                            session_id: session_id.clone(),
                            host,
                        };
                        request = what.build(id, &caps);
                        call = Some(announce);
                        Parked::Egress(EgressSlot {
                            reply,
                            sent: Sent::to(what, shown),
                        })
                    });
                    if let Some(call) = call {
                        send_update(&out, &session_id, crate::acp_map::announce(&call)).await;
                    }
                    if let Some(request) = request {
                        send_line(&out, request).await;
                    }
                }
                EngineEvent::TurnDone {
                    outcome,
                    usage,
                    mispredictions,
                } => {
                    if let Some(signal) = &signal {
                        signal.turn(false);
                    }
                    // A turn that ended without its asks/questions being answered
                    // left dead reply channels behind — drop them so they can't
                    // leak.
                    drop(parked.retain(|_, slot| !slot.answered()));
                    calls.end_turn();
                    let misses = (mispredictions > 0).then_some(mispredictions);
                    let (size, ext) = {
                        let state = lock_config(&config);
                        (state.context_window, state.ext)
                    };
                    let spent = link.meter.spent_usd();
                    send_update(
                        &out,
                        &session_id,
                        SessionUpdate::UsageUpdate(UsageUpdate {
                            used: link.meter.context_tokens(),
                            size,
                            cost: (spent > 0.0).then(|| Cost {
                                amount: spent,
                                currency: "USD".into(),
                            }),
                        }),
                    )
                    .await;
                    let replies = writer.linked();
                    let answered: Vec<(u64, Value, bool, Option<SchemaAsk>)> = {
                        let mut book = lock_prompts(&pending_prompt);
                        let tags = std::mem::take(&mut book.current);
                        tags.into_iter()
                            .filter_map(|tag| {
                                let cancelled = book.cancelled.contains(&tag);
                                let id = book.ids.get(&tag).cloned()?;
                                Some((tag, id, cancelled, book.schemas.remove(&tag)))
                            })
                            .collect()
                    };
                    for (tag, id, cancelled, ask) in answered {
                        let mut total = usage;
                        let mut output = None;
                        let mut invalid = None;
                        if let Some(mut ask) = ask {
                            ask.usage += usage;
                            total = ask.usage;
                            if let (false, Outcome::Done { text }) = (cancelled, &outcome) {
                                match check_output(&ask.validator, text) {
                                    Ok(value) => output = Some(value),
                                    Err(e)
                                        if ask.retries < hotl_workflow::structured::MAX_RETRIES =>
                                    {
                                        ask.retries += 1;
                                        let format =
                                            hotl_workflow::structured::api_schema(&ask.schema)
                                                .map(Arc::new);
                                        {
                                            let mut book = lock_prompts(&pending_prompt);
                                            book.schemas.insert(tag, ask);
                                            book.current.push(tag);
                                        }
                                        let engine = link.engine.clone();
                                        let feedback =
                                            hotl_workflow::structured::retry_feedback(&e);
                                        let book = pending_prompt.clone();
                                        let refusal_writer = replies.linked();
                                        tokio::spawn(async move {
                                            if let Some(engine) = engine.upgrade() {
                                                let refused = engine
                                                    .prompt_structured_answering_or_refused(
                                                        tag,
                                                        feedback,
                                                        hotl_types::SyntheticReason::RetryFeedback,
                                                        format,
                                                    )
                                                    .await;
                                                answer_refused(&refusal_writer, book, tag, refused)
                                                    .await;
                                            }
                                        });
                                        continue;
                                    }
                                    Err(e) => invalid = Some(e),
                                }
                            }
                        }
                        let turn = TurnMeta {
                            outcome: hotl_wire::stream::OutcomeFrame::of(&outcome),
                            usage: hotl_wire::stream::UsageFrame::of(&prices, &model, &total),
                            mispredictions: misses,
                        };
                        match invalid {
                            Some(reason) => {
                                reply_output_invalid(&replies, id, &reason, ext, turn).await
                            }
                            None => {
                                reply_turn_end(&replies, id, &outcome, cancelled, ext, turn, output)
                                    .await
                            }
                        }
                        let mut book = lock_prompts(&pending_prompt);
                        book.ids.remove(&tag);
                        book.cancelled.remove(&tag);
                    }
                }
                EngineEvent::TurnStarted { tags } => {
                    lock_prompts(&pending_prompt).current = tags;
                    if let Some(signal) = &signal {
                        signal.turn(true);
                    }
                }
                other => match crate::acp_map::outgoing_at(
                    &other,
                    &caps,
                    &mut calls,
                    std::time::Instant::now(),
                ) {
                    Some(crate::acp_map::Outgoing::Update(update)) => {
                        send_update(&out, &session_id, update).await
                    }
                    Some(crate::acp_map::Outgoing::Ext(update)) => {
                        notify_ext(&out, &session_id, update).await
                    }
                    None => {}
                },
            }
            if let (true, Some(signal)) = (state_moves, &signal) {
                signal.changed.notify_one();
            }
        }
        let orphans: Vec<Value> = {
            let mut book = lock_prompts(&pending_prompt);
            let mut ids: Vec<(u64, Value)> = std::mem::take(&mut book.ids).into_iter().collect();
            ids.sort_by_key(|(tag, _)| *tag);
            book.current.clear();
            book.cancelled.clear();
            book.schemas.clear();
            ids.into_iter().map(|(_, id)| id).collect()
        };
        let replies = writer.linked();
        for id in orphans {
            reply_err(&replies, id, codes::INTERNAL, SESSION_GONE).await;
        }
        for (_, slot) in parked.drain() {
            slot.settle();
        }
    }
}

pub(super) const SESSION_GONE: &str = "session/prompt: the session is gone";

async fn reply_turn_end(
    writer: &Writer,
    id: Value,
    outcome: &Outcome,
    cancelled: bool,
    ext: bool,
    turn: TurnMeta,
    output: Option<Value>,
) {
    let mut meta = ext.then(|| {
        let mut m = serde_json::Map::new();
        m.insert(META_TURN.into(), to_json(&turn));
        m
    });
    if let Some(output) = output {
        meta.get_or_insert_with(serde_json::Map::new)
            .insert(META_OUTPUT.into(), output);
    }
    let stop = if cancelled {
        Ok(hotl_wire::acp::StopReason::Cancelled)
    } else {
        crate::acp_map::stop_reason(outcome)
    };
    match stop {
        Ok(stop_reason) => reply_ok(writer, id, &PromptResponse { stop_reason, meta }).await,
        Err(mut data) => {
            if let (Some(meta), Some(obj)) = (meta, data.as_object_mut()) {
                obj.insert("_meta".into(), Value::Object(meta));
            }
            let message = match outcome {
                Outcome::Error { message } => message.clone(),
                _ => "the turn failed".into(),
            };
            reply_error(
                writer,
                id,
                ErrorObject {
                    code: codes::INTERNAL,
                    message,
                    data: Some(data),
                },
            )
            .await;
        }
    }
}

async fn reply_output_invalid(writer: &Writer, id: Value, reason: &str, ext: bool, turn: TurnMeta) {
    let data = ext.then(|| {
        let mut meta = serde_json::Map::new();
        meta.insert(META_TURN.into(), to_json(&turn));
        to_json(&TurnErrorData { meta })
    });
    reply_error(
        writer,
        id,
        ErrorObject {
            code: codes::OUTPUT_INVALID,
            message: format!(
                "output did not validate after {} retries: {reason}",
                hotl_workflow::structured::MAX_RETRIES
            ),
            data,
        },
    )
    .await;
}
