use super::*;

impl Connection {
    pub(super) async fn stop(&mut self, id: Value) -> Result<(), RpcError> {
        let retired = retire_session(&self.writer, &mut self.session, &self.parked).await;
        finish_later(&mut self.ending, retired);
        reply_ok(&self.writer, id, &Ack { ok: true }).await;
        Ok(())
    }

    pub(super) async fn rename(&mut self, msg: &Value, id: Value) -> Result<(), RpcError> {
        let state = self.session()?;
        let name = msg
            .pointer("/params/name")
            .and_then(Value::as_str)
            .and_then(hotl_types::normalize_session_name)
            .ok_or_else(|| {
                invalid("_hotl/session/rename requires params.name (1–64 chars after trimming)")
            })?;
        state.handle.rename(name.clone()).await;
        reply_ok(&self.writer, id, &Ack { ok: true }).await;
        send_update(
            &self.writer,
            &state.id,
            SessionUpdate::SessionInfoUpdate(SessionInfoUpdate {
                title: Some(name),
                updated_at: None,
                meta: None,
            }),
        )
        .await;
        Ok(())
    }

    pub(super) async fn set_color(&mut self, msg: &Value, id: Value) -> Result<(), RpcError> {
        let state = self.session()?;
        let color = match msg.pointer("/params/color") {
            Some(Value::Null) => None,
            Some(Value::String(c)) => Some(
                hotl_theme::session_color(c)
                    .ok_or_else(|| invalid(format!("unknown color {c:?}")))?
                    .to_string(),
            ),
            _ => {
                return Err(invalid(
                    "_hotl/session/set_color requires params.color (a color name or null)",
                ))
            }
        };
        state.handle.set_color(color).await;
        reply_ok(&self.writer, id, &Ack { ok: true }).await;
        Ok(())
    }

    pub(super) async fn set_goal(&mut self, msg: &Value, id: Value) -> Result<(), RpcError> {
        let state = self.session()?;
        // `null` clears; a string must survive `normalize_goal`. No
        // bespoke broadcast: the engine emits
        // `GoalChanged`, which the drain's catch-all relays to every
        // attached surface — and that path also covers the clears the
        // engine initiates itself (met/impossible verdicts), which a
        // handler-side notify never could.
        let raw = msg.pointer("/params/goal");
        let goal = match raw {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(hotl_types::normalize_goal(s).ok_or_else(|| {
                invalid(
                    "_hotl/session/set_goal requires params.goal of 1–4000 chars \
                     (or null to clear)",
                )
            })?),
            Some(_) => {
                return Err(invalid(
                    "_hotl/session/set_goal requires params.goal (a string, or null to clear)",
                ));
            }
        };
        state.handle.set_goal(goal.clone()).await;
        reply_ok(&self.writer, id, &GoalAck { ok: true, goal }).await;
        Ok(())
    }

    // `/remember` (0069). With `params.note`: the engine asks the owner
    // through the ordinary `session/request_permission` while this request
    // is in flight — a client that answers permission requests needs
    // nothing new — then replies `{"ok": true}` or the refusal text as an
    // error (read-only, declined, over the cap). Without a note: a
    // `memory_report` reply with the dial, the file and its
    // entries. The write itself reaches every surface as `memory_changed`.
    pub(super) async fn remember(&mut self, msg: &Value, id: Value) -> Result<(), RpcError> {
        let state = self.session()?;
        let Some(raw) = text_param(msg, "note") else {
            let report = state
                .handle
                .memory_report()
                .await
                .ok_or_else(|| internal("_hotl/session/remember: memory is off"))?;
            reply_ok(
                &self.writer,
                id,
                &AcpOnlyUpdate::MemoryReport {
                    mode: report.mode.as_str().into(),
                    path: report.path.display().to_string(),
                    bytes: report.bytes,
                    cap: report.cap,
                    entries: report
                        .entries
                        .iter()
                        .map(|e| MemoryEntryRow {
                            date: e.date.clone(),
                            note: e.note.clone(),
                        })
                        .collect(),
                },
            )
            .await;
            return Ok(());
        };
        let note = hotl_types::normalize_memory_note(raw).ok_or_else(|| {
            invalid(format!(
                "_hotl/session/remember requires params.note of 1–{} characters on one line",
                hotl_types::MEMORY_NOTE_MAX_CHARS
            ))
        })?;
        // Off the read loop: the owner's answer to the confirm arrives
        // through this very loop, so awaiting here would deadlock it.
        let pending = state.handle.remember(note);
        let writer = self.writer.linked();
        tokio::spawn(async move {
            match pending.await {
                Ok(()) => reply_ok(&writer, id, &Ack { ok: true }).await,
                Err(why) => {
                    reply_err(
                        &writer,
                        id,
                        codes::INTERNAL,
                        &format!("_hotl/session/remember: {why}"),
                    )
                    .await
                }
            }
        });
        Ok(())
    }

    pub(super) async fn steer(&mut self, msg: &Value, id: Value) -> Result<(), RpcError> {
        let state = self.session()?;
        let text = msg
            .pointer("/params/text")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("_hotl/session/steer requires params.text"))?;
        let images = crate::images::parse_images(msg.pointer("/params").unwrap_or(&Value::Null))
            .map_err(|e| internal(format!("_hotl/session/steer: {e}")))?;
        state.handle.steer_with(text.to_string(), images).await;
        reply_ok(&self.writer, id, &Queued { queued: true }).await;
        Ok(())
    }

    pub(super) async fn shell_note(&mut self, msg: &Value, id: Value) -> Result<(), RpcError> {
        let state = self.session()?;
        let command = msg.pointer("/params/command").and_then(Value::as_str);
        let output = msg.pointer("/params/output").and_then(Value::as_str);
        let (Some(command), Some(output)) = (command, output) else {
            return Err(invalid(
                "_hotl/session/shell_note requires params.command and params.output",
            ));
        };
        let exit_code = msg
            .pointer("/params/exitCode")
            .and_then(Value::as_i64)
            .and_then(|c| i32::try_from(c).ok());
        let end = msg
            .pointer("/params/end")
            .and_then(Value::as_str)
            .filter(|e| hotl_engine::SHELL_NOTE_ENDS.contains(e));
        state
            .handle
            .shell_note(command, output, exit_code, end)
            .await;
        reply_ok(&self.writer, id, &Ack { ok: true }).await;
        Ok(())
    }

    // `/compact [focus]` (0066): ack with whether it ran now or waits for
    // the turn boundary; the fold's own frames ride `session/update`.
    pub(super) async fn fold(&mut self, msg: &Value, id: Value) -> Result<(), RpcError> {
        let state = self.session()?;
        let bad_focus = || invalid("_hotl/session/fold: focus must be 1–4000 chars after trimming");
        let focus = match msg.pointer("/params/focus") {
            None | Some(Value::Null) => None,
            Some(Value::String(raw)) => {
                hotl_types::normalize_focus(raw).map_err(|_| bad_focus())?
            }
            Some(_) => return Err(bad_focus()),
        };
        let queued = match state.handle.fold(focus).await {
            Some(hotl_engine::FoldAdmission::Started) => false,
            Some(hotl_engine::FoldAdmission::Queued) => true,
            None => return Err(not_found("_hotl/session/fold: the session is gone")),
        };
        reply_ok(&self.writer, id, &Queued { queued }).await;
        Ok(())
    }

    // Re-read `config.toml` and rebuild the engine behind this connection,
    // then re-open the live session through the ordinary resume path so its
    // items, todos, name and mode carry forward. Everything a scaffold
    // owns reloads: model, `[[allow]]`, `[[mcp]]`, `[[hook]]`, skills, the
    // system prompt, `[context]`. What cannot is process-wide set-once
    // state — `[sandbox]` extras, `[network]` egress, the thread pools —
    // which the client is told about rather than left to guess at.
    pub(super) async fn reload_config(&mut self, id: Value) -> Result<(), RpcError> {
        let hook = self.reload.as_mut().ok_or_else(|| {
            internal("_hotl/session/reload_config is not supported on this connection")
        })?;
        // A `config.toml` with a typo must never take the live session
        // down: on failure the running engine is left exactly as it was.
        let (new_factory, new_info, warnings) = hook().await.map_err(|e| {
            let mut error = internal(format!("config reload failed: {e}"));
            error.data = Some(to_json(&AcpOnlyUpdate::ConfigReloadFailed {
                reason: e.to_string(),
            }));
            error
        })?;
        if !new_info.key_available && self.session.is_some() {
            return Err(ErrorObject::new(codes::AUTH_REQUIRED, NO_KEY_MESSAGE));
        }
        self.factory = new_factory;
        self.info = new_info;
        // No live session: the new factory is in place and the next
        // `session/new` gets the reloaded engine. Nothing to re-open.
        let Some((client_id, store_id, cwd, mcp)) = self.session.as_ref().map(|s| {
            (
                s.id.clone(),
                s.store_id.clone(),
                s.cwd.clone(),
                s.mcp.clone(),
            )
        }) else {
            reply_ok(
                &self.writer,
                id,
                &ReloadAck {
                    ok: true,
                    model: self.info.model.clone(),
                    warnings,
                },
            )
            .await;
            return Ok(());
        };
        // `name: None` so the replay inherits the session's own name, and
        // `SessionSpec::Load` so it inherits its own mode: a logged
        // `/mode` outlives a `[permissions] mode` edit, exactly as across
        // `hotl resume`. A session that never set one has nothing to
        // inherit and takes the reloaded default — which the ack and the
        // broadcast both report, so no client has to infer it.
        let spec = SessionSpec::Load {
            session_id: store_id,
            name: None,
            no_worktree: false,
            cwd: cwd.clone(),
            replay: false,
            mcp: mcp.clone(),
        };
        // The factory swapped but re-opening failed: say so loudly.
        // The connection has no session now, so `session/new` is the
        // way back — and it will use the reloaded engine.
        let open = open_off_thread(&mut self.factory, spec)
            .await
            .map_err(|e| internal(format!("config reloaded but session re-open failed: {e}")))?;
        let mode = open.mode.clone();
        let plan = open.plan;
        let sid = client_id;
        install_session(
            open,
            sid.clone(),
            cwd,
            false,
            &self.writer,
            &mut self.session,
            &self.parked,
            &self.info.model,
            &self.info.fallback_models,
            self.client_caps,
            self.info.context_window,
        )
        .await;
        if let Some(state) = self.session.as_mut() {
            state.mcp = mcp;
        }
        let info = &self.info;
        reply_ok(
            &self.writer,
            id,
            &ReloadSessionAck {
                kind: "config_reloaded",
                ok: true,
                session_id: sid,
                model: info.model.clone(),
                mode,
                plan,
                context_window: info.context_window,
                skills: skill_roster(info),
                workflows: workflow_roster(info),
                warnings,
            },
        )
        .await;
        Ok(())
    }

    // `/btw` (0071 T5): ack, then the engine broadcasts `aside_result`
    // (or `aside_failed`) through the update stream like any event.
    pub(super) async fn aside(&mut self, msg: &Value, id: Value) -> Result<(), RpcError> {
        let state = self.session_for("_hotl/session/aside")?;
        let question = text_param(msg, "question")
            .ok_or_else(|| invalid("_hotl/session/aside requires params.question"))?;
        state.handle.aside(question.to_string()).await;
        reply_ok(&self.writer, id, &Ack { ok: true }).await;
        Ok(())
    }

    pub(super) async fn context(&mut self, id: Value) -> Result<(), RpcError> {
        let state = self.session_for("_hotl/session/context")?;
        let b = state
            .handle
            .context_breakdown()
            .await
            .ok_or_else(|| not_found("_hotl/session/context: the session is gone"))?;
        reply_ok(
            &self.writer,
            id,
            &AcpOnlyUpdate::ContextReport {
                window: Some(b.window),
                rows: b.rows,
            },
        )
        .await;
        Ok(())
    }

    // Every workflow run this process has started (0044), live.
    pub(super) async fn workflows(&mut self, id: Value) -> Result<(), RpcError> {
        self.session_for("_hotl/session/workflows")?;
        let mut payload = (self.info.workflows_report)();
        payload["type"] = json!("workflows_report");
        reply_ok(&self.writer, id, &payload).await;
        Ok(())
    }

    // `/jobs` (0064): the reply is the `jobs_report`.
    pub(super) async fn jobs(&mut self, id: Value) -> Result<(), RpcError> {
        let state = self.session_for("_hotl/session/jobs")?;
        let jobs = state.handle.jobs().await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let rows: Vec<JobRow> = jobs
            .iter()
            .map(|j| {
                let (state_word, rc, ended) = match &j.state {
                    hotl_tools::jobs::JobState::Running => (JobState::Running, None, now),
                    hotl_tools::jobs::JobState::Done { rc, ended_ms } => {
                        (JobState::Done, Some(rc.to_string()), *ended_ms)
                    }
                };
                JobRow {
                    id: j.id.clone(),
                    pid: j.pid,
                    command: j.command.clone(),
                    started_ms: j.started_ms,
                    detached: j.detached,
                    state: state_word.as_str().into(),
                    rc,
                    secs: ended.saturating_sub(j.started_ms) / 1000,
                }
            })
            .collect();
        reply_ok(&self.writer, id, &AcpOnlyUpdate::JobsReport { jobs: rows }).await;
        Ok(())
    }

    // `/agents` (0072): the reply is the `children_report`.
    pub(super) async fn children(&mut self, id: Value) -> Result<(), RpcError> {
        let state = self.session_for("_hotl/session/children")?;
        let children = state.handle.children().await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let rows: Vec<ChildRow> = children
            .iter()
            .map(|c| {
                use hotl_tools::children::ChildState;
                let (state_word, ok) = match &c.state {
                    ChildState::Running | ChildState::Finishing => {
                        (hotl_wire::ext::ChildState::Running, None)
                    }
                    ChildState::Done { ok, .. } => (hotl_wire::ext::ChildState::Done, Some(*ok)),
                    ChildState::Closed => (hotl_wire::ext::ChildState::Closed, None),
                };
                ChildRow {
                    id: c.id.clone(),
                    call_id: c.call_id.clone(),
                    agent_type: c.agent_type.clone(),
                    summary: c.summary.clone(),
                    started_ms: c.started_ms,
                    background: c.background,
                    isolated: c.isolated,
                    state: state_word.as_str().into(),
                    ok,
                    secs: c.secs(now),
                }
            })
            .collect();
        reply_ok(
            &self.writer,
            id,
            &AcpOnlyUpdate::ChildrenReport { children: rows },
        )
        .await;
        Ok(())
    }

    // `/agents stop <id>` (0072): interrupts a running child or closes a
    // parked one; the `agent` done frame that follows is the outcome.
    pub(super) async fn stop_child(&mut self, msg: &Value, id: Value) -> Result<(), RpcError> {
        let state = self.session_for("_hotl/session/children/stop")?;
        let child = text_param(msg, "child")
            .ok_or_else(|| invalid("_hotl/session/children/stop requires params.child"))?;
        let stopped = state.handle.stop_child(child).await;
        reply_ok(&self.writer, id, &StoppedAck { ok: true, stopped }).await;
        Ok(())
    }

    // `/jobs stop <id>` (0064): kills the tree; the `job_done` frame that
    // follows is the outcome.
    pub(super) async fn stop_job(&mut self, msg: &Value, id: Value) -> Result<(), RpcError> {
        let state = self.session_for("_hotl/session/jobs/stop")?;
        let job = text_param(msg, "job")
            .ok_or_else(|| invalid("_hotl/session/jobs/stop requires params.job"))?;
        let stopped = state.handle.stop_job(job).await;
        reply_ok(&self.writer, id, &StoppedAck { ok: true, stopped }).await;
        Ok(())
    }

    pub(super) async fn permissions(&mut self, id: Value) -> Result<(), RpcError> {
        let state = self.session_for("_hotl/session/permissions")?;
        let plan = lock_config(&state.config).plan;
        let report = permissions_report(
            &state.mode,
            plan,
            &state.handle.rules(),
            &state.handle.session_grants(),
            hotl_tools::net::session_hosts(&state.handle.network_session()),
        );
        reply_ok(&self.writer, id, &report).await;
        Ok(())
    }

    pub(super) async fn forget(&mut self, msg: &Value, id: Value) -> Result<(), RpcError> {
        let state = self.session_for("_hotl/session/permissions/forget")?;
        let target = text_param(msg, "target").ok_or_else(|| {
            invalid("_hotl/session/permissions/forget requires params.target (a pass number, a host, or all)")
        })?;
        let network_session = state.handle.network_session();
        let reply = forget_permissions(
            target,
            &state.handle.session_grants(),
            &hotl_tools::net::session_hosts(&network_session),
            &mut |host: &str| hotl_tools::net::forget_session_host(&network_session, host),
        );
        reply_ok(&self.writer, id, &reply).await;
        Ok(())
    }
}
