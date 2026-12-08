use crate::agent::scaffold::headless_bash_denial;
use crate::exit_codes::exit_code;
use crate::exit_codes::EXIT_BRAKE;
use crate::exit_codes::EXIT_CAP;
use crate::exit_codes::EXIT_OUTPUT_CLOSED;
use crate::exit_codes::EXIT_PLAN_CHANGED;
use crate::exit_codes::EXIT_TERMINATED;
use hotl_engine::EngineEvent;
use hotl_engine::Outcome;
use hotl_engine::SessionHandle;
use hotl_tools::sandbox;
use std::path::PathBuf;

pub(crate) fn write_stdout(text: &str) -> i32 {
    write_to(&mut std::io::stdout(), text)
}

fn write_to(out: &mut dyn std::io::Write, text: &str) -> i32 {
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => EXIT_OUTPUT_CLOSED,
        _ => 0,
    }
}

pub(crate) struct Surface {
    pub(crate) handle: SessionHandle,
    pub(crate) json: bool,
    pub(crate) turn_running: bool,
    saw_text: bool,
    /// Carried only to name the budget in the `TurnLimit` notice — the stop is
    /// otherwise unexplained, and the knob that fixes it isn't guessable.
    pub(crate) max_turns: i64,
    /// The session's primary model — prices `turn_done.usage.cost_usd` in the
    /// `--json` stream (Task 5). A fallback model used mid-turn is priced as
    /// this one anyway; see `wire::UsageFrame::of`.
    pub(crate) model: String,
    pub(crate) stops: Stops,
    interrupt_pending: bool,
    pub(crate) out: Box<dyn std::io::Write + Send>,
    out_closed: bool,
    pub(crate) quiet: bool,
    open_line: bool,
    finish_grace: std::time::Duration,
    pub(crate) probe: fn() -> sandbox::SandboxStatus,
    pub(crate) mode: String,
    last_denied: Option<(String, String)>,
    denial_hinted: bool,
    plan_check: Option<PlanCheck>,
    /// The last goal verdict seen, so a `--goal` run's exit code can say
    /// how the goal ended, not just that the turn did.
    last_goal_verdict: Option<hotl_engine::GoalVerdictKind>,
    pub(crate) progress: Progress,
}

const PROGRESS_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Busy {
    Thinking,
    Running(String),
    Folding,
}

fn progress_line(what: &Busy, secs: u64) -> String {
    match what {
        Busy::Thinking => format!("  … thinking ({secs}s)"),
        Busy::Running(summary) => format!("  … still running: {summary} ({secs}s)"),
        Busy::Folding => format!("  … folding history ({secs}s)"),
    }
}

fn progress_on(stderr_is_terminal: bool, json: bool) -> bool {
    stderr_is_terminal && !json
}

pub(crate) struct Progress {
    pub(crate) on: bool,
    quiet_since: tokio::time::Instant,
    pub(crate) next: tokio::time::Instant,
    pub(crate) running: Vec<(String, String)>,
    pub(crate) folding: bool,
    lines_since_output: u32,
}

impl Progress {
    pub(crate) fn new(on: bool) -> Self {
        let now = tokio::time::Instant::now();
        Self {
            on,
            quiet_since: now,
            next: now + PROGRESS_EVERY,
            running: Vec::new(),
            folding: false,
            lines_since_output: 0,
        }
    }

    pub(crate) fn printed(&mut self) {
        let now = tokio::time::Instant::now();
        self.quiet_since = now;
        self.next = now + PROGRESS_EVERY;
        self.lines_since_output = 0;
    }

    pub(crate) fn what(&self) -> Busy {
        if self.folding {
            return Busy::Folding;
        }
        match self.running.last() {
            Some((_, summary)) => Busy::Running(summary.clone()),
            None => Busy::Thinking,
        }
    }

    fn due_at(&self) -> Option<tokio::time::Instant> {
        self.on.then_some(self.next)
    }

    pub(crate) fn tick(&mut self) -> Option<String> {
        if !self.on {
            return None;
        }
        let now = tokio::time::Instant::now();
        if now < self.next {
            return None;
        }
        self.next = now + PROGRESS_EVERY;
        self.lines_since_output += 1;
        let secs = now.duration_since(self.quiet_since).as_secs();
        Some(progress_line(&self.what(), secs))
    }

    pub(crate) fn saw(&mut self, event: &EngineEvent) {
        match event {
            EngineEvent::ToolStart { id, summary, .. } => {
                self.running.retain(|(seen, _)| seen != id);
                self.running.push((id.clone(), summary.clone()));
            }
            EngineEvent::ToolDone { id, .. } | EngineEvent::ToolDenied { id, .. } => {
                self.running.retain(|(seen, _)| seen != id);
            }
            EngineEvent::Compacting { .. } => self.folding = true,
            EngineEvent::Compacted { .. } | EngineEvent::FoldSkipped { .. } => self.folding = false,
            EngineEvent::TurnDone { .. } => {
                self.running.clear();
                self.folding = false;
            }
            _ => {}
        }
        let silent = match event {
            EngineEvent::TextDelta(t) => t.is_empty(),
            EngineEvent::ToolDone { ok, .. } => *ok,
            EngineEvent::ChildTool { ok, .. } => *ok == Some(true),
            EngineEvent::SessionTitled { title, .. } => title.is_none(),
            EngineEvent::ThinkingDelta(_)
            | EngineEvent::ToolProgress { .. }
            | EngineEvent::ToolInputProgress { .. }
            | EngineEvent::Compacting { .. }
            | EngineEvent::ToolQueued { .. }
            | EngineEvent::TurnStarted { .. }
            | EngineEvent::GoalEvaluating { .. }
            | EngineEvent::ChildText { .. }
            | EngineEvent::LedgerReport(_) => true,
            _ => false,
        };
        if !silent {
            self.printed();
        }
    }
}

async fn progress_due(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

pub(crate) enum Stop {
    Interrupt,
    Terminate,
}

pub(crate) enum Stops {
    Os {
        sigint: crate::signals::Interrupt,
        shutdown: crate::signals::Shutdown,
    },
    #[cfg(test)]
    Fed(tokio::sync::mpsc::UnboundedReceiver<Stop>),
}

impl Stops {
    pub(crate) fn os() -> std::io::Result<Self> {
        Ok(Self::Os {
            sigint: crate::signals::Interrupt::new()?,
            shutdown: crate::signals::Shutdown::new()?,
        })
    }

    pub(crate) async fn recv(&mut self) -> Stop {
        match self {
            Self::Os { sigint, shutdown } => tokio::select! {
                Some(()) = sigint.recv() => Stop::Interrupt,
                Some(()) = shutdown.recv() => Stop::Terminate,
                else => std::future::pending().await,
            },
            #[cfg(test)]
            Self::Fed(rx) => match rx.recv().await {
                Some(stop) => stop,
                None => std::future::pending().await,
            },
        }
    }
}

const FORCE_QUIT_GRACE: std::time::Duration = std::time::Duration::from_millis(200);

const WIND_DOWN: std::time::Duration = std::time::Duration::from_secs(2);

fn denial_spiral_message(
    consecutive: u32,
    total: u32,
    last_denied: Option<&str>,
    mode: &str,
) -> String {
    let last = last_denied
        .map(|s| format!(" Last denied: {s}."))
        .unwrap_or_default();
    format!(
        "hotl: stopped — {consecutive} calls denied in a row ({total} this turn, exit \
         {EXIT_BRAKE}).{last} Permission mode is {mode}: add an [[allow]] rule for that call, or \
         change [permissions] mode."
    )
}

const FIRST_DENIAL_HINT: &str = "hotl: nobody is here to approve — add an [[allow]] rule for this \
     call in config.toml, or set HOTL_PERMISSIONS=bypass for this run";

/// A `--goal` run's exit after a clean turn: the verdict's class wins over
/// the turn's `0`, so a cron loop never reads "done" for a goal the
/// evaluator gave up on.
pub(crate) fn goal_exit_code(code: i32, verdict: Option<hotl_engine::GoalVerdictKind>) -> i32 {
    use hotl_engine::GoalVerdictKind as V;
    if code != 0 {
        return code;
    }
    match verdict {
        Some(V::Impossible | V::Errored) => 1,
        Some(V::Stalled) => EXIT_BRAKE,
        _ => 0,
    }
}

impl Surface {
    pub(crate) fn new(
        handle: SessionHandle,
        json: bool,
        max_turns: i64,
        model: String,
    ) -> std::io::Result<Self> {
        use std::io::IsTerminal;
        let mut surface = Self::with_parts(
            handle,
            json,
            max_turns,
            model,
            Stops::os()?,
            Box::new(std::io::stdout()),
        );
        surface.progress = Progress::new(progress_on(std::io::stderr().is_terminal(), json));
        Ok(surface)
    }

    fn with_parts(
        handle: SessionHandle,
        json: bool,
        max_turns: i64,
        model: String,
        stops: Stops,
        out: Box<dyn std::io::Write + Send>,
    ) -> Self {
        Self {
            handle,
            json,
            turn_running: false,
            saw_text: false,
            max_turns,
            model,
            stops,
            interrupt_pending: false,
            out,
            out_closed: false,
            quiet: false,
            open_line: false,
            finish_grace: hotl_engine::hooks::NOTIFICATION_TIMEOUT,
            probe: sandbox::probe,
            mode: String::new(),
            last_denied: None,
            denial_hinted: false,
            plan_check: None,
            last_goal_verdict: None,
            progress: Progress::new(false),
        }
    }

    pub(crate) fn with_mode(mut self, mode: String) -> Self {
        self.mode = mode;
        self
    }

    pub(crate) fn emit(&mut self, text: &str) {
        if self.out_closed {
            return;
        }
        let wrote = self
            .out
            .write_all(text.as_bytes())
            .and_then(|()| self.out.flush());
        if let Err(e) = wrote {
            if e.kind() == std::io::ErrorKind::BrokenPipe {
                self.out_closed = true;
            }
        }
    }

    pub(crate) async fn finish(self) {
        let Surface {
            handle,
            finish_grace,
            ..
        } = self;
        handle.finish(finish_grace).await;
    }

    async fn wind_down(&mut self, code: i32) -> i32 {
        self.handle.interrupt();
        let _ = tokio::time::timeout(WIND_DOWN, async {
            while let Some(event) = self.handle.events.recv().await {
                let done = matches!(event, EngineEvent::TurnDone { .. });
                self.render(event).await;
                if done {
                    break;
                }
            }
        })
        .await;
        code
    }

    fn deny_ask(&mut self, call_id: &str, summary: &str) -> Option<String> {
        self.last_denied = Some((call_id.to_string(), summary.to_string()));
        let message = headless_bash_denial(
            summary,
            &(self.probe)(),
            sandbox::reachable_daemon_socket().is_some(),
        );
        if message.is_none() && !self.denial_hinted {
            self.denial_hinted = true;
            eprintln!("{FIRST_DENIAL_HINT}");
        }
        message
    }

    fn note_denied(&mut self, id: &str, name: &str) {
        if self
            .last_denied
            .as_ref()
            .is_some_and(|(seen, _)| seen == id)
        {
            return;
        }
        self.last_denied = Some((id.to_string(), name.to_string()));
    }

    fn answer_silently(&mut self, event: EngineEvent) {
        match event {
            EngineEvent::Ask {
                call_id,
                summary,
                reply,
                ..
            } => {
                self.last_denied = Some((call_id, summary));
                let _ = reply.send(hotl_engine::AskReply::Deny { message: None });
            }
            EngineEvent::EgressAsk { reply, .. } => {
                let _ = reply.send(hotl_tools::net::EgressDecision::NoAnswer);
            }
            EngineEvent::Question { reply, .. } => {
                let _ = reply.send(hotl_engine::QuestionAnswer::NoHuman);
            }
            EngineEvent::TurnDone { .. } => self.turn_running = false,
            _ => {}
        }
    }

    /// Arm the plan-mode end-of-run check (`-p --plan`).
    pub(crate) async fn in_plan_mode(
        mut self,
        workspace: PathBuf,
        mirror: Option<PathBuf>,
    ) -> Self {
        let check =
            tokio::task::spawn_blocking(move || PlanCheck::before(&workspace, mirror)).await;
        self.plan_check = check.ok();
        self
    }

    /// Headless: drain events until the (single) turn completes.
    pub(crate) async fn run_until_idle(&mut self) -> i32 {
        self.turn_running = true;
        self.progress.printed();
        loop {
            tokio::select! {
                maybe_event = self.handle.events.recv() => {
                    let Some(event) = maybe_event else { return 1 };
                    if matches!(
                        event,
                        EngineEvent::TextDelta(_)
                            | EngineEvent::ThinkingDelta(_)
                            | EngineEvent::ToolInputProgress { .. }
                            | EngineEvent::ToolStart { .. }
                    ) {
                        crate::timing::mark("first_byte");
                    }
                    if let EngineEvent::GoalVerdict { verdict, .. } = &event {
                        self.last_goal_verdict = Some(*verdict);
                    }
                    let done_code = if let EngineEvent::TurnDone { ref outcome, .. } = event {
                        Some(goal_exit_code(exit_code(outcome), self.last_goal_verdict))
                    } else {
                        None
                    };
                    self.render(event).await;
                    if self.out_closed {
                        self.quiet = true;
                        if done_code.is_some() {
                            return EXIT_OUTPUT_CLOSED;
                        }
                        return self.wind_down(EXIT_OUTPUT_CLOSED).await;
                    }
                    if let Some(code) = done_code {
                        return match self.plan_check.take() {
                            // A clean exit that changed files is not a clean
                            // exit: plan mode promised it would not.
                            Some(check) if code == 0 => {
                                tokio::task::spawn_blocking(move || plan_exit_code(&check))
                                    .await
                                    .unwrap_or(1)
                            }
                            _ => code,
                        };
                    }
                }
                _ = progress_due(self.progress.due_at()), if !self.quiet => {
                    if let Some(line) = self.progress.tick() {
                        let lead = if self.open_line && self.progress.lines_since_output == 1 {
                            "\n"
                        } else {
                            ""
                        };
                        eprintln!("{lead}{line}");
                    }
                }
                stop = self.stops.recv() => match stop {
                    Stop::Interrupt => {
                        self.progress.printed();
                        if let Some(code) = sigint_escalation(self.interrupt_pending) {
                            eprintln!("\nhotl: force quit — not waiting on the interrupted turn");
                            self.finish_grace = FORCE_QUIT_GRACE;
                            return code;
                        }
                        self.interrupt_pending = true;
                        eprintln!("\n(interrupting — ctrl-c again force-quits)");
                        self.handle.interrupt();
                    }
                    Stop::Terminate => {
                        eprintln!("\nhotl: terminated — stopping the turn");
                        return self.wind_down(EXIT_TERMINATED).await;
                    }
                }
            }
        }
    }

    pub(crate) async fn render(&mut self, event: EngineEvent) {
        if self.quiet {
            self.answer_silently(event);
            return;
        }
        self.progress.saw(&event);
        let event = match event {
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
                if !self.json {
                    eprintln!("hotl: denied (headless): {summary}");
                }
                let message = self.deny_ask(&call_id, &summary);
                let _ = reply.send(hotl_engine::AskReply::Deny { message });
                let (dead, _) = tokio::sync::oneshot::channel();
                EngineEvent::Ask {
                    summary,
                    protected_why,
                    call_id,
                    tool,
                    input,
                    origin,
                    session_grant,
                    reply: dead,
                }
            }
            other => other,
        };
        match &event {
            EngineEvent::ToolDenied { id, name } => self.note_denied(id, name),
            EngineEvent::ToolFlagged {
                id,
                summary,
                denied: true,
                ..
            } => self.last_denied = Some((id.clone(), summary.clone())),
            _ => {}
        }
        if self.json {
            self.render_json(event);
            return;
        }
        match event {
            EngineEvent::TextDelta(t) => {
                self.saw_text = true;
                self.open_line = !t.ends_with('\n');
                self.emit(&t);
            }
            EngineEvent::ThinkingDelta(_) => {}
            EngineEvent::ToolStart { summary, .. } => {
                if self.saw_text {
                    self.emit("\n");
                    self.saw_text = false;
                    self.open_line = false;
                }
                eprintln!("· {summary}");
            }
            EngineEvent::ToolDone { ok, .. } => {
                if !ok {
                    eprintln!("  (tool error — fed back to the model)");
                }
            }
            // Liveness for an attached surface only; `-p` stays byte-identical.
            EngineEvent::ToolProgress { .. }
            | EngineEvent::ToolInputProgress { .. }
            | EngineEvent::Compacting { .. }
            | EngineEvent::ToolQueued { .. }
            | EngineEvent::TurnStarted { .. }
            | EngineEvent::GoalEvaluating { .. } => {}
            EngineEvent::ToolDenied { .. } => eprintln!("  (denied)"),
            EngineEvent::ToolAutoAllowed { name, rule, .. } => {
                eprintln!("  (auto-allowed {name} by rule: {rule})");
            }
            EngineEvent::ToolFlagged {
                summary,
                why,
                denied,
                ..
            } => {
                if denied {
                    eprintln!("⚑ refused: {summary} — {why}");
                } else {
                    eprintln!("⚑ allowed with notice: {summary} — {why}");
                }
            }
            // Mirrors `tool_done`'s success exemption: a child that worked
            // needs no line.
            EngineEvent::ChildTool { summary, ok, .. } => match ok {
                None => eprintln!("  ↳ {summary}"),
                Some(false) => eprintln!("  ↳ (sub-agent tool error)"),
                Some(true) => {}
            },
            // A child's words are already visible through its own card's
            // summary line here; the headless surface stays quiet rather
            // than interleaving two streams of prose.
            EngineEvent::ChildText { .. } => {}
            EngineEvent::Delegation {
                subagent_runs,
                duplicate_work_paths,
                false_completions,
                ..
            } => {
                if duplicate_work_paths > 0 || false_completions > 0 {
                    eprintln!(
                        "· {subagent_runs} sub-agent(s): {duplicate_work_paths} duplicated \
                         path(s), {false_completions} false completion(s)"
                    );
                }
            }
            EngineEvent::CacheWarmed { usage, cost_usd } => match cost_usd {
                Some(c) => eprintln!(
                    "· cache kept warm ({} read, ${c:.2})",
                    usage.cache_read_input_tokens
                ),
                None => eprintln!("· cache kept warm ({} read)", usage.cache_read_input_tokens),
            },
            EngineEvent::Retrying {
                attempt, reason, ..
            } => {
                eprintln!("· retrying ({attempt}): {reason}")
            }
            EngineEvent::FallbackModel { model } => eprintln!("· falling back to {model}"),
            EngineEvent::PromptQueued => eprintln!("(queued — runs after the current turn)"),
            EngineEvent::BudgetNotice {
                pct,
                used_usd,
                cap_usd,
            } => eprintln!("· session spend {pct}% of budget (${used_usd:.2} of ${cap_usd:.2})"),
            EngineEvent::UnpricedModel { model } => eprintln!(
                "· hotl has no price for `{model}`; what it spends is not counted towards \
                 max_cost_usd"
            ),
            EngineEvent::Compacted {
                degraded, focus, ..
            } => {
                let focus = focus.map(|f| format!(" — focus: {f}")).unwrap_or_default();
                if degraded {
                    eprintln!(
                        "(context compacted — summary failed, earlier history dropped{focus})"
                    );
                } else {
                    eprintln!("(context compacted — earlier history summarized{focus})");
                }
            }
            // Nothing in `-p` can request a fold; the match stays honest.
            EngineEvent::FoldSkipped { reason } => eprintln!("(nothing to fold: {reason})"),
            EngineEvent::ModelChanged {
                model,
                previous,
                context_tokens,
                ..
            } => eprintln!(
                "(model → {model}, was {previous}; the prompt cache is cold: ~{context_tokens} \
                 tok rebuild on the next turn)"
            ),
            EngineEvent::ModelSwitchSkipped { reason } => {
                eprintln!("(model not switched: {reason})")
            }
            EngineEvent::Notice { message } => eprintln!("({message})"),
            EngineEvent::Cleared { count } => {
                eprintln!("(cleared {count} old tool results — recall fetches any of them back)")
            }
            EngineEvent::Ask { .. } => {}
            EngineEvent::EgressAsk { host, reply } => {
                // Same posture as `Ask`, stated explicitly rather than left to
                // a catch-all: dropping the reply would also deny, but only by
                // accident, and an accident is one refactor from a 120-second
                // hang (0026 Step 4.5).
                eprintln!("hotl: egress denied (headless): {host}");
                let _ = reply.send(hotl_tools::net::EgressDecision::NoAnswer);
            }
            EngineEvent::Question {
                question, reply, ..
            } => {
                // Headless has no human to ask: resolve to the documented
                // no-human default so the model proceeds instead of hanging
                // (SECURITY/never-hang invariant — never a permission grant
                // either way, this is a data-gathering round-trip only).
                eprintln!("hotl: no human available (headless): {}", question.header);
                let _ = reply.send(hotl_engine::QuestionAnswer::NoHuman);
            }
            EngineEvent::TurnDone {
                outcome,
                usage,
                mispredictions,
            } => self.render_turn_done(outcome, usage, mispredictions),
            EngineEvent::PlanPresented {
                summary,
                nodes,
                path,
            } => {
                self.emit(&format!("{summary}\n\n"));
                for (i, n) in nodes.iter().enumerate() {
                    self.emit(&format!("{}. {}\n", i + 1, plan_line(n)));
                }
                if let Some(p) = path {
                    eprintln!("· plan written to {p}");
                }
            }
            EngineEvent::TodosChanged { items } => {
                let done = items
                    .iter()
                    .filter(|t| t.status == hotl_types::TodoStatus::Completed)
                    .count();
                eprintln!("· todos: {done}/{} done", items.len());
            }
            EngineEvent::GoalChanged { condition } => match condition {
                Some(c) => eprintln!("· goal set: {c}"),
                None => eprintln!("· goal cleared"),
            },
            // `-p` never writes memory (0069 decision 6); the arm exists for
            // the match and for a resumed console session's frame.
            EngineEvent::MemoryChanged { note, bytes, .. } => {
                eprintln!("· remembered ({bytes} B): {note}")
            }
            // Jobs (0064): the start result is an ordinary tool result; these
            // two are the harness's own lines around it.
            EngineEvent::JobStarted {
                job, pid, command, ..
            } => eprintln!("· job {job} started (pid {pid}): {command}"),
            EngineEvent::JobDone {
                job,
                rc,
                secs,
                stopped_by,
                ..
            } => {
                let by = stopped_by
                    .map(|b| format!(" · stopped by {b}"))
                    .unwrap_or_default();
                eprintln!("· job {job} ended · rc {rc} · {secs}s{by}")
            }
            // `-p` never titles (0071 T4); the arm exists for the match.
            EngineEvent::SessionTitled { title, .. } => {
                if let Some(t) = title {
                    eprintln!("· titled: {t}");
                }
            }
            // Headless has no `/btw`; the arms exist for the match.
            EngineEvent::AsideDone { text, .. } => eprintln!("· aside: {text}"),
            EngineEvent::AsideFailed { reason, .. } => eprintln!("· aside failed: {reason}"),
            EngineEvent::GoalVerdict {
                verdict,
                reason,
                turns,
                ..
            } => match verdict {
                hotl_engine::GoalVerdictKind::NotYet => {
                    eprintln!("· goal check (turn {turns}): not yet — {reason}")
                }
                hotl_engine::GoalVerdictKind::Met => {
                    eprintln!("· goal achieved after {turns} turn(s): {reason}")
                }
                hotl_engine::GoalVerdictKind::Impossible => {
                    eprintln!("· goal impossible after {turns} turn(s): {reason}")
                }
                hotl_engine::GoalVerdictKind::EvalFailed => {
                    eprintln!("· goal check failed — no verdict; the goal stays active")
                }
                hotl_engine::GoalVerdictKind::Stalled => {
                    eprintln!(
                        "· goal paused after {turns} turn(s) without a tool call — it stays \
                         set; the next prompt re-arms it"
                    )
                }
                hotl_engine::GoalVerdictKind::Errored => {
                    eprintln!(
                        "· goal cleared after an unrecoverable error — {reason}; run --goal \
                         again to continue"
                    )
                }
            },
            // §S1 telemetry, not a human-facing update — the headless
            // terminal renderer has nothing to show for it.
            EngineEvent::LedgerReport(_) => {}
        }
    }

    fn render_turn_done(
        &mut self,
        outcome: Outcome,
        usage: hotl_types::TokenUsage,
        mispredictions: u32,
    ) {
        self.turn_running = false;
        if self.saw_text && self.open_line {
            self.emit("\n");
            self.open_line = false;
        }
        match &outcome {
            Outcome::Done { .. } => {}
            Outcome::Cancelled => eprintln!("\n(interrupted)"),
            Outcome::TurnLimit => eprintln!(
                "\nhotl: stopped after {} model steps (the max_turns cap, exit {EXIT_CAP}).\n\
                 Raise it with `[behavior] max_turns` in config.toml or \
                 HOTL_MAX_TURNS; `-1` removes the cap entirely.",
                self.max_turns
            ),
            Outcome::Refused => eprintln!("\nhotl: the model declined this request."),
            Outcome::DoomLoop { pattern } => {
                eprintln!(
                    "\nhotl: stopped — the model kept repeating: {pattern} (exit {EXIT_BRAKE})"
                )
            }
            Outcome::ToolFailureBudget { tool } => {
                eprintln!(
                    "\nhotl: stopped — `{tool}` failed too many times in a row (exit {EXIT_BRAKE})."
                )
            }
            Outcome::DenialSpiral { consecutive, total } => eprintln!(
                "\n{}",
                denial_spiral_message(
                    *consecutive,
                    *total,
                    self.last_denied.as_ref().map(|(_, s)| s.as_str()),
                    &self.mode,
                )
            ),
            Outcome::Budget { kind, used, cap } => {
                eprintln!(
                    "\nhotl: {} (exit {EXIT_CAP})",
                    hotl_engine::budget_refusal(kind, *used, *cap)
                )
            }
            Outcome::Error { message } => eprintln!("\nhotl: {message}"),
        }
        // The model leads the line: a headless run's config is resolved from
        // file, env and flags, and the token counts mean nothing until you
        // know which model produced them.
        let model = hotl_types::bare_model(&self.model);
        let named = if model.is_empty() {
            String::new()
        } else {
            format!("{model} · ")
        };
        // The misprediction count rides the same line rather than a notice
        // of its own: it is a property of the turn, like its token cost, and
        // zero is the uninteresting case that says nothing.
        let missed = if mispredictions > 0 {
            format!(" · {mispredictions} mispredicted")
        } else {
            String::new()
        };
        eprintln!(
            "[{named}in {} out {} cache-read {}{missed}]",
            usage.input_tokens, usage.output_tokens, usage.cache_read_input_tokens
        );
    }

    pub(crate) fn render_json(&mut self, event: EngineEvent) {
        // Side effects only. Headless automation has no human, so an ask
        // default-denies and a question resolves to the documented no-human
        // answer (never a hang, never a permission grant) — but the *shape*
        // of every frame lives in `wire::json_frame`, one renderer for all
        // surfaces, which is what `tests/json_stream_schema.rs` can pin.
        //
        // The reply channels are `oneshot::Sender`s, which can only be sent
        // on by value; taking them out of the borrowed event first leaves a
        // `&EngineEvent` for the renderer without cloning a sender.
        let event = match event {
            EngineEvent::Question {
                id,
                question,
                reply,
            } => {
                let (dead, _) = tokio::sync::oneshot::channel();
                let _ = reply.send(hotl_types::QuestionAnswer::NoHuman);
                EngineEvent::Question {
                    id,
                    question,
                    reply: dead,
                }
            }
            EngineEvent::EgressAsk { host, reply } => {
                let (dead, _) = tokio::sync::oneshot::channel();
                let _ = reply.send(hotl_tools::net::EgressDecision::NoAnswer);
                EngineEvent::EgressAsk { host, reply: dead }
            }
            EngineEvent::TurnDone { .. } => {
                self.turn_running = false;
                event
            }
            EngineEvent::TurnStarted { .. } => return,
            other => other,
        };
        let frame = format!(
            "{}
",
            crate::wire::json_frame(&event, &self.model, &self.handle.prices())
        );
        self.emit(&frame);
    }
}

/// The headless SIGINT ladder: `None` = interrupt the turn and keep
/// draining; `Some(code)` = the previous interrupt hasn't ended the turn, so
/// stop waiting for it. Registering a tokio SIGINT stream replaces the
/// default die-on-Ctrl-C disposition — without this second rung a turn that
/// ignores its cancel would leave the process unkillable from the keyboard.
pub(crate) fn sigint_escalation(interrupt_pending: bool) -> Option<i32> {
    interrupt_pending.then(|| exit_code(&Outcome::Cancelled))
}

#[cfg(test)]
mod progress_tests {
    use super::*;
    use std::time::Duration;

    fn tool_start(id: &str, summary: &str) -> EngineEvent {
        EngineEvent::ToolStart {
            id: id.into(),
            name: "bash".into(),
            summary: summary.into(),
            input: serde_json::Value::Null,
        }
    }

    fn tool_done(id: &str) -> EngineEvent {
        EngineEvent::ToolDone {
            id: id.into(),
            name: "bash".into(),
            ok: true,
            lines: 0,
            bytes: 0,
            output: String::new(),
            before: None,
        }
    }

    async fn wait_for(progress: &mut Progress) -> Option<String> {
        let at = progress.due_at()?;
        tokio::time::sleep_until(at).await;
        progress.tick()
    }

    #[test]
    fn progress_line_names_what_is_happening() {
        assert_eq!(progress_line(&Busy::Thinking, 20), "  … thinking (20s)");
        assert_eq!(
            progress_line(&Busy::Running("bash: cargo build".into()), 40),
            "  … still running: bash: cargo build (40s)"
        );
        assert_eq!(
            progress_line(&Busy::Folding, 10),
            "  … folding history (10s)"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn no_progress_line_before_ten_seconds() {
        let mut progress = Progress::new(true);
        tokio::time::advance(Duration::from_millis(9_999)).await;
        assert_eq!(progress.tick(), None);
        assert_eq!(
            progress.due_at(),
            Some(tokio::time::Instant::now() + Duration::from_millis(1))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_progress_line_every_ten_seconds_of_silence() {
        let mut progress = Progress::new(true);
        assert_eq!(
            wait_for(&mut progress).await.as_deref(),
            Some("  … thinking (10s)")
        );
        assert_eq!(progress.tick(), None);
        assert_eq!(
            wait_for(&mut progress).await.as_deref(),
            Some("  … thinking (20s)")
        );
        progress.saw(&tool_start("t1", "bash: cargo build"));
        progress.saw(&EngineEvent::ToolProgress {
            id: "t1".into(),
            name: "bash".into(),
            tail: "Compiling".into(),
            lines: 1,
            bytes: 9,
        });
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(
            progress.tick().as_deref(),
            Some("  … still running: bash: cargo build (30s)")
        );
        progress.saw(&tool_done("t1"));
        assert_eq!(
            wait_for(&mut progress).await.as_deref(),
            Some("  … thinking (40s)")
        );
        progress.saw(&EngineEvent::Compacting { items: 3 });
        assert_eq!(
            wait_for(&mut progress).await.as_deref(),
            Some("  … folding history (50s)")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn output_resets_the_ten_seconds() {
        let mut progress = Progress::new(true);
        tokio::time::advance(Duration::from_secs(8)).await;
        progress.saw(&EngineEvent::TextDelta("hello".into()));
        tokio::time::advance(Duration::from_secs(8)).await;
        assert_eq!(progress.tick(), None);
        progress.saw(&EngineEvent::ThinkingDelta("hmm".into()));
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(progress.tick().as_deref(), Some("  … thinking (10s)"));
        progress.saw(&tool_start("t1", "bash: sleep 60"));
        tokio::time::advance(Duration::from_secs(9)).await;
        assert_eq!(progress.tick(), None);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(
            progress.tick().as_deref(),
            Some("  … still running: bash: sleep 60 (10s)")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn no_progress_lines_when_stderr_is_not_a_terminal() {
        assert!(!progress_on(false, false));
        assert!(!progress_on(true, true));
        assert!(!progress_on(false, true));
        assert!(progress_on(true, false));
        let mut progress = Progress::new(false);
        assert_eq!(progress.due_at(), None);
        tokio::time::advance(Duration::from_secs(60)).await;
        assert_eq!(progress.tick(), None);
    }
}

#[cfg(test)]
mod headless_output_tests {
    use super::*;
    use crate::agent::headless::args::parse_args;
    use crate::agent::headless::args::read_as_flag;
    use crate::agent::headless::args::unknown_argument;
    use crate::agent::headless::args::Prompt;
    use crate::agent::session::wiring::spawn_session_with_todos;
    use crate::exit_codes::EXIT_OUTPUT_CLOSED;
    #[cfg(unix)]
    use crate::exit_codes::EXIT_TERMINATED;
    #[cfg(unix)]
    use crate::testsupport::runs_in_its_own_process;
    use hotl_engine::EngineConfig;
    use hotl_engine::SessionDeps;
    use hotl_platform::SystemClock;
    use hotl_store::Masker;
    use hotl_store::SessionLog;
    use hotl_tools::Registry;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[derive(Clone, Default)]
    struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

    impl Captured {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct ClosedPipe;

    impl std::io::Write for ClosedPipe {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
    }

    #[derive(Clone, Default)]
    struct CountedClosedPipe(Arc<std::sync::atomic::AtomicUsize>);

    impl std::io::Write for CountedClosedPipe {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
    }

    struct SessionEnd {
        ran: Arc<AtomicBool>,
        hang: bool,
    }

    impl hotl_engine::hooks::Hooks for SessionEnd {
        fn pre_tool<'a>(
            &'a self,
            _actor: &'a str,
            _name: &'a str,
            _input: &'a serde_json::Value,
        ) -> futures_util::future::BoxFuture<'a, hotl_engine::hooks::PreToolDecision> {
            Box::pin(async { hotl_engine::hooks::PreToolDecision::Continue })
        }
        fn post_tool<'a>(
            &'a self,
            _actor: &'a str,
            _name: &'a str,
            _result: &'a str,
            _truncated: bool,
        ) -> futures_util::future::BoxFuture<'a, Option<String>> {
            Box::pin(async { None })
        }
        fn on_session_end<'a>(
            &'a self,
            _actor: &'a str,
        ) -> futures_util::future::BoxFuture<'a, ()> {
            let ran = self.ran.clone();
            let hang = self.hang;
            Box::pin(async move {
                if hang {
                    std::future::pending::<()>().await;
                }
                ran.store(true, Ordering::SeqCst);
            })
        }
    }

    fn handle(
        dir: &std::path::Path,
        scripts: Vec<Vec<Result<hotl_provider::StreamEvent, hotl_provider::ProviderError>>>,
        hooks: Option<Arc<dyn hotl_engine::hooks::Hooks>>,
    ) -> SessionHandle {
        let config = EngineConfig::default();
        let log = SessionLog::create(dir, &config.model, None, Masker::empty(), 0).unwrap();
        let provider = Arc::new(hotl_provider::ScriptedProvider::new(scripts));
        let cwd = dir.to_path_buf();
        let deps_hooks = hooks.clone();
        spawn_session_with_todos(
            Registry::builtin(),
            None,
            None,
            hooks,
            None,
            false,
            move |registry| SessionDeps {
                concurrency: Default::default(),
                provider,
                registry,
                rules: Arc::new(hotl_tools::rules::Rules::default()),
                sandbox_enforced: false,
                clock: Arc::new(SystemClock),
                log,
                system: "sys".into(),
                cwd,
                hooks: deps_hooks,
                initial_items: Vec::new(),
                initial_todos: Vec::new(),
                initial_decisions: Vec::new(),
                plan_files: None,
                initial_goal: None,
                config,
            },
        )
    }

    fn surface(
        handle: SessionHandle,
        json: bool,
        out: Box<dyn std::io::Write + Send>,
    ) -> (Surface, tokio::sync::mpsc::UnboundedSender<Stop>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let surface = Surface::with_parts(
            handle,
            json,
            EngineConfig::default().max_turns,
            EngineConfig::default().model,
            Stops::Fed(rx),
            out,
        );
        (surface, tx)
    }

    fn hanging() -> Vec<Result<hotl_provider::StreamEvent, hotl_provider::ProviderError>> {
        hotl_provider::ScriptedProvider::hang_after(hotl_provider::ScriptedProvider::partial_text(
            "hello",
        ))
    }

    async fn run_text(answer: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let h = handle(
            dir.path(),
            vec![hotl_provider::ScriptedProvider::text_reply(answer)],
            None,
        );
        let out = Captured::default();
        let (mut surface, _tx) = surface(h, false, Box::new(out.clone()));
        surface.handle.prompt("go".into()).await;
        let code = tokio::time::timeout(Duration::from_secs(10), surface.run_until_idle())
            .await
            .unwrap();
        assert_eq!(code, 0);
        surface.finish().await;
        out.text()
    }

    #[hotl_test_macros::test]
    async fn text_mode_ends_the_answer_with_one_newline() {
        assert_eq!(run_text("all done").await, "all done\n");
    }

    #[hotl_test_macros::test]
    async fn text_mode_adds_none_when_the_answer_has_one() {
        assert_eq!(run_text("all done\n").await, "all done\n");
    }

    #[hotl_test_macros::test]
    async fn json_mode_sends_the_no_shell_denial_text() {
        let dir = tempfile::tempdir().unwrap();
        let h = handle(dir.path(), Vec::new(), None);
        let out = Captured::default();
        let (mut surface, _tx) = surface(h, true, Box::new(out.clone()));
        surface.probe = || sandbox::SandboxStatus::Disabled;
        let (reply, answer) = tokio::sync::oneshot::channel();
        surface
            .render(EngineEvent::Ask {
                summary: "bash: cargo test".into(),
                protected_why: None,
                call_id: "c1".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "cargo test"}),
                origin: hotl_engine::AskOrigin::Tool,
                session_grant: None,
                reply,
            })
            .await;
        let hotl_engine::AskReply::Deny { message } = answer.await.unwrap() else {
            panic!("a headless ask must be denied");
        };
        let message = message.expect("the no-shell text rides the denial");
        assert!(message.contains("Do not retry bash"), "{message}");
        assert!(out.text().contains("bash: cargo test"), "{}", out.text());
    }

    #[hotl_test_macros::test]
    async fn a_closed_stdout_interrupts_the_turn_and_exits_141() {
        let dir = tempfile::tempdir().unwrap();
        let ran = Arc::new(AtomicBool::new(false));
        let hooks: Arc<dyn hotl_engine::hooks::Hooks> = Arc::new(SessionEnd {
            ran: ran.clone(),
            hang: false,
        });
        let h = handle(dir.path(), vec![hanging()], Some(hooks));
        let (mut surface, _tx) = surface(h, false, Box::new(ClosedPipe));
        surface.handle.prompt("go".into()).await;
        let code = tokio::time::timeout(Duration::from_secs(10), surface.run_until_idle())
            .await
            .expect("a closed stdout ends the run instead of waiting on the stalled turn");
        assert_eq!(code, EXIT_OUTPUT_CLOSED);
        assert!(!surface.turn_running, "the turn was interrupted and ended");
        tokio::time::timeout(Duration::from_secs(10), surface.finish())
            .await
            .unwrap();
        assert!(ran.load(Ordering::SeqCst), "session end ran");
    }

    #[hotl_test_macros::test]
    async fn a_closed_stdout_is_written_to_once_and_never_again() {
        let dir = tempfile::tempdir().unwrap();
        let h = handle(dir.path(), vec![hanging()], None);
        let pipe = CountedClosedPipe::default();
        let (mut surface, _tx) = surface(h, false, Box::new(pipe.clone()));
        surface.handle.prompt("go".into()).await;
        let code = tokio::time::timeout(Duration::from_secs(10), surface.run_until_idle())
            .await
            .expect("a closed stdout ends the run");
        assert_eq!(code, EXIT_OUTPUT_CLOSED);
        tokio::time::timeout(Duration::from_secs(10), surface.finish())
            .await
            .unwrap();
        assert_eq!(pipe.0.load(Ordering::SeqCst), 1, "stdout was tried again");
    }

    #[test]
    fn a_closed_stdout_on_a_structured_answer_exits_141() {
        assert_eq!(write_to(&mut ClosedPipe, "{}\n"), EXIT_OUTPUT_CLOSED);
        assert_eq!(write_to(&mut Captured::default(), "{}\n"), 0);
    }

    #[hotl_test_macros::test]
    async fn force_quit_does_not_wait_for_finish() {
        let dir = tempfile::tempdir().unwrap();
        let hooks: Arc<dyn hotl_engine::hooks::Hooks> = Arc::new(SessionEnd {
            ran: Arc::new(AtomicBool::new(false)),
            hang: true,
        });
        let h = handle(dir.path(), vec![hanging()], Some(hooks));
        let (mut surface, tx) = surface(h, false, Box::new(Captured::default()));
        surface.handle.prompt("go".into()).await;
        surface.interrupt_pending = true;
        tx.send(Stop::Interrupt).unwrap();
        let code = tokio::time::timeout(Duration::from_secs(10), surface.run_until_idle())
            .await
            .unwrap();
        assert_eq!(code, 130);
        let started = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(30), surface.finish())
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "force quit waited {:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn sigterm_stops_a_headless_turn_and_runs_session_end() {
        if !runs_in_its_own_process(
            module_path!(),
            "sigterm_stops_a_headless_turn_and_runs_session_end",
        ) {
            return;
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let ran = Arc::new(AtomicBool::new(false));
        let code = runtime.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let hooks: Arc<dyn hotl_engine::hooks::Hooks> = Arc::new(SessionEnd {
                ran: ran.clone(),
                hang: false,
            });
            let h = handle(dir.path(), vec![hanging()], Some(hooks));
            let mut surface = Surface::new(
                h,
                false,
                EngineConfig::default().max_turns,
                EngineConfig::default().model,
            )
            .unwrap();
            surface.out = Box::new(Captured::default());
            surface.handle.prompt("go".into()).await;
            tokio::spawn(async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                unsafe {
                    libc::kill(libc::getpid(), libc::SIGTERM);
                }
            });
            let code = tokio::time::timeout(Duration::from_secs(10), surface.run_until_idle())
                .await
                .unwrap();
            assert!(!surface.turn_running, "the turn ended before exit");
            tokio::time::timeout(Duration::from_secs(15), surface.finish())
                .await
                .unwrap();
            code
        });
        assert_eq!(code, EXIT_TERMINATED);
        assert!(ran.load(Ordering::SeqCst), "session end ran");
    }

    #[test]
    fn parse_args_takes_a_dash_prompt_after_double_dash() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let parsed = parse_args(v(&["-p", "--", "- [ ] finish the list"])).unwrap();
        assert_eq!(
            parsed.prompt,
            Some(Prompt::Text("- [ ] finish the list".into()))
        );
        let parsed = parse_args(v(&["--json", "-p", "--", "-x"])).unwrap();
        assert!(parsed.json_events);
        assert_eq!(parsed.prompt, Some(Prompt::Text("-x".into())));
        assert_eq!(parse_args(v(&["-p", "--", "a", "b"])).unwrap_err(), 2);
    }

    #[test]
    fn parse_args_explains_a_prompt_read_as_a_flag() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            parse_args(v(&["-p", "- [ ] finish the list"])).unwrap_err(),
            2
        );
        assert_eq!(
            read_as_flag("hotl", "- [ ] finish the list"),
            "hotl: \"- [ ] finish the list\" was read as a flag. A prompt that starts with - \
             goes after --: hotl -p -- \"…\""
        );
        let long = format!("- {}", "x".repeat(60));
        let shown: String = long.chars().take(40).collect();
        assert!(read_as_flag("hotl", &long).starts_with(&format!("hotl: \"{shown}…\" was read")));
    }

    #[test]
    fn a_stray_word_with_a_space_is_an_unknown_argument_not_a_flag() {
        assert_eq!(
            unknown_argument("hotl", "second part"),
            "hotl: unknown argument `second part` (try --help)"
        );
        assert!(unknown_argument("hotl", "- [ ] finish").contains("was read as a flag"));
        assert_eq!(
            unknown_argument("hotl", "--nope"),
            "hotl: unknown argument `--nope` (try --help)"
        );
    }

    #[test]
    fn the_denial_spiral_message_names_the_last_denied_call_and_the_mode() {
        assert_eq!(
            denial_spiral_message(3, 4, Some("bash: rm -rf build"), "ask"),
            "hotl: stopped — 3 calls denied in a row (4 this turn, exit 5). Last denied: bash: rm \
             -rf build. Permission mode is ask: add an [[allow]] rule for that call, or change \
             [permissions] mode."
        );
    }

    #[hotl_test_macros::test]
    async fn the_surface_remembers_the_last_denied_call_and_hints_once() {
        let dir = tempfile::tempdir().unwrap();
        let h = handle(dir.path(), Vec::new(), None);
        let (mut surface, _tx) = surface(h, false, Box::new(Captured::default()));
        surface.probe = || sandbox::SandboxStatus::Disabled;
        assert!(surface.deny_ask("c0", "bash: ls").is_some());
        assert!(!surface.denial_hinted, "the no-shell case gives no hint");
        assert!(surface.deny_ask("c1", "edit README.md").is_none());
        assert!(surface.denial_hinted);
        surface.note_denied("c1", "edit");
        assert_eq!(
            surface.last_denied.as_ref().map(|(_, s)| s.as_str()),
            Some("edit README.md")
        );
        surface.note_denied("c2", "write");
        assert_eq!(
            surface.last_denied.as_ref().map(|(_, s)| s.as_str()),
            Some("write")
        );
    }
}

/// One numbered plan step as `-p --plan` prints it: the content, then the
/// command that will prove it (or the acceptance sentence, when no command
/// can).
fn plan_line(n: &hotl_types::Todo) -> String {
    let mut s = n.content.clone();
    if let Some(cmd) = &n.validate_cmd {
        s.push_str(&format!("  → verify: {cmd}"));
    } else if let Some(a) = &n.acceptance {
        s.push_str(&format!("  → done when: {a}"));
    }
    if !n.dependencies.is_empty() {
        s.push_str(&format!("  ⇐ after {}", n.dependencies.join(", ")));
    }
    s
}

pub(crate) type PlanPathState = (String, Option<u64>, Option<std::time::SystemTime>);

pub(crate) struct PlanTree {
    pub(crate) top: PathBuf,
    pub(crate) paths: std::collections::BTreeMap<String, PlanPathState>,
}

pub(crate) struct PlanCheck {
    pub(crate) workspace: PathBuf,
    pub(crate) mirror: Option<PathBuf>,
    pub(crate) before: Option<PlanTree>,
    started_in_a_repository: bool,
}

impl PlanCheck {
    pub(crate) fn before(workspace: &std::path::Path, mirror: Option<PathBuf>) -> Self {
        Self {
            workspace: workspace.to_path_buf(),
            before: plan_tree(workspace),
            started_in_a_repository: in_a_repository(workspace),
            mirror,
        }
    }
}

const PLAN_GIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

fn plan_git(workspace: &std::path::Path, args: &[&str]) -> Result<Vec<u8>, String> {
    plan_git_within(workspace, args, PLAN_GIT_LIMIT)
}

pub(crate) fn plan_git_within(
    workspace: &std::path::Path,
    args: &[&str],
    limit: std::time::Duration,
) -> Result<Vec<u8>, String> {
    let mut cmd = hotl_platform::git::local_command(workspace).map_err(|e| e.to_string())?;
    cmd.arg("--no-optional-locks")
        .args(args)
        .env_remove("GIT_INDEX_FILE");
    let out = hotl_platform::git::run_within(cmd, limit)
        .map_err(|e| format!("could not run git: {e}"))?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        let why = String::from_utf8_lossy(&out.stderr);
        Err(why
            .lines()
            .next()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .unwrap_or("git failed")
            .to_string())
    }
}

fn plan_tree(workspace: &std::path::Path) -> Option<PlanTree> {
    plan_tree_or_why(workspace).ok()
}

fn plan_tree_or_why(workspace: &std::path::Path) -> Result<PlanTree, String> {
    let top = plan_git(workspace, &["rev-parse", "--show-toplevel"])?;
    let top = PathBuf::from(String::from_utf8_lossy(&top).trim_end_matches(['\n', '\r']));
    let raw = plan_git(
        workspace,
        &[
            "status",
            "--porcelain",
            "-z",
            "--untracked-files=all",
            hotl_platform::git::IGNORE_SUBMODULES,
        ],
    )?;
    let mut paths = std::collections::BTreeMap::new();
    let mut entries = raw.split(|b| *b == 0).filter(|e| !e.is_empty());
    while let Some(entry) = entries.next() {
        if entry.len() < 4 {
            continue;
        }
        let letters = String::from_utf8_lossy(&entry[..2]).into_owned();
        let path = String::from_utf8_lossy(&entry[3..]).into_owned();
        if letters.contains(['R', 'C']) {
            entries.next();
        }
        let meta = std::fs::symlink_metadata(top.join(&path)).ok();
        let size = meta.as_ref().map(|m| m.len());
        let modified = meta.and_then(|m| m.modified().ok());
        paths.insert(path, (letters, size, modified));
    }
    Ok(PlanTree { top, paths })
}

pub(crate) fn plan_changed_paths(check: &PlanCheck) -> Result<Vec<String>, String> {
    let after = plan_tree_or_why(&check.workspace)?;
    let before = check.before.as_ref().map(|t| &t.paths);
    let settled = |p: &std::path::Path| {
        dunce::canonicalize(p).unwrap_or_else(|_| match (p.parent(), p.file_name()) {
            (Some(dir), Some(name)) => dunce::canonicalize(dir)
                .map(|d| d.join(name))
                .unwrap_or_else(|_| p.to_path_buf()),
            _ => p.to_path_buf(),
        })
    };
    let mirror = check.mirror.as_deref().map(settled);
    let is_mirror = |path: &str| {
        mirror
            .as_ref()
            .is_some_and(|m| settled(&after.top.join(path)) == *m)
    };
    let changed = after
        .paths
        .iter()
        .filter(|(path, now)| before.and_then(|b| b.get(*path)) != Some(*now))
        .map(|(path, _)| path);
    let gone = before
        .into_iter()
        .flat_map(|b| b.keys())
        .filter(|path| !after.paths.contains_key(*path));
    let mut paths: Vec<String> = changed
        .chain(gone)
        .filter(|path| !is_mirror(path))
        .cloned()
        .collect();
    paths.sort();
    Ok(paths)
}

fn in_a_repository(workspace: &std::path::Path) -> bool {
    workspace.ancestors().any(|d| d.join(".git").exists())
}

pub(crate) fn plan_exit_code(check: &PlanCheck) -> i32 {
    match plan_changed_paths(check) {
        Ok(changed) if changed.is_empty() => 0,
        Ok(changed) => {
            eprintln!("hotl: plan mode changed files: {}", changed.join(", "));
            EXIT_PLAN_CHANGED
        }
        Err(why)
            if check.before.is_some()
                || check.started_in_a_repository
                || in_a_repository(&check.workspace) =>
        {
            eprintln!(
                "hotl: could not check whether plan mode changed files ({why}); exiting 3 because the check did not pass"
            );
            EXIT_PLAN_CHANGED
        }
        Err(_) => {
            eprintln!("hotl: not a git repository — cannot verify that plan mode changed no files");
            0
        }
    }
}
