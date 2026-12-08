use super::*;

impl Connection {
    pub(super) async fn initialize(&mut self, msg: &Value, id: Value) -> Result<(), RpcError> {
        let request: InitializeRequest = params(msg).unwrap_or_default();
        self.client_caps = client_caps_of(&request);
        reply_ok(
            &self.writer,
            id,
            &initialize_response(&self.info, self.client_caps),
        )
        .await;
        Ok(())
    }

    pub(super) async fn authenticate(&mut self, msg: &Value, id: Value) -> Result<(), RpcError> {
        let request: AuthenticateRequest = params(msg).unwrap_or_default();
        match request.method_id.as_deref() {
            Some(AUTH_METHOD_KEY) => {
                if let Some(hook) = self.reload.as_mut() {
                    let (new_factory, new_info, _) = hook().await.map_err(internal)?;
                    self.factory = new_factory;
                    self.info = new_info;
                }
                if !key_available(&self.info) {
                    return Err(ErrorObject::new(codes::AUTH_REQUIRED, NO_KEY_MESSAGE));
                }
                reply_ok(&self.writer, id, &json!({})).await;
                Ok(())
            }
            Some(AUTH_METHOD_SETUP) => Err(invalid(
                "hotl-setup is a terminal method — run `hotl setup` instead of sending authenticate",
            )),
            Some(other) => Err(invalid(format!(
                "unknown authentication method `{other}`"
            ))),
            None => Err(invalid("authenticate requires params.methodId")),
        }
    }

    pub(super) async fn open(
        &mut self,
        method: &str,
        msg: &Value,
        id: Value,
    ) -> Result<(), RpcError> {
        if !key_available(&self.info) {
            return Err(ErrorObject::new(codes::AUTH_REQUIRED, NO_KEY_MESSAGE));
        }
        let Opening {
            mut spec,
            kind,
            client_id,
            cwd,
            mcp,
            replay_turns,
        } = parse_open(method, msg).map_err(invalid)?;
        if let Some(dir) = self.info.sessions_dir.clone() {
            let target = match &mut spec {
                SessionSpec::Load { session_id, .. } | SessionSpec::Fork { session_id, .. } => {
                    Some(session_id)
                }
                SessionSpec::New { .. } => None,
            };
            if let Some(session_id) = target {
                let asked = session_id.clone();
                let resolved = tokio::task::spawn_blocking(move || {
                    stored_session(&dir, &asked)
                        .then(|| hotl_store::newest_continuation(&dir, &asked))
                })
                .await
                .ok()
                .flatten();
                *session_id = resolved
                    .ok_or_else(|| not_found(format!("no stored session `{session_id}`")))?;
            }
        }
        let mut open = open_off_thread(&mut self.factory, spec)
            .await
            .map_err(internal)?;
        let writer = &self.writer;
        let info = &self.info;
        let client_caps = self.client_caps;
        let history = std::mem::take(&mut open.history);
        let mode = open.mode.clone();
        let todos = open.todos.clone();
        let title = open.name.clone().or_else(|| open.title.clone());
        let mut extras = crate::acp_map::open_extras(&open, &info.model);
        let mcp_warnings = std::mem::take(&mut open.mcp_warnings);
        if !client_caps.notices {
            extras.warnings.extend(mcp_warnings.iter().cloned());
        }
        let sid = match (&kind, client_id) {
            (OpenKind::Load | OpenKind::Resume, Some(client_id)) => client_id,
            _ => open.session_id.clone(),
        };
        install_session(
            open,
            sid.clone(),
            cwd,
            true,
            writer,
            &mut self.session,
            &self.parked,
            &info.model,
            &info.fallback_models,
            client_caps,
            info.context_window,
        )
        .await;
        let session = &mut self.session;
        if let Some(state) = session.as_mut() {
            state.mcp = mcp;
        }
        let context_tokens = match session.as_ref() {
            Some(state) => state
                .handle
                .context_breakdown()
                .await
                .map(|b| b.rows.iter().map(|r| r.tokens).sum::<u64>()),
            None => None,
        };
        extras.context_tokens = context_tokens;
        if kind == OpenKind::Load {
            replay(writer, &sid, &history, client_caps.ext).await;
        }
        if let Some(turns) = replay_turns.filter(|_| client_caps.ext) {
            for frame in crate::acp_map::replay_frames(&history, turns) {
                notify_ext(writer, &sid, frame).await;
            }
        }
        let meta = client_caps.ext.then(|| {
            let mut m = serde_json::Map::new();
            m.insert(META_OPEN.into(), to_json(&extras));
            m
        });
        let modes = Some(crate::acp_map::session_modes(&mode));
        let config_options = session
            .as_ref()
            .map(|state| crate::acp_map::config_options(&lock_config(&state.config)));
        let result = match kind {
            OpenKind::New | OpenKind::Fork => to_json(&NewSessionResponse {
                session_id: sid.clone(),
                modes,
                config_options,
                meta,
            }),
            OpenKind::Load => to_json(&LoadSessionResponse {
                modes,
                config_options,
                meta,
            }),
            OpenKind::Resume => to_json(&ResumeSessionResponse {
                modes,
                config_options,
                meta,
            }),
        };
        reply_ok(writer, id, &result).await;
        if let Some(state) = session.as_mut() {
            state.release_drain();
        }
        if client_caps.notices {
            for warning in mcp_warnings {
                send_update(
                    writer,
                    &sid,
                    SessionUpdate::Notice(Notice {
                        severity: NoticeSeverity::Warning,
                        title: warning,
                        description: None,
                        meta: None,
                    }),
                )
                .await;
            }
        }
        let commands = info
            .skills
            .iter()
            .map(|s| (s.name.as_str(), s.description.as_str()))
            .chain(
                info.workflows
                    .iter()
                    .map(|w| (w.name.as_str(), w.description.as_str())),
            );
        send_update(
            writer,
            &sid,
            SessionUpdate::AvailableCommandsUpdate(crate::acp_map::available_commands(commands)),
        )
        .await;
        if !todos.is_empty() {
            send_update(
                writer,
                &sid,
                SessionUpdate::Plan(crate::acp_map::plan_of(&todos)),
            )
            .await;
        }
        if let Some(used) = context_tokens {
            send_update(
                writer,
                &sid,
                SessionUpdate::UsageUpdate(UsageUpdate {
                    used,
                    size: info.context_window,
                    cost: None,
                }),
            )
            .await;
        }
        if let Some(title) = title {
            send_update(
                writer,
                &sid,
                SessionUpdate::SessionInfoUpdate(SessionInfoUpdate {
                    title: Some(title),
                    updated_at: None,
                    meta: None,
                }),
            )
            .await;
        }
        if matches!(kind, OpenKind::Load | OpenKind::Resume) {
            if let Some(state) = session.as_ref() {
                state.handle.continue_turn().await;
            }
        }
        Ok(())
    }

    pub(super) async fn list(&mut self, msg: &Value, id: Value) -> Result<(), RpcError> {
        let request: ListSessionsRequest = match msg.get("params") {
            None | Some(Value::Null) => ListSessionsRequest::default(),
            Some(_) => {
                params(msg).map_err(|e| invalid(format!("invalid session/list params: {e}")))?
            }
        };
        let dir = self.info.sessions_dir.clone();
        let ext = self.client_caps.ext;
        let list = tokio::task::spawn_blocking(move || {
            let live = if ext {
                crate::run_status::read_live()
            } else {
                Vec::new()
            };
            list_sessions(dir.as_deref(), &request, ext, &live)
        })
        .await
        .unwrap_or_else(|e| Err(format!("session/list failed: {e}")))
        .map_err(invalid)?;
        reply_ok(&self.writer, id, &list).await;
        Ok(())
    }

    pub(super) async fn close_session(&mut self, msg: &Value, id: Value) -> Result<(), RpcError> {
        let request: CloseSessionRequest =
            params(msg).map_err(|_| invalid("session/close requires params.sessionId"))?;
        if self
            .session
            .as_ref()
            .is_some_and(|s| s.id == request.session_id)
        {
            let retired = retire_session(&self.writer, &mut self.session, &self.parked).await;
            finish_later(&mut self.ending, retired);
        }
        reply_ok(&self.writer, id, &json!({})).await;
        Ok(())
    }

    pub(super) async fn prompt(&mut self, msg: &Value, id: Value) -> Result<(), RpcError> {
        let writer = &self.writer;
        let state = self.session()?;
        let request: PromptRequest = params(msg).map_err(|e| {
            invalid(format!(
                "session/prompt requires params.prompt, a list of content blocks: {e}"
            ))
        })?;
        if request.session_id.as_ref().is_some_and(|s| *s != state.id) {
            return Err(not_found(format!(
                "unknown session `{}`",
                request.session_id.unwrap_or_default()
            )));
        }
        let (text, images) = crate::acp_map::prompt_from_blocks(&request.prompt)
            .map_err(|e| invalid(format!("session/prompt: {e}")))?;
        let schema = output_schema(request.meta.as_ref()).map_err(|e| {
            invalid(format!(
                "session/prompt: _meta[\"{META_OUTPUT_SCHEMA}\"] is not a valid JSON Schema: {e}"
            ))
        })?;
        let text = match &schema {
            Some((schema, _)) => format!(
                "{text}\n\n{}",
                hotl_workflow::structured::contract_text(schema)
            ),
            None => text,
        };
        let tag = {
            let mut book = lock_prompts(&state.book);
            book.next_tag += 1;
            let tag = book.next_tag;
            book.ids.insert(tag, id);
            if let Some((schema, validator)) = schema {
                book.schemas.insert(
                    tag,
                    SchemaAsk {
                        schema: Arc::new(schema),
                        validator,
                        retries: 0,
                        usage: hotl_types::TokenUsage::default(),
                    },
                );
            }
            tag
        };
        match state
            .handle
            .prompt_answering_or_refused(tag, text, images)
            .await
        {
            Ok(refused) => {
                tokio::spawn(answer_refused(writer, state.book.clone(), tag, refused));
            }
            Err(_) => {
                let id = {
                    let mut book = lock_prompts(&state.book);
                    book.schemas.remove(&tag);
                    book.ids.remove(&tag)
                };
                if let Some(id) = id {
                    reply_err(writer, id, codes::INTERNAL, SESSION_GONE).await;
                }
            }
        }
        Ok(())
    }

    pub(super) async fn cancel(&mut self, msg: &Value, id: Value) -> Result<(), RpcError> {
        let request: CancelNotification = params(msg).unwrap_or_default();
        'cancel: {
            let Some(state) = self.session.as_ref() else {
                break 'cancel;
            };
            if request.session_id.is_some_and(|s| s != state.id) {
                break 'cancel;
            }
            {
                let mut book = lock_prompts(&state.book);
                let running = book.current.clone();
                book.cancelled.extend(running);
            }
            state.handle.interrupt();
            let dropped = state.handle.drop_queued();
            for (_, slot) in self.parked.drain() {
                slot.settle();
            }
            tokio::spawn(answer_dropped(&self.writer, state.book.clone(), dropped));
        }
        if msg.get("id").is_some() {
            reply_ok(&self.writer, id, &Value::Null).await;
        }
        Ok(())
    }

    pub(super) async fn set_mode(&mut self, msg: &Value, id: Value) -> Result<(), RpcError> {
        let state = self.session.as_mut().ok_or_else(no_session)?;
        let request: SetSessionModeRequest = params(msg).unwrap_or(SetSessionModeRequest {
            session_id: None,
            mode_id: None,
        });
        let raw = request.mode_id.ok_or_else(|| {
            invalid("session/set_mode requires params.modeId (ask | dontask | bypass)")
        })?;
        let mode = hotl_tools::rules::PermissionMode::from_str(&raw)
            .ok_or_else(|| invalid(format!("unknown mode `{raw}` — use ask, dontask or bypass")))?;
        let effective = hotl_tools::rules::enforced_mode(mode);
        state.handle.set_mode(mode).await;
        state.mode = effective.as_str().into();
        let session_id = state.id.clone();
        reply_ok(&self.writer, id, &json!({})).await;
        send_update(
            &self.writer,
            &session_id,
            SessionUpdate::CurrentModeUpdate(CurrentModeUpdate {
                current_mode_id: effective.as_str().into(),
            }),
        )
        .await;
        Ok(())
    }

    pub(super) async fn set_config_option(
        &mut self,
        msg: &Value,
        id: Value,
    ) -> Result<(), RpcError> {
        let state = self.session()?;
        let request: SetSessionConfigOptionRequest =
            params(msg).unwrap_or(SetSessionConfigOptionRequest {
                config_id: None,
                value: None,
            });
        let (Some(config_id), Some(value)) = (request.config_id, request.value) else {
            return Err(invalid(
                "session/set_config_option requires params.configId and params.value",
            ));
        };
        let mut model_meta = None;
        match config_id.as_str() {
            "model" => {
                let raw = value.as_str().ok_or_else(|| {
                    invalid("the model option takes a string (provider/model, or default)")
                })?;
                let resolver =
                    self.info.model_resolver.as_ref().ok_or_else(|| {
                        internal("the model option cannot change on this connection")
                    })?;
                let (switch, warnings) = resolver(raw).map_err(invalid)?;
                let spec = switch.spec.clone();
                let applied = state
                    .handle
                    .set_model(switch)
                    .await
                    .map_err(|e| invalid(e.to_string()))?;
                if applied {
                    lock_config(&state.config).model = spec.clone();
                }
                model_meta = Some(ModelAck {
                    ok: true,
                    model: spec,
                    applied,
                    warnings,
                });
            }
            "effort" => {
                let effort = match value.as_str().map(str::trim) {
                    Some("" | "default" | "unset" | "none") => None,
                    Some(other) => Some(other.parse::<hotl_provider::Effort>().map_err(|_| {
                        invalid(
                            "the effort option takes low | medium | high | xhigh | max | default",
                        )
                    })?),
                    None => return Err(invalid("the effort option takes a string")),
                };
                state.handle.set_effort(effort).await;
                lock_config(&state.config).effort =
                    effort.map_or_else(|| "default".to_string(), |e| e.as_str().to_string());
            }
            "plan" => {
                let plan = value
                    .as_bool()
                    .ok_or_else(|| invalid("the plan option takes a boolean"))?;
                state.handle.set_plan(plan).await;
                lock_config(&state.config).plan = plan;
            }
            other => {
                return Err(invalid(format!(
                    "unknown config option `{other}` — use model, effort or plan"
                )));
            }
        }
        let session_id = state.id.clone();
        let config_options = crate::acp_map::config_options(&lock_config(&state.config));
        let model_change = model_meta.is_some();
        let meta = model_meta.filter(|_| self.client_caps.ext).map(|ack| {
            let mut m = serde_json::Map::new();
            m.insert(META_MODEL.into(), to_json(&ack));
            m
        });
        reply_ok(
            &self.writer,
            id,
            &SetSessionConfigOptionResponse {
                config_options: config_options.clone(),
                meta,
            },
        )
        .await;
        if !model_change {
            send_update(
                &self.writer,
                &session_id,
                SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate {
                    config_options,
                    meta: None,
                }),
            )
            .await;
        }
        Ok(())
    }
}
