use super::*;

pub(super) struct SessionState {
    pub(super) id: String,
    /// The durable id this session's log carries — what a resume (and so
    /// `_hotl/session/reload_config`) has to name.
    pub(super) store_id: String,
    pub(super) cwd: std::path::PathBuf,
    pub(super) mcp: Vec<hotl_mcp::config::ServerConfig>,
    pub(super) handle: Arc<SessionHandle>,
    pub(super) config: SharedConfig,
    pub(super) caps: SharedCaps,
    pub(super) mode: String,
    pub(super) drain: tokio::task::JoinHandle<()>,
    pub(super) go: Option<oneshot::Sender<()>>,
    pub(super) book: PendingPrompt,
    /// The worktree lock (0065 T7): unlocked when this state drops — a
    /// replaced session, a closed connection, a clean quit.
    pub(super) _lease: Option<hotl_store::worktree::Leased>,
}

impl SessionState {
    pub(super) fn release_drain(&mut self) {
        if let Some(go) = self.go.take() {
            let _ = go.send(());
        }
    }

    pub(super) async fn finish(self, grace: std::time::Duration) {
        let SessionState { handle, _lease, .. } = self;
        if let Ok(handle) = Arc::try_unwrap(handle) {
            handle.finish(grace).await;
        }
        drop(_lease);
    }
}

pub(super) fn finish_later(
    ending: &mut Vec<tokio::task::JoinHandle<()>>,
    retired: Option<SessionState>,
) {
    ending.retain(|task| !task.is_finished());
    if let Some(state) = retired {
        ending.push(tokio::spawn(
            state.finish(hotl_engine::hooks::NOTIFICATION_TIMEOUT),
        ));
    }
}

pub(super) async fn open_off_thread(
    factory: &mut SessionFactory,
    spec: SessionSpec,
) -> Result<SessionOpen, String> {
    let mut taken: SessionFactory = std::mem::replace(
        factory,
        Box::new(|_| Err("sessions cannot be opened after an earlier open failed".into())),
    );
    let (taken, open) = tokio::task::spawn_blocking(move || {
        let open = taken(spec);
        (taken, open)
    })
    .await
    .map_err(|e| format!("the session could not be opened: {e}"))?;
    *factory = taken;
    open
}

pub(super) async fn retire_session(
    writer: &Writer,
    session: &mut Option<SessionState>,
    parked: &ParkedMap,
) -> Option<SessionState> {
    let mut old = session.take()?;
    old.handle.interrupt();
    old.drain.abort();
    let _ = (&mut old.drain).await;
    writer.reinitialized();
    drop(parked.drain());
    let outstanding: Vec<Value> = {
        let mut book = lock_prompts(&old.book);
        let mut ids: Vec<(u64, Value)> = std::mem::take(&mut book.ids).into_iter().collect();
        ids.sort_by_key(|(tag, _)| *tag);
        book.current.clear();
        book.cancelled.clear();
        book.schemas.clear();
        ids.into_iter().map(|(_, id)| id).collect()
    };
    for id in outstanding {
        reply_cancelled(writer, id).await;
    }
    Some(old)
}

pub(super) fn lock_config(
    config: &SharedConfig,
) -> std::sync::MutexGuard<'_, crate::acp_map::ConfigState> {
    config
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Connection {
    /// Make `open` the connection's session, retiring whatever was there.
    ///
    /// Replacing a session: interrupt its in-flight turn (its events are about to
    /// stop rendering anywhere — it must not keep running tools invisibly in the
    /// shared cwd), stop its drain task, and drop its parked state — a dropped ask
    /// sender reads as a deny to the old engine, and a stale prompt id must never
    /// be answered with the new session's first TurnDone.
    ///
    /// Shared by `session/new`, `session/load` and `_hotl/session/reload_config` so the
    /// three can never drift on what "retire the old session" means.
    pub(super) async fn install_session(
        &mut self,
        open: SessionOpen,
        id: String,
        cwd: std::path::PathBuf,
        hold_drain: bool,
    ) {
        retire_session(&self.writer, &mut self.session, &self.parked).await;
        let model = &self.info.model;
        let config = Arc::new(std::sync::Mutex::new(crate::acp_map::ConfigState {
            model: open.model.clone().unwrap_or_else(|| model.to_string()),
            plan: open.plan,
            effort: crate::acp_map::effort_wire(&open),
            models: std::iter::once(model.to_string())
                .chain(self.info.fallback_models.iter().cloned())
                .collect(),
            ext: self.client_caps.ext,
            context_window: self.info.context_window,
        }));
        let lease = open.lease;
        let mode = open.mode;
        let mut state = self.start_session(
            open.handle,
            config,
            crate::acp_map::ToolCalls::rooted(
                open.worktree
                    .as_ref()
                    .map_or_else(|| cwd.clone(), |(path, _)| path.into()),
            ),
            id,
            open.session_id,
            None,
        );
        state._lease = lease;
        state.mode = mode;
        state.cwd = cwd;
        if !hold_drain {
            state.release_drain();
        }
        self.session = Some(state);
    }

    pub(super) fn start_session(
        &self,
        mut handle: SessionHandle,
        config: SharedConfig,
        calls: crate::acp_map::ToolCalls,
        id: String,
        store_id: String,
        signal: Option<RunSignal>,
    ) -> SessionState {
        let writer = self.writer.clone();
        let parked = self.parked.clone();
        let model = self.info.model.clone();
        let caps = self.client_caps;
        let events = std::mem::replace(&mut handle.events, mpsc::channel(1).1);
        let prices = handle.prices();
        let handle = Arc::new(handle);
        let sid = id.clone();
        let drain_config = Arc::clone(&config);
        let link = EngineLink {
            meter: handle.meter(),
            engine: Arc::downgrade(&handle),
        };
        let book = PendingPrompt::default();
        let pending_prompt = book.clone();
        let caps: SharedCaps = Arc::new(std::sync::Mutex::new(caps));
        let drain_caps = Arc::clone(&caps);
        let (go, held) = oneshot::channel::<()>();
        let drain = tokio::spawn(async move {
            if held.await.is_ok() {
                Drain {
                    writer,
                    parked,
                    pending_prompt,
                    session_id: sid,
                    model,
                    prices,
                    config: drain_config,
                    link,
                    shared_caps: drain_caps,
                    calls,
                    signal,
                }
                .run(events)
                .await;
            }
        });
        SessionState {
            id,
            store_id,
            cwd: std::path::PathBuf::new(),
            mcp: Vec::new(),
            handle,
            config,
            caps,
            mode: String::new(),
            drain,
            go: Some(go),
            book,
            _lease: None,
        }
    }
}
