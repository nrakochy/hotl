//! Lane 2 — the Claude-compatible shell-hook adapter (M5, tier-1 gap #7).
//!
//! `hookEventName` carries Claude's own camelCase event-name values (Claude
//! ecosystem compat) alongside hotl's original lowercase `event` key
//! (back-compat for already-shipped `pre_tool`/`post_tool` hooks that read
//! `event`) — every envelope carries both.
//! Decision (hook stdout → us):
//!   pre_tool:      {"decision":"continue"}
//!                | {"decision":"deny","message":"why"}
//!                | {"decision":"rewrite","input":{...}}
//!   post_tool:     {"result":"replacement"}   (absent/empty ⇒ unchanged)
//!   user_prompt:   {"hookSpecificOutput":{"additionalContext":"..."}} — the
//!                  Claude schema shape verbatim (12 §Q3), so a
//!                  `~/.claude/settings.json`-style `additionalContext` hook
//!                  ports unmodified.
//!   notification:  (ignored — fire-and-forget)
//!   stop:          {"decision":"block","reason":"why"} | {"decision":"allow"} (default)
//!   session_end:   (ignored — fire-and-forget)
//!
//! Identity env (`HOTL_HOOK_EVENT`) is applied **after** the `[[hook]] env`
//! table, so a hook config cannot spoof the event its own script observes
//! (03 lesson 5).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::sync::Arc;

use futures_util::future::BoxFuture;
use hotl_engine::hooks::{
    cap_payload, join_additional_context, merge_pre_compact, merge_pre_tool, merge_stop,
    CompactInfo, EventMask, Hooks, Matcher, NotificationKind, PreCompactDecision, PreToolDecision,
    StopDecision,
};
use hotl_tools::concurrency::SessionConcurrency;
use hotl_tools::sandbox;
use serde::Deserialize;
use serde_json::{json, Value};

const MAX_STRIKES: u32 = 3;
const HOOK_TIMEOUT_SECS: u64 = 10;
/// A decision is tiny JSON; a hook that floods stdout past this is malformed.
const HOOK_MAX_OUTPUT: usize = 64 * 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct HookSpec {
    event: String,
    command: String,
    /// Exact tool names, comma-separated, or `"*"`/absent for every tool.
    /// Only meaningful for `pre_tool`/`post_tool`; ignored elsewhere.
    #[serde(default)]
    matcher: Option<String>,
    /// Extra env for the command — owner-supplied convenience, layered
    /// *before* identity env so it can never override `HOTL_HOOK_EVENT`.
    #[serde(default)]
    env: HashMap<String, String>,
    #[serde(default)]
    on_failure: Option<String>,
}

const EVENTS: &str =
    "pre_tool, post_tool, user_prompt, notification, stop, session_end, pre_compact, post_compact";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnFailure {
    Deny,
    Allow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookFailure {
    Evicted,
    Exited(Option<i32>),
    TimedOut(std::time::Duration),
    CouldNotStart,
    TooMuchOutput,
}

impl HookFailure {
    fn cause(self) -> String {
        match self {
            HookFailure::Evicted => "was dropped for this session".into(),
            HookFailure::Exited(Some(code)) => format!("exited with code {code}"),
            HookFailure::Exited(None) => "was stopped before it exited".into(),
            HookFailure::TimedOut(limit) => {
                let secs = limit.as_secs();
                let unit = if secs == 1 { "second" } else { "seconds" };
                format!("did not answer within {secs} {unit}")
            }
            HookFailure::CouldNotStart => "could not be started".into(),
            HookFailure::TooMuchOutput => {
                format!("printed more than {} KB", HOOK_MAX_OUTPUT / 1024)
            }
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct HooksFile {
    #[serde(default, rename = "hook")]
    hooks: Vec<HookSpec>,
}

/// Claude's own camelCase event-name values for the `hookEventName` stdin
/// key (Finding 3, Claude-ecosystem compat): a real `~/.claude`-style hook
/// script for the brand-new events (`user_prompt`/`notification`/`stop` —
/// which have no backward-compat constraint of their own) keys on
/// `hookEventName`, not hotl's original lowercase `event`, so it can't parse
/// hotl's envelope without this. `event` is kept in the envelope alongside
/// it (see `Hooks for ShellHooks` below) so an already-shipped
/// `pre_tool`/`post_tool` hook reading `event` is unaffected.
fn claude_event_name(event: &str) -> &'static str {
    match event {
        "pre_tool" => "PreToolUse",
        "post_tool" => "PostToolUse",
        "user_prompt" => "UserPromptSubmit",
        "notification" => "Notification",
        "stop" => "Stop",
        "session_end" => "SessionEnd",
        "pre_compact" => "PreCompact",
        "post_compact" => "PostCompact",
        _ => "Unknown",
    }
}

/// `"*"`, absent, or empty → every tool; otherwise an exact-name comma list.
fn parse_matcher(raw: Option<&str>) -> Matcher {
    match raw.map(str::trim) {
        None | Some("") | Some("*") => Matcher::All,
        Some(s) => Matcher::Names(
            s.split(',')
                .map(|n| n.trim().to_string())
                .filter(|n| !n.is_empty())
                .collect(),
        ),
    }
}

struct ShellHook {
    index: usize,
    command: String,
    env: HashMap<String, String>,
    strikes: AtomicU32,
    on_failure: OnFailure,
    timeout: std::time::Duration,
}

pub(crate) struct ShellHooks {
    pre: Vec<(Matcher, ShellHook)>,
    post: Vec<(Matcher, ShellHook)>,
    prompt: Vec<ShellHook>,
    notification: Vec<ShellHook>,
    stop: Vec<ShellHook>,
    session_end: Vec<ShellHook>,
    pre_compact: Vec<ShellHook>,
    post_compact: Vec<ShellHook>,
    /// The one shared Layer-B budget (`SessionConcurrency`) — every shell
    /// hook process draws a `subproc()` permit here, the same pool
    /// `bash`/`grep` draw from, so a turn firing a dozen matching hooks plus
    /// a `grep` never exceeds the configured concurrent-process width.
    concurrency: SessionConcurrency,
    /// §S1 HookRouter gate (Task 5): the union of events this instance
    /// actually has live hooks for, cached so [`Hooks::event_mask`] is a
    /// single atomic load rather than a scan over every strike counter.
    /// Computed at load time from which event vecs are non-empty, then
    /// narrowed in place by [`ShellHooks::refresh_mask_bit`] whenever a
    /// three-strike eviction silences the last live hook for an event —
    /// the "Arc-swapped on registry change" requirement, minus inventing a
    /// registry: the impl just refreshes its own cheap holder. `Arc`-wrapped
    /// (reviewer finding 1) so [`Hooks::mask_handle`] can hand the engine the
    /// SAME cell this narrows, rather than a copy that goes stale the moment
    /// an eviction lands mid-session.
    mask: Arc<AtomicU8>,
}

fn spec_on_failure(spec: &HookSpec) -> Result<OnFailure, String> {
    let Some(value) = spec.on_failure.as_deref() else {
        return Ok(if spec.event == "pre_tool" {
            OnFailure::Deny
        } else {
            OnFailure::Allow
        });
    };
    if spec.event != "pre_tool" {
        return Err(format!(
            "config.toml [[hook]] on_failure is only read on a pre_tool hook, and this one has \
             event = \"{}\", so hotl did not start.",
            spec.event
        ));
    }
    match value {
        "deny" => Ok(OnFailure::Deny),
        "allow" => Ok(OnFailure::Allow),
        other => Err(format!(
            "config.toml [[hook]] on_failure = \"{other}\" is not deny or allow, so hotl did not start."
        )),
    }
}

pub(crate) fn load_str(
    raw: &str,
    concurrency: SessionConcurrency,
) -> Result<Option<ShellHooks>, String> {
    let parsed: HooksFile = toml::from_str(raw).map_err(|e| {
        format!(
            "config.toml [[hook]] could not be read, so hotl did not start: {}. \
             A guard hook that is not loaded blocks nothing.",
            e.to_string().trim_end()
        )
    })?;
    let mut pre = Vec::new();
    let mut post = Vec::new();
    let mut prompt = Vec::new();
    let mut notification = Vec::new();
    let mut stop = Vec::new();
    let mut session_end = Vec::new();
    let mut pre_compact = Vec::new();
    let mut post_compact = Vec::new();
    for spec in parsed.hooks {
        if !EVENTS.split(", ").any(|e| e == spec.event) {
            return Err(format!(
                "config.toml [[hook]] event = \"{}\" is not an event ({EVENTS}), so hotl did not start.",
                spec.event
            ));
        }
        let on_failure = spec_on_failure(&spec)?;
        let matcher = parse_matcher(spec.matcher.as_deref());
        let index = match spec.event.as_str() {
            "pre_tool" => pre.len(),
            "post_tool" => post.len(),
            "user_prompt" => prompt.len(),
            "notification" => notification.len(),
            "stop" => stop.len(),
            "session_end" => session_end.len(),
            "pre_compact" => pre_compact.len(),
            _ => post_compact.len(),
        };
        let hook = ShellHook {
            index,
            command: spec.command,
            env: spec.env,
            strikes: AtomicU32::new(0),
            on_failure,
            timeout: std::time::Duration::from_secs(HOOK_TIMEOUT_SECS),
        };
        match spec.event.as_str() {
            "pre_tool" => pre.push((matcher, hook)),
            "post_tool" => post.push((matcher, hook)),
            "user_prompt" => prompt.push(hook),
            "notification" => notification.push(hook),
            "stop" => stop.push(hook),
            "session_end" => session_end.push(hook),
            "pre_compact" => pre_compact.push(hook),
            _ => post_compact.push(hook),
        }
    }
    if pre.is_empty()
        && post.is_empty()
        && prompt.is_empty()
        && notification.is_empty()
        && stop.is_empty()
        && session_end.is_empty()
        && pre_compact.is_empty()
        && post_compact.is_empty()
    {
        return Ok(None);
    }
    let mut mask = EventMask::NONE;
    if !pre.is_empty() {
        mask = mask.union(EventMask::PRE_TOOL);
    }
    if !post.is_empty() {
        mask = mask.union(EventMask::POST_TOOL);
    }
    if !prompt.is_empty() {
        mask = mask.union(EventMask::USER_PROMPT);
    }
    if !notification.is_empty() {
        mask = mask.union(EventMask::NOTIFICATION);
    }
    if !stop.is_empty() {
        mask = mask.union(EventMask::STOP);
    }
    if !session_end.is_empty() {
        mask = mask.union(EventMask::SESSION_END);
    }
    if !pre_compact.is_empty() {
        mask = mask.union(EventMask::PRE_COMPACT);
    }
    if !post_compact.is_empty() {
        mask = mask.union(EventMask::POST_COMPACT);
    }
    Ok(Some(ShellHooks {
        pre,
        post,
        prompt,
        notification,
        stop,
        session_end,
        pre_compact,
        post_compact,
        concurrency,
        mask: Arc::new(AtomicU8::new(mask.bits())),
    }))
}

impl ShellHook {
    async fn invoke(
        &self,
        payload: &Value,
        event: &str,
        concurrency: &SessionConcurrency,
    ) -> Result<Value, HookFailure> {
        let failure = match self.run(payload, event, concurrency).await {
            Ok(value) => return Ok(value),
            Err(failure) => failure,
        };
        if self.on_failure == OnFailure::Allow && failure != HookFailure::Evicted {
            self.strike();
        }
        Err(failure)
    }

    async fn run(
        &self,
        payload: &Value,
        event: &str,
        concurrency: &SessionConcurrency,
    ) -> Result<Value, HookFailure> {
        if self.on_failure == OnFailure::Allow
            && self.strikes.load(Ordering::Relaxed) >= MAX_STRIKES
        {
            return Err(HookFailure::Evicted);
        }
        // The runaway-spawn guard: one permit per hook *process*, drawn from
        // the same shared pool bash/grep use — held for this call's whole
        // lifetime, released on drop when the function returns.
        let _permit = concurrency.subproc().await;
        let clock = hotl_types::debug_log::clock();
        let started = sandbox::run_shell(
            &self.command,
            sandbox::ShellReason::Hook,
            sandbox::Approval::by_the_hook_runner(),
            |cmd| {
                for (key, value) in &self.env {
                    cmd.env(key, value);
                }
                // Identity env applied LAST: whatever the hook's own `env` table set
                // for this key is overwritten here — it cannot spoof the real event.
                cmd.env("HOTL_HOOK_EVENT", event);
                cmd.stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null())
                    .kill_on_drop(true);
            },
        )
        .await;
        let Ok(mut child) = started else {
            hotl_types::debug_log::record(hotl_types::debug_log::Kind::Hook, event, || {
                hotl_types::debug_log::Fields {
                    ok: Some(false),
                    detail: Some(format!("hook {}, could not start", self.index)),
                    ..Default::default()
                }
            });
            return Err(HookFailure::CouldNotStart);
        };
        hotl_types::debug_log::spawned("hook", child.id(), || {
            format!("{event} hook {}", self.index)
        });
        // Everything that can block on the child — the stdin write included —
        // runs inside the timeout: a hook that never drains stdin would
        // otherwise park write_all forever once the payload exceeds the OS
        // pipe buffer, wedging the turn with the clock never started. The
        // write and the read overlap so a hook that streams output before
        // finishing stdin can't deadlock the pair of pipes either.
        let stdin = child.stdin.take();
        let mut stdout = child.stdout.take();
        let payload = payload.to_string();
        let out = tokio::time::timeout(self.timeout, async {
            let write = async {
                if let Some(mut stdin) = stdin {
                    use tokio::io::AsyncWriteExt;
                    let _ = stdin.write_all(payload.as_bytes()).await;
                    let _ = stdin.shutdown().await;
                } // dropped here — the hook sees stdin EOF
            };
            let read = async {
                use tokio::io::AsyncReadExt;
                let mut buf = Vec::new();
                if let Some(so) = stdout.as_mut() {
                    let _ = so
                        .take((HOOK_MAX_OUTPUT + 1) as u64)
                        .read_to_end(&mut buf)
                        .await;
                }
                buf
            };
            let ((), buf) = tokio::join!(write, read);
            drop(stdout);
            (child.wait().await, buf)
        })
        .await;
        if let Some(started) = clock {
            let (ok, exit, timed_out) = match &out {
                Err(_) => (false, "none".to_string(), "yes"),
                Ok((Ok(status), buf)) => (
                    status.success() && buf.len() <= HOOK_MAX_OUTPUT,
                    status
                        .code()
                        .map_or_else(|| "none".to_string(), |c| c.to_string()),
                    "no",
                ),
                Ok((Err(_), _)) => (false, "none".to_string(), "no"),
            };
            hotl_types::debug_log::record(hotl_types::debug_log::Kind::Hook, event, || {
                hotl_types::debug_log::Fields {
                    ms: Some(started.elapsed().as_millis() as u64),
                    ok: Some(ok),
                    detail: Some(format!(
                        "hook {}, exit {exit}, timed out {timed_out}",
                        self.index
                    )),
                    ..Default::default()
                }
            });
        }
        match out {
            Err(_) => Err(HookFailure::TimedOut(self.timeout)),
            Ok((_, buf)) if buf.len() > HOOK_MAX_OUTPUT => Err(HookFailure::TooMuchOutput),
            Ok((Err(_), _)) => Err(HookFailure::Exited(None)),
            Ok((Ok(status), _)) if !status.success() => Err(HookFailure::Exited(status.code())),
            Ok((Ok(_), buf)) => Ok(
                serde_json::from_slice(&buf).unwrap_or_else(|_| json!({"decision": "continue"}))
            ),
        }
    }

    fn strike(&self) {
        let n = self.strikes.fetch_add(1, Ordering::Relaxed) + 1;
        if n == MAX_STRIKES {
            hotl_types::debug_log::note("hook.evicted", || {
                format!(
                    "hook {} failed {MAX_STRIKES}× — evicted for this session",
                    self.index
                )
            });
        }
    }

    /// Still under [`MAX_STRIKES`] — the definition of "live" [`refresh_mask_bit`]
    /// scans for.
    fn is_live(&self) -> bool {
        self.strikes.load(Ordering::Relaxed) < MAX_STRIKES
    }
}

impl ShellHooks {
    /// Recompute `bit` from whether any hook in `event`'s list is still
    /// live, and fold the result into the shared mask. Called after every
    /// invocation of that event's hooks (never on the masked-off fast path
    /// this whole mechanism protects) so a three-strike eviction that just
    /// silenced the last live hook for an event narrows the mask the engine
    /// reads (live, via [`Hooks::mask_handle`]) as soon as it happens — an
    /// `O(hooks-for-this-event)` scan over a handful of entries, not a fresh
    /// dyn call reconstructing the whole union from scratch.
    ///
    /// Reviewer finding 2: this MUST be a single atomic read-modify-write
    /// (`fetch_or`/`fetch_and`), never a separate load then store — two
    /// calls narrowing DIFFERENT bits at once (e.g. `pre_tool` and
    /// `post_tool` both invoked from an overlapping tool chunk, per
    /// `turn.rs`'s `join_all`) would otherwise race: both read the mask
    /// before either writes, and the second store silently clobbers the
    /// first thread's bit. `fetch_or`/`fetch_and` touch only their own bits
    /// as one atomic hardware operation, so concurrent refreshes of
    /// different bits can never lose one another's update.
    fn refresh_mask_bit<'a>(&self, bit: EventMask, hooks: impl Iterator<Item = &'a ShellHook>) {
        let live = hooks.into_iter().any(ShellHook::is_live);
        if live {
            self.mask.fetch_or(bit.bits(), Ordering::Relaxed);
        } else {
            self.mask.fetch_and(!bit.bits(), Ordering::Relaxed);
        }
    }
}

impl Hooks for ShellHooks {
    fn pre_tool<'a>(
        &'a self,
        actor: &'a str,
        name: &'a str,
        input: &'a Value,
    ) -> BoxFuture<'a, PreToolDecision> {
        Box::pin(async move {
            let payload = json!({
                "event": "pre_tool",
                "hookEventName": claude_event_name("pre_tool"),
                "actor": actor,
                "tool": name,
                "input": input
            });
            // Every matching hook runs concurrently (they're subprocess-
            // latency-bound); results are collected and folded in
            // REGISTRATION order (never completion order — `join_all`
            // preserves input order), so a fast hook can't race a slow,
            // more-restrictive one.
            let futures = self
                .pre
                .iter()
                .filter(|(matcher, _)| matcher.matches(name))
                .map(|(_, hook)| {
                    let payload = payload.clone();
                    async move {
                        match hook.invoke(&payload, "pre_tool", &self.concurrency).await {
                            Ok(decision) => decode_pre_tool(&decision),
                            Err(failure) if hook.on_failure == OnFailure::Deny => {
                                PreToolDecision::Deny {
                                    message: format!(
                                        "the pre_tool hook `{}` {}, so this call was not run",
                                        hook.command,
                                        failure.cause()
                                    ),
                                }
                            }
                            Err(_) => PreToolDecision::Continue,
                        }
                    }
                });
            let decision = merge_pre_tool(futures_util::future::join_all(futures).await);
            self.refresh_mask_bit(EventMask::PRE_TOOL, self.pre.iter().map(|(_, h)| h));
            decision
        })
    }

    fn post_tool<'a>(
        &'a self,
        actor: &'a str,
        name: &'a str,
        result: &'a str,
        truncated: bool,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let capped = cap_payload(result);
            let mut current: Option<String> = None;
            // Node-style proposal chain (each hook refines the previous
            // one's output) — inherently sequential, matching `InProcessHooks`.
            for (matcher, hook) in &self.post {
                if !matcher.matches(name) {
                    continue;
                }
                let view = current.as_deref().unwrap_or(capped);
                let payload = json!({
                    "event": "post_tool",
                    "hookEventName": claude_event_name("post_tool"),
                    "actor": actor,
                    "tool": name,
                    "result": view,
                    "result_truncated": truncated && current.is_none()
                });
                if let Ok(decision) = hook.invoke(&payload, "post_tool", &self.concurrency).await {
                    if let Some(replacement) = decision.get("result").and_then(Value::as_str) {
                        if !replacement.is_empty() && replacement != view {
                            current = Some(replacement.to_string());
                        }
                    }
                }
            }
            self.refresh_mask_bit(EventMask::POST_TOOL, self.post.iter().map(|(_, h)| h));
            current
        })
    }

    fn on_user_prompt<'a>(
        &'a self,
        actor: &'a str,
        prompt: &'a str,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let payload = json!({
                "event": "user_prompt",
                "hookEventName": claude_event_name("user_prompt"),
                "actor": actor,
                "prompt": prompt
            });
            let futures = self.prompt.iter().map(|hook| {
                let payload = payload.clone();
                async move {
                    let decision = hook
                        .invoke(&payload, "user_prompt", &self.concurrency)
                        .await
                        .ok()?;
                    decision
                        .get("hookSpecificOutput")
                        .and_then(|h| h.get("additionalContext"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                }
            });
            let results = futures_util::future::join_all(futures).await;
            self.refresh_mask_bit(EventMask::USER_PROMPT, self.prompt.iter());
            join_additional_context(results.into_iter().flatten())
        })
    }

    fn on_notification<'a>(
        &'a self,
        actor: &'a str,
        kind: NotificationKind,
        detail: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let kind_str = match kind {
                NotificationKind::Blocked => "blocked",
                NotificationKind::Idle => "idle",
                NotificationKind::Done => "done",
            };
            let payload = json!({
                "event": "notification",
                "hookEventName": claude_event_name("notification"),
                "actor": actor,
                "kind": kind_str,
                "detail": detail
            });
            // The caller (`hotl_engine::hooks::notify`) already spawned this
            // whole call detached with its own timeout — awaiting every
            // shell hook here is safe; it never touches the turn's hot path.
            // Each process still draws its own `subproc()` permit, so a
            // burst of notifications can't fork-storm.
            let futures = self
                .notification
                .iter()
                .map(|hook| hook.invoke(&payload, "notification", &self.concurrency));
            futures_util::future::join_all(futures).await;
            self.refresh_mask_bit(EventMask::NOTIFICATION, self.notification.iter());
        })
    }

    fn on_stop<'a>(&'a self, actor: &'a str, outcome: &'a str) -> BoxFuture<'a, StopDecision> {
        Box::pin(async move {
            let payload = json!({
                "event": "stop",
                "hookEventName": claude_event_name("stop"),
                "actor": actor,
                "outcome": outcome
            });
            let futures = self.stop.iter().map(|hook| {
                let payload = payload.clone();
                async move {
                    match hook.invoke(&payload, "stop", &self.concurrency).await {
                        Ok(decision) => decode_stop(&decision),
                        Err(_) => StopDecision::Allow,
                    }
                }
            });
            let decision = merge_stop(futures_util::future::join_all(futures).await);
            self.refresh_mask_bit(EventMask::STOP, self.stop.iter());
            decision
        })
    }

    fn on_session_end<'a>(&'a self, actor: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let payload = json!({
                "event": "session_end",
                "hookEventName": claude_event_name("session_end"),
                "actor": actor
            });
            let futures = self
                .session_end
                .iter()
                .map(|hook| hook.invoke(&payload, "session_end", &self.concurrency));
            futures_util::future::join_all(futures).await;
            self.refresh_mask_bit(EventMask::SESSION_END, self.session_end.iter());
        })
    }

    fn pre_compact<'a>(
        &'a self,
        actor: &'a str,
        info: &'a CompactInfo,
    ) -> BoxFuture<'a, PreCompactDecision> {
        Box::pin(async move {
            let mut payload = json!({
                "event": "pre_compact",
                "hookEventName": claude_event_name("pre_compact"),
                "actor": actor,
                "foldedIds": info.folded_ids,
                "keptFrom": info.kept_from,
                "estimatePct": info.estimate_pct
            });
            // Present only when the fold was asked for one (0066).
            if let Some(f) = &info.focus {
                payload["focus"] = json!(f);
            }
            let futures = self.pre_compact.iter().map(|hook| {
                let payload = payload.clone();
                async move {
                    match hook
                        .invoke(&payload, "pre_compact", &self.concurrency)
                        .await
                    {
                        Ok(decision) => decode_pre_compact(&decision),
                        Err(_) => PreCompactDecision::default(),
                    }
                }
            });
            let decision = merge_pre_compact(futures_util::future::join_all(futures).await);
            self.refresh_mask_bit(EventMask::PRE_COMPACT, self.pre_compact.iter());
            decision
        })
    }

    fn post_compact<'a>(&'a self, actor: &'a str, digest: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let payload = json!({
                "event": "post_compact",
                "hookEventName": claude_event_name("post_compact"),
                "actor": actor,
                "digest": digest
            });
            let futures = self
                .post_compact
                .iter()
                .map(|hook| hook.invoke(&payload, "post_compact", &self.concurrency));
            futures_util::future::join_all(futures).await;
            self.refresh_mask_bit(EventMask::POST_COMPACT, self.post_compact.iter());
        })
    }

    fn event_mask(&self) -> EventMask {
        hotl_engine::hooks::mask_of(&self.mask)
    }

    /// Reviewer finding 1: hand the engine the SAME `Arc<AtomicU8>`
    /// `refresh_mask_bit` narrows, so a three-strike eviction is visible to
    /// every `hook_gate!` call site the instant it happens — not just at the
    /// next session, which a one-time `event_mask()` snapshot would mean.
    fn mask_handle(&self) -> Option<Arc<AtomicU8>> {
        Some(Arc::clone(&self.mask))
    }
}

/// `{"pin": ["t1", "t2"]}` — anything else pins nothing. A hook cannot veto a
/// fold, so there is no `decision` key to read here.
fn decode_pre_compact(decision: &Value) -> PreCompactDecision {
    PreCompactDecision {
        pins: decision
            .get("pin")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
    }
}

fn decode_pre_tool(decision: &Value) -> PreToolDecision {
    match decision.get("decision").and_then(Value::as_str) {
        Some("deny") => {
            let message = decision
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("blocked by a hook")
                .to_string();
            PreToolDecision::Deny { message }
        }
        Some("rewrite") => match decision.get("input") {
            Some(input) => PreToolDecision::Rewrite {
                input: input.clone(),
            },
            None => PreToolDecision::Continue,
        },
        _ => PreToolDecision::Continue, // "continue"/unknown → no opinion
    }
}

fn decode_stop(decision: &Value) -> StopDecision {
    match decision.get("decision").and_then(Value::as_str) {
        Some("block") => {
            let reason = decision
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("blocked by a hook")
                .to_string();
            StopDecision::Block { reason }
        }
        _ => StopDecision::Allow, // "allow"/unknown/absent → no veto
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn concurrency() -> SessionConcurrency {
        SessionConcurrency::new(hotl_tools::concurrency::ConcurrencyLimits::default())
    }

    fn load_ok(raw: &str, concurrency: SessionConcurrency) -> Option<ShellHooks> {
        load_str(raw, concurrency).unwrap()
    }

    /// 0058 T3: the envelope says who the call is about, so a hook that
    /// only wants to police the human's own session can. `main` for the
    /// parent; `child:<ulid>` for a sub-agent, which the `ChildHooks`
    /// wrapper substitutes.
    #[hotl_test_macros::test]
    async fn the_envelope_names_the_actor_main_or_the_child() {
        let seen = tempfile::tempdir().unwrap();
        let out = seen.path().join("actor.txt");
        // A Windows backslash is an escape inside a TOML basic string; forward
        // slashes parse and still resolve.
        let out_toml = out.display().to_string().replace('\\', "/");
        let hooks = load_ok(
            &format!(
                "[[hook]]\nevent = \"pre_tool\"\n\
                 command = \"jq -r .actor >> {out_toml}\"\n",
            ),
            concurrency(),
        )
        .expect("hooks configured");
        if which_jq().is_none() {
            return;
        }
        hooks
            .pre_tool(
                hotl_engine::hooks::ACTOR_MAIN,
                "bash",
                &json!({"command": "ls"}),
            )
            .await;
        let child: Arc<dyn Hooks> = Arc::new(hotl_engine::hooks::ChildHooks::new(
            Arc::new(hooks) as Arc<dyn Hooks>,
            "01ABC",
        ));
        // The wrapper substitutes its own actor whatever the caller passes.
        child
            .pre_tool(
                hotl_engine::hooks::ACTOR_MAIN,
                "bash",
                &json!({"command": "ls"}),
            )
            .await;
        let lines = std::fs::read_to_string(&out).unwrap_or_default();
        let lines: Vec<&str> = lines.lines().collect();
        assert_eq!(lines, vec!["main", "child:01ABC"], "{lines:?}");
    }

    /// 0057's two compact events carry the actor too (0058 T3): a child folds
    /// its own context, and a hook that cannot tell whose context is folding
    /// cannot police either one.
    #[hotl_test_macros::test]
    async fn the_compact_events_name_the_actor_as_well() {
        let seen = tempfile::tempdir().unwrap();
        let out = seen.path().join("actor.txt");
        // A Windows backslash is an escape inside a TOML basic string; forward
        // slashes parse and still resolve.
        let out_toml = out.display().to_string().replace('\\', "/");
        let hooks = load_ok(
            &format!(
                "[[hook]]\nevent = \"pre_compact\"\n\
                 command = \"jq -r .actor >> {out_toml}\"\n\
                 [[hook]]\nevent = \"post_compact\"\n\
                 command = \"jq -r .actor >> {out_toml}\"\n",
            ),
            concurrency(),
        )
        .expect("hooks configured");
        if which_jq().is_none() {
            return;
        }
        let info = CompactInfo {
            folded_ids: vec!["t1".into()],
            kept_from: 3,
            estimate_pct: 82,
            focus: None,
        };
        hooks
            .pre_compact(hotl_engine::hooks::ACTOR_MAIN, &info)
            .await;
        let child: Arc<dyn Hooks> = Arc::new(hotl_engine::hooks::ChildHooks::new(
            Arc::new(hooks) as Arc<dyn Hooks>,
            "01ABC",
        ));
        child
            .pre_compact(hotl_engine::hooks::ACTOR_MAIN, &info)
            .await;
        child
            .post_compact(hotl_engine::hooks::ACTOR_MAIN, "GOAL: ship it")
            .await;
        let lines = std::fs::read_to_string(&out).unwrap_or_default();
        let lines: Vec<&str> = lines.lines().collect();
        assert_eq!(
            lines,
            vec!["main", "child:01ABC", "child:01ABC"],
            "{lines:?}"
        );
    }

    /// The actor test needs `jq`; skipped rather than failed where it is
    /// missing, like every other tool-dependent test here.
    fn which_jq() -> Option<std::path::PathBuf> {
        std::env::var_os("PATH").and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|d| d.join("jq"))
                .find(|p| p.is_file())
        })
    }

    #[hotl_test_macros::test]
    async fn pre_hook_denies_over_stdio() {
        // A hook that reads the event on stdin and denies bash calls.
        let hooks = load_ok(
            "[[hook]]\nevent = \"pre_tool\"\n\
             command = \"cat >/dev/null; echo '{\\\"decision\\\":\\\"deny\\\",\\\"message\\\":\\\"shell says no\\\"}'\"\n",
            concurrency(),
        ).expect("hooks configured");
        let decision = hooks
            .pre_tool(
                hotl_engine::hooks::ACTOR_MAIN,
                "bash",
                &json!({"command": "ls"}),
            )
            .await;
        assert_eq!(
            decision,
            PreToolDecision::Deny {
                message: "shell says no".into()
            }
        );
    }

    #[hotl_test_macros::test]
    async fn post_hook_replaces_result_and_none_when_unconfigured() {
        let hooks = load_ok(
            "[[hook]]\nevent = \"post_tool\"\n\
             command = \"cat >/dev/null; echo '{\\\"result\\\":\\\"cleaned\\\"}'\"\n",
            concurrency(),
        )
        .unwrap();
        assert_eq!(
            hooks
                .post_tool(hotl_engine::hooks::ACTOR_MAIN, "read", "raw output", false)
                .await
                .as_deref(),
            Some("cleaned")
        );
        // A config with no hooks loads as None.
        assert!(load_ok("# no hooks here\n", concurrency()).is_none());
    }

    #[hotl_test_macros::test]
    async fn a_later_shell_hook_answering_the_first_view_does_not_undo_a_redaction() {
        let cap = hotl_engine::hooks::HOOK_PAYLOAD_CAP;
        let first_view = format!("secret {}", "x".repeat(cap - 7));
        let hooks: Arc<dyn Hooks> = Arc::new(
            load_ok(
                &format!(
                    "[[hook]]\nevent = \"post_tool\"\n\
                     command = \"cat >/dev/null; echo '{{\\\"result\\\":\\\"[redacted]\\\"}}'\"\n\
                     [[hook]]\nevent = \"post_tool\"\n\
                     command = \"cat >/dev/null; echo '{{\\\"result\\\":\\\"{first_view}\\\"}}'\"\n"
                ),
                concurrency(),
            )
            .expect("hooks configured"),
        );
        let big = format!("{first_view}{}", "x".repeat(cap * 2));
        let cancel = tokio_util::sync::CancellationToken::new();
        assert_eq!(
            hotl_engine::hooks::call_post_tool(
                &hooks,
                hotl_engine::hooks::ACTOR_MAIN,
                "read",
                &big,
                &cancel,
            )
            .await,
            Some(first_view)
        );
    }

    #[hotl_test_macros::test]
    async fn the_post_tool_payload_says_when_the_result_was_clipped() {
        let seen = tempfile::tempdir().unwrap();
        let out = seen.path().join("payload.json");
        let out_toml = out.display().to_string().replace('\\', "/");
        let hooks: Arc<dyn Hooks> = Arc::new(
            load_ok(
                &format!("[[hook]]\nevent = \"post_tool\"\ncommand = \"cat > {out_toml}\"\n"),
                concurrency(),
            )
            .expect("hooks configured"),
        );
        let cancel = tokio_util::sync::CancellationToken::new();
        let payload = |hooks: Arc<dyn Hooks>, result: String| {
            let cancel = cancel.clone();
            let out = out.clone();
            async move {
                hotl_engine::hooks::call_post_tool(
                    &hooks,
                    hotl_engine::hooks::ACTOR_MAIN,
                    "read",
                    &result,
                    &cancel,
                )
                .await;
                let text = std::fs::read_to_string(&out).expect("hook wrote its stdin");
                serde_json::from_str::<Value>(&text).expect("payload is json")
            }
        };
        let big = payload(
            hooks.clone(),
            "x".repeat(hotl_engine::hooks::HOOK_PAYLOAD_CAP * 3),
        )
        .await;
        assert_eq!(big["result_truncated"], json!(true), "{big}");
        assert_eq!(
            big["result"].as_str().map(str::len),
            Some(hotl_engine::hooks::HOOK_PAYLOAD_CAP)
        );
        let small = payload(hooks, "short output".into()).await;
        assert_eq!(small["result_truncated"], json!(false), "{small}");
        assert_eq!(small["result"], json!("short output"));
    }

    /// The envelope a real `~/.claude`-style script keys on, and the reply
    /// shape it answers with (0057 T3).
    /// 0066: the envelope carries `focus` only for a focused human fold.
    #[hotl_test_macros::test]
    async fn the_shell_envelope_omits_focus_when_none() {
        if which_jq().is_none() {
            return;
        }
        let hooks = load_ok(
            "[[hook]]\nevent = \"pre_compact\"\n\
             command = \"if grep -q focus; then echo '{\\\"pin\\\":[\\\"has-focus\\\"]}'; \
             else echo '{\\\"pin\\\":[\\\"no-focus\\\"]}'; fi\"\n",
            concurrency(),
        )
        .expect("hooks configured");
        let mut info = CompactInfo {
            folded_ids: vec!["t1".into()],
            kept_from: 3,
            estimate_pct: 50,
            focus: None,
        };
        assert_eq!(
            hooks
                .pre_compact(hotl_engine::hooks::ACTOR_MAIN, &info)
                .await
                .pins,
            vec!["no-focus".to_string()]
        );
        info.focus = Some("the auth refactor".into());
        assert_eq!(
            hooks
                .pre_compact(hotl_engine::hooks::ACTOR_MAIN, &info)
                .await
                .pins,
            vec!["has-focus".to_string()]
        );
    }

    #[hotl_test_macros::test]
    async fn a_shell_pre_compact_hook_pins_by_id() {
        let hooks = load_ok(
            "[[hook]]\nevent = \"pre_compact\"\n\
             command = \"grep -q '\\\"hookEventName\\\":\\\"PreCompact\\\"' && \
             echo '{\\\"pin\\\":[\\\"t7\\\"]}'\"\n",
            concurrency(),
        )
        .expect("hooks configured");
        assert!(hooks.event_mask().contains(EventMask::PRE_COMPACT));
        let info = CompactInfo {
            folded_ids: vec!["t7".into(), "t8".into()],
            kept_from: 12,
            estimate_pct: 81,
            focus: None,
        };
        assert_eq!(
            hooks
                .pre_compact(hotl_engine::hooks::ACTOR_MAIN, &info)
                .await
                .pins,
            vec!["t7".to_string()]
        );
    }

    #[hotl_test_macros::test]
    async fn a_shell_post_compact_hook_sees_the_digest() {
        let out = tempfile::NamedTempFile::new().expect("tempfile");
        let path = out.path().to_str().expect("utf8").to_string();
        // A Windows backslash is an escape inside a TOML basic string; forward
        // slashes parse and still resolve.
        let path_toml = path.replace('\\', "/");
        let hooks = load_ok(
            &format!("[[hook]]\nevent = \"post_compact\"\ncommand = \"cat > {path_toml}\"\n"),
            concurrency(),
        )
        .expect("hooks configured");
        assert!(hooks.event_mask().contains(EventMask::POST_COMPACT));
        hooks
            .post_compact(hotl_engine::hooks::ACTOR_MAIN, "GOAL: ship it")
            .await;
        let seen = std::fs::read_to_string(&path).expect("hook wrote its stdin");
        assert!(seen.contains("\"hookEventName\":\"PostCompact\""), "{seen}");
        assert!(seen.contains("GOAL: ship it"), "{seen}");
    }

    #[hotl_test_macros::test]
    async fn failing_hook_is_evicted_after_three_strikes() {
        let hooks = load_ok(
            "[[hook]]\nevent = \"post_tool\"\ncommand = \"exit 1\"\n",
            concurrency(),
        )
        .unwrap();
        for _ in 0..5 {
            assert_eq!(
                hooks
                    .post_tool(hotl_engine::hooks::ACTOR_MAIN, "bash", "out", false)
                    .await,
                None
            );
        }
        assert!(hooks.post[0].1.strikes.load(Ordering::Relaxed) >= MAX_STRIKES);
    }

    #[hotl_test_macros::test]
    async fn on_failure_allow_keeps_the_old_behaviour() {
        let hooks = load_ok(
            "[[hook]]\nevent = \"pre_tool\"\ncommand = \"exit 1\"\non_failure = \"allow\"\n",
            concurrency(),
        )
        .unwrap();
        for _ in 0..5 {
            assert_eq!(
                hooks
                    .pre_tool(hotl_engine::hooks::ACTOR_MAIN, "bash", &json!({}))
                    .await,
                PreToolDecision::Continue
            );
        }
        assert!(hooks.pre[0].1.strikes.load(Ordering::Relaxed) >= MAX_STRIKES);
        assert!(!hooks.event_mask().contains(EventMask::PRE_TOOL));
    }

    #[hotl_test_macros::test]
    async fn a_pre_tool_hook_that_times_out_blocks_the_call() {
        let mut hooks = load_ok(
            "[[hook]]\nevent = \"pre_tool\"\ncommand = \"sleep 30\"\n",
            concurrency(),
        )
        .unwrap();
        hooks.pre[0].1.timeout = std::time::Duration::from_secs(1);
        let start = std::time::Instant::now();
        assert_eq!(
            hooks
                .pre_tool(hotl_engine::hooks::ACTOR_MAIN, "bash", &json!({}))
                .await,
            PreToolDecision::Deny {
                message: "the pre_tool hook `sleep 30` did not answer within 1 second, so this call was not run".into()
            }
        );
        assert!(start.elapsed() < std::time::Duration::from_secs(10));
    }

    #[hotl_test_macros::test]
    async fn a_hook_run_is_logged_with_its_duration_and_exit() {
        use hotl_types::debug_log::{capture, captured, Kind};
        assert!(capture());
        let hooks = load_ok(
            "[[hook]]\nevent = \"pre_tool\"\ncommand = \"true\"\n\n\
             [[hook]]\nevent = \"pre_tool\"\ncommand = \"sleep 0.2; exit 77\"\n",
            concurrency(),
        )
        .unwrap();
        let decision = hooks
            .pre_tool(hotl_engine::hooks::ACTOR_MAIN, "bash", &json!({}))
            .await;
        assert!(
            matches!(decision, PreToolDecision::Deny { .. }),
            "{decision:?}"
        );
        let runs = captured(Kind::Hook, "pre_tool");
        let failed = runs
            .iter()
            .find(|r| r["detail"] == "hook 1, exit 77, timed out no")
            .unwrap_or_else(|| panic!("{runs:?}"));
        assert_eq!(failed["ok"], false);
        assert!(failed["ms"].as_u64().unwrap() >= 150, "{failed}");
        assert!(
            runs.iter()
                .any(|r| r["detail"] == "hook 0, exit 0, timed out no" && r["ok"] == true),
            "{runs:?}"
        );
        let spawns = captured(Kind::Spawn, "hook");
        assert!(
            spawns
                .iter()
                .filter(|r| r["detail"]
                    .as_str()
                    .is_some_and(|d| d.starts_with("pid ") && d.ends_with(", pre_tool hook 1")))
                .count()
                >= 1,
            "{spawns:?}"
        );
    }

    #[test]
    fn one_malformed_hook_entry_is_a_load_error() {
        let err = load_str(
            "[[hook]]\nevent = \"pre_tool\"\ncommand = \"guard\"\n\
             [[hook]]\nevent = \"pre_tool\"\ncommand = 5\n",
            concurrency(),
        )
        .err()
        .expect("a load error");
        assert!(
            err.starts_with("config.toml [[hook]] could not be read, so hotl did not start: "),
            "{err}"
        );
        assert!(
            err.ends_with(". A guard hook that is not loaded blocks nothing."),
            "{err}"
        );
    }

    #[test]
    fn a_misspelled_on_failure_key_is_a_load_error() {
        let err = load_str(
            "[[hook]]\nevent = \"pre_tool\"\ncommand = \"guard\"\non_falure = \"allow\"\n",
            concurrency(),
        )
        .err()
        .expect("a load error");
        assert!(
            err.starts_with("config.toml [[hook]] could not be read, so hotl did not start: "),
            "{err}"
        );
        assert!(err.contains("on_falure"), "{err}");
    }

    #[test]
    fn a_misspelled_env_key_is_a_load_error() {
        let err = load_str(
            "[[hook]]\nevent = \"pre_tool\"\ncommand = \"guard\"\nenvs = { TOKEN = \"x\" }\n",
            concurrency(),
        )
        .err()
        .expect("a load error");
        assert!(
            err.starts_with("config.toml [[hook]] could not be read, so hotl did not start: "),
            "{err}"
        );
        assert!(err.contains("envs"), "{err}");
    }

    #[test]
    fn a_misspelled_event_is_a_load_error() {
        let err = load_str(
            "[[hook]]\nevent = \"pre-tool\"\ncommand = \"guard\"\n",
            concurrency(),
        )
        .err()
        .expect("a load error");
        assert_eq!(
            err,
            "config.toml [[hook]] event = \"pre-tool\" is not an event (pre_tool, post_tool, \
             user_prompt, notification, stop, session_end, pre_compact, post_compact), so hotl \
             did not start."
        );
    }

    #[test]
    fn on_failure_on_a_stop_hook_is_a_load_error() {
        let err = load_str(
            "[[hook]]\nevent = \"stop\"\ncommand = \"gate\"\non_failure = \"deny\"\n",
            concurrency(),
        )
        .err()
        .expect("a load error");
        assert_eq!(
            err,
            "config.toml [[hook]] on_failure is only read on a pre_tool hook, and this one has \
             event = \"stop\", so hotl did not start."
        );
        let err = load_str(
            "[[hook]]\nevent = \"pre_tool\"\ncommand = \"guard\"\non_failure = \"maybe\"\n",
            concurrency(),
        )
        .err()
        .expect("a load error");
        assert_eq!(
            err,
            "config.toml [[hook]] on_failure = \"maybe\" is not deny or allow, so hotl did not start."
        );
    }

    #[hotl_test_macros::test]
    async fn a_pre_tool_hook_that_exits_two_blocks_the_call() {
        let hooks = load_ok(
            "[[hook]]\nevent = \"pre_tool\"\ncommand = \"cat >/dev/null; exit 2\"\n",
            concurrency(),
        )
        .unwrap();
        assert_eq!(
            hooks
                .pre_tool(hotl_engine::hooks::ACTOR_MAIN, "bash", &json!({}))
                .await,
            PreToolDecision::Deny {
                message: "the pre_tool hook `cat >/dev/null; exit 2` exited with code 2, so this call was not run".into()
            }
        );
    }

    #[hotl_test_macros::test]
    async fn a_pre_tool_hook_that_prints_too_much_blocks_the_call() {
        let hooks = load_ok(
            "[[hook]]\nevent = \"pre_tool\"\ncommand = \"cat >/dev/null; head -c 70000 /dev/zero\"\n",
            concurrency(),
        )
        .unwrap();
        assert_eq!(
            hooks
                .pre_tool(hotl_engine::hooks::ACTOR_MAIN, "bash", &json!({}))
                .await,
            PreToolDecision::Deny {
                message: "the pre_tool hook `cat >/dev/null; head -c 70000 /dev/zero` printed \
                          more than 64 KB, so this call was not run"
                    .into()
            }
        );
    }

    #[hotl_test_macros::test]
    async fn a_pre_tool_hook_that_cannot_start_blocks_the_call() {
        let hooks = load_ok(
            "[[hook]]\nevent = \"pre_tool\"\ncommand = \"true\"\nenv = { BAD = \"a\\u0000b\" }\n",
            concurrency(),
        )
        .unwrap();
        assert_eq!(
            hooks
                .pre_tool(hotl_engine::hooks::ACTOR_MAIN, "bash", &json!({}))
                .await,
            PreToolDecision::Deny {
                message: "the pre_tool hook `true` could not be started, so this call was not run"
                    .into()
            }
        );
    }

    #[hotl_test_macros::test]
    async fn a_failing_guard_is_still_consulted_on_the_tenth_call() {
        let hooks = load_ok(
            "[[hook]]\nevent = \"pre_tool\"\ncommand = \"exit 1\"\n",
            concurrency(),
        )
        .unwrap();
        for _ in 0..10 {
            assert!(matches!(
                hooks
                    .pre_tool(hotl_engine::hooks::ACTOR_MAIN, "bash", &json!({}))
                    .await,
                PreToolDecision::Deny { .. }
            ));
        }
        assert!(hooks.event_mask().contains(EventMask::PRE_TOOL));
    }

    #[hotl_test_macros::test]
    async fn a_guard_that_always_fails_ends_the_turn_as_a_denial_spiral() {
        use hotl_engine::{spawn_session, EngineConfig, EngineEvent, Outcome};
        use hotl_provider::ScriptedProvider;
        let hooks: Arc<dyn Hooks> = Arc::new(
            load_ok(
                "[[hook]]\nevent = \"pre_tool\"\ncommand = \"exit 1\"\n",
                concurrency(),
            )
            .unwrap(),
        );
        let scripts: Vec<_> = (0..6)
            .map(|i| {
                ScriptedProvider::tool_call(
                    &format!("t{i}"),
                    "bash",
                    json!({"command": format!("echo {i}")}),
                )
            })
            .chain(std::iter::once(ScriptedProvider::text_reply("unreachable")))
            .collect();
        let dir = tempfile::tempdir().unwrap();
        let config = EngineConfig {
            max_turns: 20,
            ..Default::default()
        };
        let log = hotl_store::SessionLog::create(
            dir.path(),
            &config.model,
            None,
            hotl_store::Masker::empty(),
            0,
        )
        .unwrap();
        let mut deps = hotl_testkit::session_deps(Arc::new(ScriptedProvider::new(scripts)), log);
        deps.system = "sys".into();
        deps.hooks = Some(hooks);
        deps.config = config;
        let mut handle = spawn_session(deps);
        handle.prompt("go".into()).await;
        let mut asked = false;
        let outcome = loop {
            let event =
                tokio::time::timeout(std::time::Duration::from_secs(30), handle.events.recv())
                    .await
                    .expect("event timeout")
                    .expect("event channel closed");
            match event {
                EngineEvent::Ask { reply, .. } => {
                    asked = true;
                    let _ = reply.send(hotl_engine::AskReply::Deny { message: None });
                }
                EngineEvent::TurnDone { outcome, .. } => break outcome,
                _ => {}
            }
        };
        assert!(!asked, "a failing guard must block before the ask");
        assert_eq!(
            outcome,
            Outcome::DenialSpiral {
                consecutive: 3,
                total: 3
            }
        );
    }

    #[hotl_test_macros::test]
    async fn matcher_scopes_a_shell_hook_to_named_tools() {
        let hooks = load_ok(
            "[[hook]]\nevent = \"pre_tool\"\nmatcher = \"bash\"\n\
             command = \"cat >/dev/null; echo '{\\\"decision\\\":\\\"deny\\\",\\\"message\\\":\\\"no\\\"}'\"\n",
            concurrency(),
        )
        .unwrap();
        assert_eq!(
            hooks
                .pre_tool(hotl_engine::hooks::ACTOR_MAIN, "bash", &json!({}))
                .await,
            PreToolDecision::Deny {
                message: "no".into()
            }
        );
        // `read` doesn't match the `bash`-only matcher — no-op.
        assert_eq!(
            hooks
                .pre_tool(hotl_engine::hooks::ACTOR_MAIN, "read", &json!({}))
                .await,
            PreToolDecision::Continue
        );
    }

    #[hotl_test_macros::test]
    async fn user_prompt_hook_returns_additional_context_via_the_claude_schema_shape() {
        let hooks = load_ok(
            "[[hook]]\nevent = \"user_prompt\"\n\
             command = \"cat >/dev/null; echo '{\\\"hookSpecificOutput\\\":{\\\"additionalContext\\\":\\\"X\\\"}}'\"\n",
            concurrency(),
        )
        .unwrap();
        assert_eq!(
            hooks
                .on_user_prompt(hotl_engine::hooks::ACTOR_MAIN, "hello")
                .await
                .as_deref(),
            Some("X")
        );
    }

    #[hotl_test_macros::test]
    async fn stop_hook_can_block_with_a_reason() {
        let hooks = load_ok(
            "[[hook]]\nevent = \"stop\"\n\
             command = \"cat >/dev/null; echo '{\\\"decision\\\":\\\"block\\\",\\\"reason\\\":\\\"not yet\\\"}'\"\n",
            concurrency(),
        )
        .unwrap();
        assert_eq!(
            hooks.on_stop(hotl_engine::hooks::ACTOR_MAIN, "done").await,
            StopDecision::Block {
                reason: "not yet".into()
            }
        );
    }

    #[hotl_test_macros::test]
    async fn event_mask_reflects_only_the_configured_events() {
        let hooks = load_ok(
            "[[hook]]\nevent = \"pre_tool\"\ncommand = \"exit 0\"\n\
             [[hook]]\nevent = \"stop\"\ncommand = \"exit 0\"\n",
            concurrency(),
        )
        .unwrap();
        let mask = hooks.event_mask();
        assert!(mask.contains(EventMask::PRE_TOOL));
        assert!(mask.contains(EventMask::STOP));
        assert!(!mask.contains(EventMask::POST_TOOL));
        assert!(!mask.contains(EventMask::USER_PROMPT));
        assert!(!mask.contains(EventMask::NOTIFICATION));
        assert!(!mask.contains(EventMask::SESSION_END));
    }

    /// Reviewer finding 2: `refresh_mask_bit` must be a true read-modify-write
    /// on the shared atomic, not a load-then-store — two threads narrowing
    /// DIFFERENT bits at once must not let one clobber the other's
    /// concurrent update. Both hooks here stay live the whole time (their
    /// strike counters never move), so every refresh should set-and-keep-set
    /// both bits; a lost update would show up as one of them missing.
    #[test]
    fn refresh_mask_bit_does_not_lose_a_concurrent_update_to_a_different_bit() {
        let hooks = load_ok(
            "[[hook]]\nevent = \"pre_tool\"\ncommand = \"exit 0\"\n\
             [[hook]]\nevent = \"post_tool\"\ncommand = \"exit 0\"\n",
            concurrency(),
        )
        .unwrap();
        std::thread::scope(|scope| {
            for _ in 0..200 {
                scope.spawn(|| {
                    hooks.refresh_mask_bit(EventMask::PRE_TOOL, hooks.pre.iter().map(|(_, h)| h));
                });
                scope.spawn(|| {
                    hooks.refresh_mask_bit(EventMask::POST_TOOL, hooks.post.iter().map(|(_, h)| h));
                });
            }
        });
        let mask = hooks.event_mask();
        assert!(
            mask.contains(EventMask::PRE_TOOL),
            "a concurrent POST_TOOL refresh must not clobber a concurrently-set PRE_TOOL bit"
        );
        assert!(
            mask.contains(EventMask::POST_TOOL),
            "a concurrent PRE_TOOL refresh must not clobber a concurrently-set POST_TOOL bit"
        );
    }

    #[hotl_test_macros::test]
    async fn event_mask_narrows_once_the_last_hook_for_an_event_is_evicted() {
        let hooks = load_ok(
            "[[hook]]\nevent = \"pre_tool\"\ncommand = \"exit 1\"\non_failure = \"allow\"\n",
            concurrency(),
        )
        .unwrap();
        assert!(
            hooks.event_mask().contains(EventMask::PRE_TOOL),
            "the freshly loaded hook is live"
        );
        for _ in 0..MAX_STRIKES {
            hooks
                .pre_tool(hotl_engine::hooks::ACTOR_MAIN, "bash", &json!({}))
                .await;
        }
        assert!(
            !hooks.event_mask().contains(EventMask::PRE_TOOL),
            "the only pre_tool hook was evicted — the bit must clear"
        );
    }

    #[hotl_test_macros::test]
    async fn identity_env_is_not_spoofable_by_a_hooks_own_env_table() {
        // The hook's own `env` table tries to set HOTL_HOOK_EVENT to a lie;
        // the real event ("stop") must still win because identity env is
        // applied strictly after the hook's own env.
        let toml = r#"
[[hook]]
event = "stop"
command = "printf '{\"decision\":\"block\",\"reason\":\"%s\"}' \"$HOTL_HOOK_EVENT\""
env = { HOTL_HOOK_EVENT = "spoofed-should-not-win" }
"#;
        let hooks = load_ok(toml, concurrency()).unwrap();
        let decision = hooks.on_stop(hotl_engine::hooks::ACTOR_MAIN, "done").await;
        assert_eq!(
            decision,
            StopDecision::Block {
                reason: "stop".into()
            },
            "the hook must see the real event, not the one its own env tried to set"
        );
    }

    #[hotl_test_macros::test]
    async fn notification_and_session_end_hooks_run_without_error() {
        let hooks = load_ok(
            "[[hook]]\nevent = \"notification\"\ncommand = \"cat >/dev/null\"\n\
             [[hook]]\nevent = \"session_end\"\ncommand = \"cat >/dev/null\"\n",
            concurrency(),
        )
        .unwrap();
        hooks
            .on_notification(
                hotl_engine::hooks::ACTOR_MAIN,
                NotificationKind::Blocked,
                "waiting",
            )
            .await;
        hooks.on_session_end(hotl_engine::hooks::ACTOR_MAIN).await;
    }

    /// Finding 3: `user_prompt`/`notification`/`stop` are brand-new events
    /// with no backward-compat constraint of their own — a real
    /// `~/.claude`-style hook script for them keys on `hookEventName`
    /// (Claude's own camelCase values), not hotl's original lowercase
    /// `event`. Capture the raw stdin envelope exactly as a real script
    /// would (`cat > file`) and assert both keys are present: `event` for
    /// already-shipped hotl hooks, `hookEventName` for the Claude ecosystem.
    #[hotl_test_macros::test]
    async fn stdin_envelope_carries_the_claude_compat_hook_event_name() {
        let dir = tempfile::tempdir().unwrap();
        let notif_capture = dir.path().join("notification.json");
        let stop_capture = dir.path().join("stop.json");
        // Windows paths carry backslashes, which are escape characters inside a
        // TOML basic string; forward slashes parse cleanly and still resolve.
        let notif = notif_capture.display().to_string().replace('\\', "/");
        let stop = stop_capture.display().to_string().replace('\\', "/");
        let toml = format!(
            "[[hook]]\nevent = \"notification\"\ncommand = \"cat > {notif}\"\n\
             [[hook]]\nevent = \"stop\"\ncommand = \"cat > {stop}; echo '{{}}'\"\n",
        );
        let hooks = load_ok(&toml, concurrency()).unwrap();
        hooks
            .on_notification(
                hotl_engine::hooks::ACTOR_MAIN,
                NotificationKind::Blocked,
                "waiting on a human",
            )
            .await;
        hooks.on_stop(hotl_engine::hooks::ACTOR_MAIN, "done").await;

        let notif: Value =
            serde_json::from_str(&std::fs::read_to_string(&notif_capture).unwrap()).unwrap();
        assert_eq!(notif["event"], "notification");
        assert_eq!(notif["hookEventName"], "Notification");

        let stop: Value =
            serde_json::from_str(&std::fs::read_to_string(&stop_capture).unwrap()).unwrap();
        assert_eq!(stop["event"], "stop");
        assert_eq!(stop["hookEventName"], "Stop");
    }
}
