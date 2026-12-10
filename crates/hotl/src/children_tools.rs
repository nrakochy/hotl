//! `wait`, `send`, `resume` (0072 D1): the three verbs for a background
//! sub-agent. Each reaches this session's registry through the task-local a
//! turn scopes around the call, so none of them holds session state and none
//! can reach another session's children.
//!
//! A result reaches exactly one reader (D5): `wait` claims it from the
//! registry and, when the inbox was about to carry it, withdraws that
//! notification by key — strictly after it, in channel order.

use futures_util::future::BoxFuture;
use hotl_engine::SessionCmd;
use hotl_tools::children::{Claim, ResumeRefusal, ResumeRequest, SendRefusal};
use hotl_tools::{Permission, Tool, ToolOutcome};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

/// How long `wait` blocks without a `timeout_ms`.
pub(crate) const DEFAULT_WAIT_MS: u64 = 120_000;

fn no_session(verb: &str) -> ToolOutcome {
    ToolOutcome::err(format!(
        "`{verb}` needs a live session with sub-agents, which isn't available in this context."
    ))
}

fn known_line(known: &[String]) -> String {
    match known.is_empty() {
        true => "no sub-agent is known to this session (children do not survive a resumed \
                 session)"
            .to_string(),
        false => format!("known sub-agents: {}", known.join(", ")),
    }
}

fn result_outcome(result: hotl_tools::children::ChildResult) -> ToolOutcome {
    let facts = hotl_tools::OutcomeFacts {
        delegation: Some(Box::new(result.facts)),
        ..Default::default()
    };
    match result.ok {
        true => ToolOutcome::ok(result.text).with_facts(facts),
        false => ToolOutcome::err(result.text).with_facts(facts),
    }
}

/// `wait {child?, timeout_ms?}`: the typed result of a background child.
pub(crate) struct WaitTool {
    notify: Option<tokio::sync::mpsc::WeakSender<SessionCmd>>,
    #[cfg(test)]
    giving_up: Option<Box<dyn Fn() + Send + Sync>>,
}

impl WaitTool {
    pub(crate) fn new(notify: Option<tokio::sync::mpsc::WeakSender<SessionCmd>>) -> Self {
        Self {
            notify,
            #[cfg(test)]
            giving_up: None,
        }
    }

    #[cfg(test)]
    fn giving_up(mut self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        self.giving_up = Some(Box::new(hook));
        self
    }

    async fn unnotify(&self, key: &str) {
        if let Some(tx) = self.notify.as_ref().and_then(|n| n.upgrade()) {
            let _ = tx
                .send(SessionCmd::Unnotify {
                    key: key.to_string(),
                })
                .await;
        }
    }

    async fn run_impl(&self, input: Value, cancel: CancellationToken) -> ToolOutcome {
        let Some(children) = hotl_tools::children::registry() else {
            return no_session("wait");
        };
        let id = input.get("child").and_then(Value::as_str);
        let timeout = std::time::Duration::from_millis(
            input
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_WAIT_MS),
        );
        let mut rx =
            match children.claim(id) {
                // Finished already: the inbox may be about to carry it (D5).
                Claim::Ready(id, result) => {
                    self.unnotify(&id).await;
                    return result_outcome(result);
                }
                Claim::Parked(rx) => rx,
                Claim::Busy => return ToolOutcome::err(
                    "another `wait` is already parked on that sub-agent; one reader per result.",
                ),
                Claim::Closed => {
                    return ToolOutcome::err(format!(
                        "sub-agent {} is closed (stopped, evicted, or the session ended); its \
                     result is gone. `spawn` again if you need the work.",
                        id.unwrap_or("?")
                    ))
                }
                Claim::Unknown(known) => {
                    return ToolOutcome::err(format!(
                        "no sub-agent `{}`; {}.",
                        id.unwrap_or("?"),
                        known_line(&known)
                    ))
                }
                Claim::Nothing(known) => {
                    return ToolOutcome::err(format!(
                        "nothing to wait for: no sub-agent is running and every result has been \
                     read; {}.",
                        known_line(&known)
                    ))
                }
            };
        let gave_up = tokio::select! {
            biased;
            // The turn ended: the wait ends, the child does not (D6).
            _ = cancel.cancelled() => ToolOutcome::err(
                "the wait was cancelled; the sub-agent keeps running and will notify you.",
            ),
            got = tokio::time::timeout(timeout, &mut rx) => match got {
                Ok(Ok(h)) => return self.handed(h).await,
                Ok(Err(_)) => {
                    return ToolOutcome::err(
                        "the sub-agent ended without a result (its session closed).",
                    )
                }
                Err(_) => ToolOutcome::err(format!(
                    "still running after {}s; it will notify you when it finishes, or `wait` \
                     again.",
                    timeout.as_secs()
                )),
            },
        };
        #[cfg(test)]
        if let Some(hook) = &self.giving_up {
            hook();
        }
        rx.close();
        match rx.try_recv() {
            Ok(h) => self.handed(h).await,
            Err(_) => gave_up,
        }
    }

    async fn handed(&self, h: hotl_tools::children::Handoff) -> ToolOutcome {
        // Handed over at publish, after a `Notify` was sent (D5).
        if h.notified {
            self.unnotify(&h.id).await;
        }
        result_outcome(h.result)
    }
}

impl Tool for WaitTool {
    fn name(&self) -> &'static str {
        "wait"
    }
    fn description(&self) -> &str {
        "Block until a background sub-agent finishes and return its typed result (the same \
         text its notification would carry). `wait` blocks your turn — prefer letting the \
         result arrive on its own. Omit `child` to take whichever finished first. Times out \
         after `timeout_ms` (default 120000) with the child still running."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "child": {"type": "string", "description": "The sub-agent id from `spawn`. Omit for the first one to finish."},
                "timeout_ms": {"type": "integer", "description": "How long to block. Default 120000."}
            },
            "additionalProperties": false
        })
    }
    /// Reads a result the human already approved producing (D2).
    fn permission(&self, _input: &Value) -> Permission {
        Permission::None
    }
    fn read_only(&self) -> bool {
        true
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    /// Blocks on another session's turn, not on a subprocess.
    fn awaits_child_session(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, input: Value, cancel: CancellationToken) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(self.run_impl(input, cancel))
    }
}

/// `send {child, text}`: steer a running background child.
pub(crate) struct SendTool;

impl Tool for SendTool {
    fn name(&self) -> &'static str {
        "send"
    }
    fn description(&self) -> &str {
        "Steer a running background sub-agent: the text lands in its context before its \
         next sample, like a user steer. For a finished one use `resume`."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "child": {"type": "string", "description": "The sub-agent id from `spawn`."},
                "text": {"type": "string", "description": "What to tell it."}
            },
            "required": ["child", "text"],
            "additionalProperties": false
        })
    }
    /// The child's own rules bound what it can do with the text (D2).
    fn permission(&self, _input: &Value) -> Permission {
        Permission::None
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, input: Value, _cancel: CancellationToken) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let Some(children) = hotl_tools::children::registry() else {
                return no_session("send");
            };
            let (Some(id), Some(text)) = (
                input.get("child").and_then(Value::as_str),
                input.get("text").and_then(Value::as_str),
            ) else {
                return ToolOutcome::err("`child` and `text` are required.");
            };
            match children.steer(id) {
                Ok(tx) => match tx.send(text.to_string()).await {
                    Ok(()) => ToolOutcome::ok(format!(
                        "sent to sub-agent {id}; it reads this before its next sample."
                    )),
                    Err(_) => ToolOutcome::err(format!("sub-agent {id} is no longer running.")),
                },
                Err(SendRefusal::Parked) => ToolOutcome::err(format!(
                    "sub-agent {id} has finished; use `resume {{child: \"{id}\", text}}` to \
                     continue it."
                )),
                Err(SendRefusal::Closed) => ToolOutcome::err(format!(
                    "sub-agent {id} is closed; `spawn` again if you need the work."
                )),
                Err(SendRefusal::Unknown(known)) => {
                    ToolOutcome::err(format!("no sub-agent `{id}`; {}.", known_line(&known)))
                }
            }
        })
    }
}

/// `resume {child, text, background?}`: continue a finished child with its
/// context intact (D7).
pub(crate) struct ResumeTool {
    notify: Option<tokio::sync::mpsc::WeakSender<SessionCmd>>,
    under_parent_permit: bool,
}

impl ResumeTool {
    pub(crate) fn new(notify: Option<tokio::sync::mpsc::WeakSender<SessionCmd>>) -> Self {
        Self {
            notify,
            under_parent_permit: false,
        }
    }

    pub(crate) fn under_parent_permit(mut self, nested: bool) -> Self {
        self.under_parent_permit = nested;
        self
    }

    async fn run_impl(&self, input: Value, cancel: CancellationToken) -> ToolOutcome {
        let Some(children) = hotl_tools::children::registry() else {
            return no_session("resume");
        };
        let (Some(id), Some(text)) = (
            input.get("child").and_then(Value::as_str),
            input.get("text").and_then(Value::as_str),
        ) else {
            return ToolOutcome::err("`child` and `text` are required.");
        };
        let background = input
            .get("background")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let tx = match children.resume(id) {
            Ok(tx) => tx,
            Err(ResumeRefusal::Running) => {
                return ToolOutcome::err(format!(
                    "sub-agent {id} is still running; use `send {{child: \"{id}\", text}}` \
                     to steer it, or `wait` for it."
                ))
            }
            Err(ResumeRefusal::Closed) => {
                return ToolOutcome::err(format!(
                    "sub-agent {id} is closed (stopped, evicted past `[agents] max_children`, \
                     or the session ended); `spawn` again with `fork: true` if you need its \
                     context."
                ))
            }
            Err(ResumeRefusal::Isolated) => {
                return ToolOutcome::err(format!(
                    "sub-agent {id} ran in its own worktree, which was spent at merge-back; an \
                     isolated child is not resumable. `spawn` again with `fork: true` if you \
                     need its context."
                ))
            }
            Err(ResumeRefusal::Unknown(known)) => {
                return ToolOutcome::err(format!("no sub-agent `{id}`; {}.", known_line(&known)))
            }
        };
        let record = children.record(id);
        let read_only = record.as_ref().is_some_and(|r| r.read_only);
        // D8 holds for a resume too: a background turn that can write would
        // share the tree with a parent that keeps working.
        if background && !read_only {
            return ToolOutcome::err(format!(
                "`background: true` is refused for sub-agent {id}: its tools can edit the \
                 working tree. Resume it in the foreground (drop `background`)."
            ));
        }
        if background {
            if tx
                .send(ResumeRequest {
                    text: text.to_string(),
                    reply: None,
                })
                .await
                .is_err()
            {
                return ToolOutcome::err(format!("sub-agent {id} is no longer reachable."));
            }
            // The child is running again; the band and `/agents` see it.
            let _ = &self.notify;
            return ToolOutcome::ok(format!(
                "Resumed sub-agent {id} in the background. You will be told when it finishes; \
                 `wait {{child: \"{id}\"}}` blocks for its result. Carry on."
            ));
        }
        // A foreground resume of a child that can write serializes against
        // other shared-tree children, as its first run did.
        let _guard = match read_only || self.under_parent_permit {
            true => None,
            false => tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return ToolOutcome::err(format!(
                        "the resume was cancelled before sub-agent {id} started; it is still \
                         parked."
                    ))
                }
                guard = crate::spawn::mutating_child_lock().lock() => Some(guard),
            },
        };
        let (reply, rx) = tokio::sync::oneshot::channel();
        if tx
            .send(ResumeRequest {
                text: text.to_string(),
                reply: Some(reply),
            })
            .await
            .is_err()
        {
            return ToolOutcome::err(format!("sub-agent {id} is no longer reachable."));
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                // The wait ends; the child finishes its turn and parks (D6).
                children.stop(id);
                ToolOutcome::err("the resume was cancelled; the sub-agent was stopped.")
            }
            got = rx => match got {
                Ok(result) => result_outcome(result),
                Err(_) => ToolOutcome::err(format!(
                    "sub-agent {id} ended without a result (its session closed)."
                )),
            },
        }
    }
}

impl Tool for ResumeTool {
    fn name(&self) -> &'static str {
        "resume"
    }
    fn description(&self) -> &str {
        "Continue a finished sub-agent with its context intact: it reads `text` as its next \
         prompt and returns a typed result like `spawn`. Not resumable: isolated children \
         (their worktree is spent), stopped or evicted ones. `background: true` returns at \
         once (read-only children only)."
    }
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "child": {"type": "string", "description": "The sub-agent id from `spawn`."},
                "text": {"type": "string", "description": "Its next prompt."},
                "background": {"type": "boolean", "description": "Return at once; the result arrives as a notification. Default false."}
            },
            "required": ["child", "text"],
            "additionalProperties": false
        })
    }
    /// Asks like `spawn` (D2): new work under the human's eye.
    fn permission(&self, input: &Value) -> Permission {
        let id = input.get("child").and_then(Value::as_str).unwrap_or("?");
        let text = input.get("text").and_then(Value::as_str).unwrap_or("?");
        let short: String = text.chars().take(80).collect();
        let bg = match input.get("background").and_then(Value::as_bool) {
            Some(true) => " (background)",
            _ => "",
        };
        Permission::Ask {
            summary: format!("resume sub-agent {id}: {short}{bg}"),
        }
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn awaits_child_session(&self) -> bool {
        true
    }
    fn run<'a>(&'a self, input: Value, cancel: CancellationToken) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(self.run_impl(input, cancel))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spawn::tests::{reports, test_concurrency, typed_tool, TypedChild};
    use crate::spawn::SpawnTool;
    use hotl_provider::ScriptedProvider;
    use hotl_tools::children::{ChildState, Children, CHILDREN};
    use hotl_types::{Item, SyntheticReason};
    use std::sync::Arc;
    use std::time::Duration;

    type Script = Vec<Result<hotl_provider::StreamEvent, hotl_provider::ProviderError>>;

    struct Fixture {
        reg: Arc<Children>,
        tx: tokio::sync::mpsc::Sender<SessionCmd>,
        rx: tokio::sync::mpsc::Receiver<SessionCmd>,
        spawn: SpawnTool,
        builder: Arc<TypedChild>,
    }

    fn fixture(scripts: Vec<Script>) -> Fixture {
        built(TypedChild::new(scripts))
    }

    fn slow(scripts: Vec<Script>, ms: u64) -> Fixture {
        built(TypedChild::new(scripts).slow(ms))
    }

    fn hanging(scripts: Vec<Script>) -> Fixture {
        built(TypedChild::new(scripts).hanging())
    }

    fn holding_first_sample(scripts: Vec<Script>) -> Fixture {
        built(TypedChild::new(scripts).holding_first_sample())
    }

    fn built(child: TypedChild) -> Fixture {
        let (tx, rx) = tokio::sync::mpsc::channel::<SessionCmd>(16);
        let builder = Arc::new(child);
        let spawn = typed_tool(builder.clone(), tempfile::tempdir().unwrap().keep())
            .with_notify(tx.downgrade())
            .with_prefix_stagger(Duration::ZERO);
        Fixture {
            reg: Arc::new(Children::default()),
            tx,
            rx,
            spawn,
            builder,
        }
    }

    async fn in_session<T>(reg: &Arc<Children>, fut: impl std::future::Future<Output = T>) -> T {
        CHILDREN
            .scope(
                reg.clone(),
                hotl_tools::CURRENT_CALL_ID.scope("call_1".into(), fut),
            )
            .await
    }

    impl Fixture {
        async fn start(&self, background: bool) -> String {
            let out = in_session(
                &self.reg,
                self.spawn.run(
                    json!({"agent_type": "explore", "task": "survey", "background": background}),
                    CancellationToken::new(),
                ),
            )
            .await;
            assert!(!out.is_error, "{}", out.content);
            match background {
                true => out
                    .content
                    .strip_prefix("Started sub-agent ")
                    .and_then(|s| s.split(' ').next())
                    .unwrap()
                    .to_string(),
                false => self.reg.list()[0].id.clone(),
            }
        }
        fn wait(&self) -> WaitTool {
            WaitTool::new(Some(self.tx.downgrade()))
        }
        fn resume(&self) -> ResumeTool {
            ResumeTool::new(Some(self.tx.downgrade()))
        }
        async fn until_done(&self, id: &str) {
            hotl_platform::testing::wait::until(&format!("child {id} to finish"), || {
                matches!(self.reg.record(id).unwrap().state, ChildState::Done { .. })
            })
            .await;
        }
        async fn next_cmd(&mut self) -> Option<SessionCmd> {
            tokio::time::timeout(Duration::from_millis(600), self.rx.recv())
                .await
                .ok()
                .flatten()
        }
    }

    fn done_scripts() -> Vec<Script> {
        vec![
            reports("completed", "found it"),
            ScriptedProvider::text_reply("stopping"),
        ]
    }

    #[hotl_test_macros::test]
    async fn wait_returns_the_typed_result_and_sends_unnotify() {
        let mut f = fixture(done_scripts());
        let id = f.start(true).await;
        f.until_done(&id).await;
        // The inbox got its copy first…
        assert!(
            matches!(f.next_cmd().await, Some(SessionCmd::Notify { key: Some(k), .. }) if k == id)
        );
        let out = in_session(
            &f.reg,
            f.wait().run(json!({"child": id}), CancellationToken::new()),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("\"outcome\": \"completed\""));
        assert!(out.content.contains("typed=\"true\""));
        assert!(
            out.facts.delegation.is_some(),
            "the wait's reader charges the bill"
        );
        // …and the claim withdraws it, strictly after.
        assert!(matches!(f.next_cmd().await, Some(SessionCmd::Unnotify { key }) if key == id));
    }

    #[hotl_test_macros::test]
    async fn wait_parked_before_the_child_finished_gets_it_directly_and_nothing_is_notified() {
        // A child that takes a while, so the wait parks before it finishes.
        let mut f = slow(done_scripts(), 400);
        let id = f.start(true).await;
        let out = in_session(
            &f.reg,
            f.wait().run(
                json!({"child": id, "timeout_ms": 10_000}),
                CancellationToken::new(),
            ),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("found it"));
        // No `Notify` and no `Unnotify`: the result had one reader.
        while let Ok(cmd) = f.rx.try_recv() {
            match cmd {
                SessionCmd::Notify { text, .. } => panic!("notified: {text}"),
                SessionCmd::Unnotify { key } => panic!("unnotified {key}: nothing to withdraw"),
                _ => {}
            }
        }
        assert!(matches!(
            f.reg.record(&id).unwrap().state,
            ChildState::Done { claimed: true, .. }
        ));
    }

    #[hotl_test_macros::test]
    async fn wait_times_out_and_the_child_keeps_running() {
        let f = hanging(vec![ScriptedProvider::tool_call(
            "g1",
            "glob",
            json!({"pattern": "*.rs"}),
        )]);
        let id = f.start(true).await;
        let out = in_session(
            &f.reg,
            f.wait().run(
                json!({"child": id, "timeout_ms": 200}),
                CancellationToken::new(),
            ),
        )
        .await;
        assert!(out.is_error);
        assert!(
            out.content.contains("still running after 0s"),
            "{}",
            out.content
        );
        assert_eq!(f.reg.record(&id).unwrap().state, ChildState::Running);
        // The slot is free for the next wait.
        let out = in_session(
            &f.reg,
            f.wait().run(
                json!({"child": id, "timeout_ms": 100}),
                CancellationToken::new(),
            ),
        )
        .await;
        assert!(out.content.contains("still running"), "{}", out.content);
        f.reg.stop_all();
    }

    fn finished_by_hand(text: &str) -> hotl_tools::children::ChildResult {
        hotl_tools::children::ChildResult {
            text: text.into(),
            ok: true,
            facts: hotl_tools::DelegationFacts::default(),
            secs: 1,
        }
    }

    #[hotl_test_macros::test]
    async fn a_child_that_finishes_as_the_wait_times_out_still_reaches_the_wait() {
        let f = hanging(vec![ScriptedProvider::tool_call(
            "g1",
            "glob",
            json!({"pattern": "*.rs"}),
        )]);
        let id = f.start(true).await;
        let reg = f.reg.clone();
        let child = id.clone();
        let tool = f.wait().giving_up(move || {
            let _ = reg.finish(&child, finished_by_hand("late but here"), 0);
        });
        let out = in_session(
            &f.reg,
            tool.run(
                json!({"child": id, "timeout_ms": 50}),
                CancellationToken::new(),
            ),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("late but here"), "{}", out.content);
        f.reg.stop_all();
    }

    #[hotl_test_macros::test]
    async fn a_child_that_finishes_as_the_wait_is_cancelled_still_reaches_the_wait() {
        let f = hanging(vec![ScriptedProvider::tool_call(
            "g1",
            "glob",
            json!({"pattern": "*.rs"}),
        )]);
        let id = f.start(true).await;
        let reg = f.reg.clone();
        let child = id.clone();
        let tool = f.wait().giving_up(move || {
            let _ = reg.finish(&child, finished_by_hand("late but here"), 0);
        });
        let cancel = CancellationToken::new();
        cancel.cancel();
        let out = in_session(&f.reg, tool.run(json!({"child": id}), cancel)).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("late but here"), "{}", out.content);
        f.reg.stop_all();
    }

    #[hotl_test_macros::test]
    async fn wait_with_no_id_returns_the_first_finished() {
        let f = fixture(done_scripts());
        let id = f.start(true).await;
        f.until_done(&id).await;
        let out = in_session(&f.reg, f.wait().run(json!({}), CancellationToken::new())).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("found it"));
        let out = in_session(&f.reg, f.wait().run(json!({}), CancellationToken::new())).await;
        assert!(out.is_error);
        assert!(
            out.content.contains("nothing to wait for"),
            "{}",
            out.content
        );
        assert!(out.content.contains(&id), "{}", out.content);
    }

    #[hotl_test_macros::test]
    async fn wait_cancel_cancels_the_wait_not_the_child() {
        let f = hanging(vec![ScriptedProvider::tool_call(
            "g1",
            "glob",
            json!({"pattern": "*.rs"}),
        )]);
        let id = f.start(true).await;
        let cancel = CancellationToken::new();
        let waiter = {
            let cancel = cancel.clone();
            let id = id.clone();
            let reg = f.reg.clone();
            let tool = f.wait();
            async move { in_session(&reg, tool.run(json!({"child": id}), cancel)).await }
        };
        let canceller = async {
            hotl_platform::testing::wait::until("the child to sample", || {
                f.builder.requests() >= 1
            })
            .await;
            cancel.cancel();
        };
        let (out, ()) = tokio::join!(waiter, canceller);
        assert!(out.is_error);
        assert!(out.content.contains("keeps running"), "{}", out.content);
        assert_eq!(f.reg.record(&id).unwrap().state, ChildState::Running);
        f.reg.stop_all();
    }

    #[hotl_test_macros::test]
    async fn wait_on_an_unknown_id_names_the_known_ones() {
        let f = fixture(done_scripts());
        let id = f.start(true).await;
        let out = in_session(
            &f.reg,
            f.wait()
                .run(json!({"child": "zzzzzz"}), CancellationToken::new()),
        )
        .await;
        assert!(out.is_error);
        assert!(
            out.content.contains("no sub-agent `zzzzzz`"),
            "{}",
            out.content
        );
        assert!(out.content.contains(&id), "{}", out.content);
        f.reg.stop_all();
        let out = in_session(
            &Arc::new(Children::default()),
            f.wait()
                .run(json!({"child": "a"}), CancellationToken::new()),
        )
        .await;
        assert!(
            out.content.contains("do not survive a resumed session"),
            "{}",
            out.content
        );
    }

    /// The steer lands in the child's next sample as an `Item::User` tagged
    /// `Steer`, like a human's.
    #[hotl_test_macros::test]
    async fn send_steers_a_running_child() {
        let f = slow(
            vec![
                ScriptedProvider::tool_call("g1", "glob", json!({"pattern": "*.rs"})),
                reports("completed", "steered"),
            ],
            300,
        );
        let id = f.start(true).await;
        hotl_platform::testing::wait::until("the child to start its first sample", || {
            f.builder.samples_started() >= 1
        })
        .await;
        let out = in_session(
            &f.reg,
            SendTool.run(
                json!({"child": id, "text": "also check the docs"}),
                CancellationToken::new(),
            ),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        f.until_done(&id).await;
        let requests = f.builder.requests_seen();
        let second = &requests[1];
        let steered = second.items.iter().any(|i| {
            matches!(
                i.as_ref(),
                Item::User { text, synthetic: Some(SyntheticReason::Steer), .. }
                    if text == "also check the docs"
            )
        });
        assert!(steered, "the child's second request carries the steer");
    }

    #[hotl_test_macros::test]
    async fn send_to_a_parked_child_says_resume() {
        let f = fixture(done_scripts());
        let id = f.start(true).await;
        f.until_done(&id).await;
        let out = in_session(
            &f.reg,
            SendTool.run(
                json!({"child": id, "text": "more"}),
                CancellationToken::new(),
            ),
        )
        .await;
        assert!(out.is_error);
        assert!(out.content.contains("use `resume"), "{}", out.content);
        let out = in_session(
            &f.reg,
            SendTool.run(
                json!({"child": "nope00", "text": "x"}),
                CancellationToken::new(),
            ),
        )
        .await;
        assert!(
            out.content.contains("no sub-agent `nope00`"),
            "{}",
            out.content
        );
    }

    /// The child's second request body holds its first turn: no replay, the
    /// same actor.
    #[hotl_test_macros::test]
    async fn resume_continues_a_parked_child_with_its_context() {
        let f = fixture(vec![
            reports("completed", "first answer"),
            reports("completed", "second answer"),
        ]);
        let id = f.start(true).await;
        f.until_done(&id).await;
        let out = in_session(
            &f.reg,
            f.resume().run(
                json!({"child": id, "text": "now the follow-up"}),
                CancellationToken::new(),
            ),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("second answer"), "{}", out.content);
        assert!(out.facts.delegation.is_some());
        let requests = f.builder.requests_seen();
        let second = requests.last().unwrap();
        let texts: Vec<String> = second
            .items
            .iter()
            .filter_map(|i| match i.as_ref() {
                Item::User { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|t| t.contains("survey")), "{texts:?}");
        assert!(texts.iter().any(|t| t == "now the follow-up"), "{texts:?}");
        assert!(matches!(
            f.reg.record(&id).unwrap().state,
            ChildState::Done { claimed: true, .. }
        ));
    }

    #[hotl_test_macros::test]
    async fn resume_background_true_returns_at_once_and_notifies() {
        let mut f = fixture(vec![
            reports("completed", "first answer"),
            reports("completed", "second answer"),
        ]);
        let id = f.start(true).await;
        f.until_done(&id).await;
        assert!(matches!(
            f.next_cmd().await,
            Some(SessionCmd::Notify { .. })
        ));
        let out = in_session(
            &f.reg,
            f.resume().run(
                json!({"child": id, "text": "again", "background": true}),
                CancellationToken::new(),
            ),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.starts_with("Resumed sub-agent"),
            "{}",
            out.content
        );
        let cmd = tokio::time::timeout(Duration::from_secs(10), f.rx.recv())
            .await
            .unwrap()
            .unwrap();
        let SessionCmd::Notify { text, key, .. } = cmd else {
            panic!()
        };
        assert_eq!(key.as_deref(), Some(id.as_str()));
        assert!(text.contains("second answer"), "{text}");
    }

    #[hotl_test_macros::test]
    async fn resume_of_a_closed_child_is_refused_and_a_running_one_says_send() {
        let f = hanging(vec![ScriptedProvider::tool_call(
            "g1",
            "glob",
            json!({"pattern": "*.rs"}),
        )]);
        let id = f.start(true).await;
        let out = in_session(
            &f.reg,
            f.resume()
                .run(json!({"child": id, "text": "x"}), CancellationToken::new()),
        )
        .await;
        assert!(
            out.content.contains("still running; use `send"),
            "{}",
            out.content
        );
        f.reg.stop(&id);
        let out = in_session(
            &f.reg,
            f.resume()
                .run(json!({"child": id, "text": "x"}), CancellationToken::new()),
        )
        .await;
        assert!(out.content.contains("is closed"), "{}", out.content);
        assert!(out.content.contains("`fork: true`"), "{}", out.content);
    }

    #[test]
    fn resume_asks_like_spawn_and_wait_and_send_do_not() {
        let r = ResumeTool::new(None);
        let p = r.permission(&json!({"child": "abc123", "text": "x".repeat(100)}));
        let Permission::Ask { summary } = p else {
            panic!()
        };
        assert!(summary.starts_with("resume sub-agent abc123: xxxx"));
        assert_eq!(summary.len(), "resume sub-agent abc123: ".len() + 80);
        let Permission::Ask { summary } =
            r.permission(&json!({"child": "abc123", "text": "x", "background": true}))
        else {
            panic!()
        };
        assert!(summary.ends_with(" (background)"));
        assert!(matches!(
            WaitTool::new(None).permission(&json!({})),
            Permission::None
        ));
        assert!(matches!(SendTool.permission(&json!({})), Permission::None));
    }

    #[test]
    fn wait_and_resume_draw_no_subproc_permit() {
        assert!(WaitTool::new(None).awaits_child_session());
        assert!(ResumeTool::new(None).awaits_child_session());
        assert!(!SendTool.awaits_child_session());
        let _ = test_concurrency();
    }

    #[hotl_test_macros::test]
    async fn the_verbs_need_a_session() {
        for out in [
            WaitTool::new(None)
                .run(json!({}), CancellationToken::new())
                .await,
            SendTool
                .run(json!({"child": "a", "text": "b"}), CancellationToken::new())
                .await,
            ResumeTool::new(None)
                .run(json!({"child": "a", "text": "b"}), CancellationToken::new())
                .await,
        ] {
            assert!(out.is_error);
            assert!(
                out.content.contains("needs a live session"),
                "{}",
                out.content
            );
        }
    }

    #[hotl_test_macros::test]
    async fn a_resumed_child_reports_its_own_turn_not_the_cancelled_one() {
        let f = holding_first_sample(vec![
            reports("completed", "second answer"),
            ScriptedProvider::text_reply("stopping"),
        ]);
        let cancel = CancellationToken::new();
        let stopper = cancel.clone();
        let builder = f.builder.clone();
        tokio::spawn(async move {
            hotl_platform::testing::wait::until("the child to start its first sample", || {
                builder.samples_started() >= 1
            })
            .await;
            stopper.cancel();
        });
        let first = tokio::time::timeout(
            Duration::from_secs(10),
            in_session(
                &f.reg,
                f.spawn
                    .run(json!({"agent_type": "explore", "task": "survey"}), cancel),
            ),
        )
        .await
        .expect("the cancelled spawn returns");
        assert!(first.is_error, "{}", first.content);
        let id = f.reg.list()[0].id.clone();
        let out = tokio::time::timeout(
            Duration::from_secs(10),
            in_session(
                &f.reg,
                f.resume().run(
                    json!({"child": id, "text": "now the follow-up"}),
                    CancellationToken::new(),
                ),
            ),
        )
        .await
        .expect("the resume returns");
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("second answer"), "{}", out.content);
    }

    #[hotl_test_macros::test]
    async fn a_child_can_resume_its_own_mutating_child_at_depth_two() {
        let builder = Arc::new(TypedChild::new(vec![
            reports("completed", "first answer"),
            reports("completed", "second answer"),
        ]));
        let spawn = typed_tool(builder, tempfile::tempdir().unwrap().keep())
            .with_prefix_stagger(Duration::ZERO)
            .under_parent_permit(true);
        let reg = Arc::new(Children::default());
        let _parent_holds_the_tree = crate::spawn::mutating_child_lock().lock().await;
        let out = tokio::time::timeout(Duration::from_secs(5), async {
            let first = in_session(
                &reg,
                spawn.run(
                    json!({"agent_type": "general-purpose", "task": "edit"}),
                    CancellationToken::new(),
                ),
            )
            .await;
            assert!(!first.is_error, "{}", first.content);
            let id = reg.list()[0].id.clone();
            in_session(
                &reg,
                ResumeTool::new(None).under_parent_permit(true).run(
                    json!({"child": id, "text": "again"}),
                    CancellationToken::new(),
                ),
            )
            .await
        })
        .await
        .expect("a nested resume must not wait on the lock its parent holds");
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("second answer"), "{}", out.content);
    }

    #[hotl_test_macros::test]
    async fn a_resume_waiting_for_the_tree_lock_stops_when_its_turn_is_cancelled() {
        let builder = Arc::new(TypedChild::new(vec![
            reports("completed", "first answer"),
            reports("completed", "second answer"),
        ]));
        let spawn = typed_tool(builder, tempfile::tempdir().unwrap().keep())
            .with_prefix_stagger(Duration::ZERO);
        let reg = Arc::new(Children::default());
        let first = in_session(
            &reg,
            spawn.run(
                json!({"agent_type": "general-purpose", "task": "edit"}),
                CancellationToken::new(),
            ),
        )
        .await;
        assert!(!first.is_error, "{}", first.content);
        let id = reg.list()[0].id.clone();
        let _other_child_holds_the_tree = crate::spawn::mutating_child_lock().lock().await;
        let cancel = CancellationToken::new();
        let stopper = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            stopper.cancel();
        });
        let out = tokio::time::timeout(
            Duration::from_secs(5),
            in_session(
                &reg,
                ResumeTool::new(None).run(json!({"child": id, "text": "again"}), cancel),
            ),
        )
        .await
        .expect("a cancelled resume stops waiting for the lock");
        assert!(out.is_error);
        assert!(out.content.contains("still parked"), "{}", out.content);
        assert!(matches!(
            reg.record(&id).unwrap().state,
            ChildState::Done { .. }
        ));
    }
}
