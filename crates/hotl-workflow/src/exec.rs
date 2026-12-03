//! The executor: runs a validated [`Plan`] through an [`AgentRunner`] with two
//! semaphores (the process-wide gate and the run's own width), the agent-start
//! cap, per-item pipelining without barriers, votes, `until_quiet` rounds, and
//! cancellation. Schema retry is the runner's job; this only passes `schema`.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use futures_util::future::{join_all, BoxFuture};
use serde_json::{json, Value};
use thiserror::Error;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::plan::{
    AgentSpec, Effort, HumanField, HumanInput, Isolation, Phase, Plan, PlanError, Shape, UntilQuiet,
};
use crate::select::{Lookup, SelectError, Selector};
use crate::template::{Template, TemplateError};

#[derive(Debug, Clone, PartialEq)]
pub struct AgentRequest {
    /// `<run_id>:<phase>:<label>:<n>` — distinct per start, even for reused labels.
    pub id: String,
    pub phase: String,
    pub label: String,
    pub prompt: String,
    pub schema: Option<Value>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub isolation: Option<Isolation>,
    pub max_turns: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgentReply {
    pub value: Result<Value, String>,
    /// input + output + cache_read + cache_creation, when the runner knows.
    pub tokens: Option<u64>,
    /// hotl-authored remark about the agent (a kept worktree path, say).
    pub note: Option<String>,
    /// The agent answered, but its answer never validated (0058 T1). It did
    /// work; the shape could not be verified — which is not the same failure
    /// as never having run.
    pub unverifiable: bool,
}

/// One `human_input` step, as the host has to put it to a person.
#[derive(Debug, Clone, PartialEq)]
pub struct HumanQuestion {
    pub phase: String,
    pub prompt: String,
    pub fields: Vec<HumanField>,
    /// The action labels, in plan order.
    pub actions: Vec<String>,
    pub timeout: Option<std::time::Duration>,
}

/// What came back. `action: None` means nobody answered in time (or at all),
/// which routes `on_timeout`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HumanAnswer {
    pub action: Option<String>,
    /// One entry per collected field, by name.
    pub fields: serde_json::Map<String, Value>,
}

pub trait AgentRunner: Send + Sync {
    fn run(&self, req: AgentRequest, cancel: CancellationToken) -> BoxFuture<'_, AgentReply>;

    /// Put a `human_input` step to a person (0058 T9). The default answers
    /// nobody — a host with no human surface routes `on_timeout` rather than
    /// parking forever, which is the same headless posture the permission
    /// gate takes.
    fn ask_human(&self, _q: HumanQuestion) -> BoxFuture<'_, HumanAnswer> {
        Box::pin(std::future::ready(HumanAnswer::default()))
    }
}

pub trait Observer: Send + Sync {
    fn started<'a>(&'a self, id: &'a str, phase: &'a str, label: &'a str) -> BoxFuture<'a, ()>;
    fn finished<'a>(&'a self, id: &'a str, ok: bool, tokens: Option<u64>) -> BoxFuture<'a, ()>;
    fn note(&self, text: &str);
}

/// The observer that observes nothing.
pub struct Silent;

impl Observer for Silent {
    fn started<'a>(&'a self, _: &'a str, _: &'a str, _: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(std::future::ready(()))
    }
    fn finished<'a>(&'a self, _: &'a str, _: bool, _: Option<u64>) -> BoxFuture<'a, ()> {
        Box::pin(std::future::ready(()))
    }
    fn note(&self, _: &str) {}
}

/// `[workflows]` limits: a plan can lower either, never raise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub concurrency: usize,
    pub max_agents: usize,
}

pub struct Run<'a> {
    pub plan: &'a Plan,
    /// The resume journal (0058 T10). A fresh run passes an empty one and
    /// only records; a resumed run passes one loaded from the earlier run's
    /// directory and replays the calls whose content is unchanged.
    pub journal: Arc<crate::journal::Journal>,
    pub args: Value,
    pub run_id: String,
    pub limits: Limits,
    /// Process-wide width, shared by every run in the process.
    pub gate: Arc<Semaphore>,
    pub cancel: CancellationToken,
    pub summary: Arc<Mutex<RunSummary>>,
}

#[derive(Debug, Clone, PartialEq, Error)]
pub enum RunError {
    #[error("the plan is invalid:\n{}", .0.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n"))]
    Invalid(Vec<PlanError>),
    #[error("Workflow cancelled after {finished} of {started} agents")]
    Cancelled { finished: usize, started: usize },
    #[error("phase `{phase}` would start more than {cap} agents (the `max_agents` cap)")]
    AgentCap { phase: String, cap: usize },
    #[error("phase `{phase}`: {source}")]
    Select {
        phase: String,
        #[source]
        source: SelectError,
    },
    #[error("phase `{phase}`: nobody answered, and no `on_timeout` phase was named")]
    NoAnswer { phase: String },
    #[error("the run routed between phases more than {max} times — check the `next` targets on your `human_input` actions for a cycle")]
    RouteLoop { max: usize },
    #[error("phase `{phase}` agent `{label}`: {source}")]
    Template {
        phase: String,
        label: String,
        #[source]
        source: TemplateError,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    Running,
    Done,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStatus {
    Running,
    Done,
    Failed,
    Cancelled,
    /// Ran and answered; the answer never validated.
    Unverifiable,
    /// Never admitted: the run was cancelled before this agent started
    /// (0058 T8). Only ever set *before* an agent is recorded `Running`, so
    /// nothing in flight can be marked skipped.
    Skipped,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Running => "running",
            RunStatus::Done => "done",
            RunStatus::Failed => "failed",
            RunStatus::Cancelled => "cancelled",
        }
    }
}

impl AgentStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            AgentStatus::Running => "running",
            AgentStatus::Done => "done",
            AgentStatus::Failed => "failed",
            AgentStatus::Cancelled => "cancelled",
            AgentStatus::Unverifiable => "unverifiable",
            AgentStatus::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone)]
pub struct AgentRecord {
    pub id: String,
    pub label: String,
    pub status: AgentStatus,
    pub tokens: Option<u64>,
    pub started: Instant,
    pub settled: Option<Instant>,
    pub error: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PhaseSummary {
    pub title: String,
    pub agents: Vec<AgentRecord>,
}

/// What `/workflows` reads, live: phases → agents → status/tokens/timing.
#[derive(Debug, Clone)]
pub struct RunSummary {
    pub id: String,
    pub name: String,
    pub status: RunStatus,
    pub started: Instant,
    /// Wall clock at start, ms since the epoch — for display only.
    pub started_ms: u64,
    pub settled: Option<Instant>,
    pub phases: Vec<PhaseSummary>,
    pub error: Option<String>,
}

impl RunSummary {
    pub fn new(id: &str, plan: &Plan) -> Self {
        let started_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        RunSummary {
            id: id.to_string(),
            name: plan.name.clone(),
            status: RunStatus::Running,
            started: Instant::now(),
            started_ms,
            settled: None,
            phases: plan
                .titles()
                .map(|t| PhaseSummary {
                    title: t.to_string(),
                    agents: Vec::new(),
                })
                .collect(),
            error: None,
        }
    }

    fn records(&self) -> impl Iterator<Item = &AgentRecord> {
        self.phases.iter().flat_map(|p| p.agents.iter())
    }

    pub fn tokens(&self) -> u64 {
        self.records().filter_map(|r| r.tokens).sum()
    }

    /// `(started, settled-normally, failed)` — what the cancel/summary lines quote.
    pub fn counts(&self) -> (usize, usize, usize) {
        let started = self.records().count();
        let finished = self
            .records()
            .filter(|r| {
                matches!(
                    r.status,
                    AgentStatus::Done | AgentStatus::Failed | AgentStatus::Unverifiable
                )
            })
            .count();
        // Unverifiable counts as failed here: it settled without a value the
        // next phase can read, which is what this number is for.
        let failed = self
            .records()
            .filter(|r| matches!(r.status, AgentStatus::Failed | AgentStatus::Unverifiable))
            .count();
        (started, finished, failed)
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.settled
            .unwrap_or_else(Instant::now)
            .duration_since(self.started)
            .as_millis() as u64
    }

    /// The `workflows_report` wire shape.
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "status": self.status.as_str(),
            "started_ms": self.started_ms,
            "elapsed_ms": self.elapsed_ms(),
            "tokens": self.tokens(),
            "error": self.error,
            "phases": self.phases.iter().map(|p| json!({
                "title": p.title,
                "agents": p.agents.iter().map(|a| json!({
                    "id": a.id,
                    "label": a.label,
                    "status": a.status.as_str(),
                    "tokens": a.tokens,
                    "elapsed_ms": a.settled.unwrap_or_else(Instant::now).duration_since(a.started).as_millis() as u64,
                    "error": a.error,
                    "note": a.note,
                })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        })
    }

    fn record(&mut self, phase: &str, rec: AgentRecord) {
        if let Some(p) = self.phases.iter_mut().find(|p| p.title == phase) {
            p.agents.push(rec);
        }
    }

    fn settle(&mut self, id: &str, status: AgentStatus, reply: &AgentReply) {
        if let Some(r) = self
            .records_mut()
            .filter(|r| r.id == id && r.settled.is_none())
            .last()
        {
            r.status = status;
            r.tokens = reply.tokens;
            r.settled = Some(Instant::now());
            r.error = reply.value.as_ref().err().cloned();
            r.note = reply.note.clone();
        }
    }

    fn records_mut(&mut self) -> impl Iterator<Item = &mut AgentRecord> {
        self.phases.iter_mut().flat_map(|p| p.agents.iter_mut())
    }
}

/// The outcome plus every finished phase's output, so a partial result can be
/// written even when the run errored.
#[derive(Debug)]
pub struct RunOutcome {
    pub result: Result<Value, RunError>,
    pub phases: Vec<(String, Value)>,
}

/// Finished phases and `args`.
pub struct Scope {
    pub args: Value,
    pub phases: Vec<(String, Value)>,
}

impl Lookup for Scope {
    fn get(&self, root: &str) -> Option<&Value> {
        if root == "args" {
            return Some(&self.args);
        }
        self.phases
            .iter()
            .rev()
            .find(|(t, _)| t == root)
            .map(|(_, v)| v)
    }
}

/// One extra root over a base scope: `item`/`prev`, or an `until_quiet`
/// phase's own union so far.
struct Overlay<'a> {
    base: &'a dyn Lookup,
    names: [(&'a str, Option<&'a Value>); 2],
}

impl Lookup for Overlay<'_> {
    fn get(&self, root: &str) -> Option<&Value> {
        for (name, value) in self.names {
            if name == root {
                return value;
            }
        }
        self.base.get(root)
    }
}

struct Exec<'a> {
    plan: &'a Plan,
    run_id: &'a str,
    runner: &'a dyn AgentRunner,
    obs: &'a dyn Observer,
    cancel: CancellationToken,
    gate: Arc<Semaphore>,
    local: Semaphore,
    cap: usize,
    started: AtomicUsize,
    visit: AtomicUsize,
    summary: Arc<Mutex<RunSummary>>,
    journal: Arc<crate::journal::Journal>,
}

/// How many times a run may route between phases before it is called a
/// cycle. Generous — a review loop legitimately goes round — but bounded.
const MAX_ROUTE_JUMPS: usize = 32;

pub async fn run_plan(run: Run<'_>, runner: &dyn AgentRunner, obs: &dyn Observer) -> RunOutcome {
    let Run {
        plan,
        journal,
        args,
        run_id,
        limits,
        gate,
        cancel,
        summary,
    } = run;
    let errors = plan.errors();
    if !errors.is_empty() {
        finish(&summary, RunStatus::Failed, Some("invalid plan".into()));
        return RunOutcome {
            result: Err(RunError::Invalid(errors)),
            phases: Vec::new(),
        };
    }
    let width = plan
        .concurrency
        .map_or(limits.concurrency, |c| c.min(limits.concurrency))
        .max(1);
    let cap = plan
        .max_agents
        .map_or(limits.max_agents, |m| m.min(limits.max_agents));
    let exec = Exec {
        plan,
        run_id: &run_id,
        runner,
        obs,
        cancel: cancel.clone(),
        gate,
        local: Semaphore::new(width),
        cap,
        started: AtomicUsize::new(0),
        visit: AtomicUsize::new(1),
        summary: summary.clone(),
        journal,
    };
    let mut scope = Scope {
        args,
        phases: Vec::new(),
    };
    let result = exec.drive(&mut scope).await;
    let result = match result {
        Err(RunError::Cancelled { .. }) => {
            let (started, finished, _) = lock(&summary).counts();
            finish(&summary, RunStatus::Cancelled, None);
            Err(RunError::Cancelled { finished, started })
        }
        Err(e) => {
            finish(&summary, RunStatus::Failed, Some(e.to_string()));
            Err(e)
        }
        Ok(v) => {
            finish(&summary, RunStatus::Done, None);
            Ok(v)
        }
    };
    RunOutcome {
        result,
        phases: scope.phases,
    }
}

fn lock(summary: &Mutex<RunSummary>) -> std::sync::MutexGuard<'_, RunSummary> {
    summary
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn finish(summary: &Mutex<RunSummary>, status: RunStatus, error: Option<String>) {
    let mut s = lock(summary);
    s.status = status;
    s.settled = Some(Instant::now());
    s.error = error;
}

/// Placeholder; `run_plan` fills the counts once every in-flight agent settled.
const CANCELLED: RunError = RunError::Cancelled {
    finished: 0,
    started: 0,
};

impl Exec<'_> {
    async fn drive(&self, scope: &mut Scope) -> Result<Value, RunError> {
        // An index walk rather than an iterator: a `human_input` action can
        // route the run to another phase, which is the whole point of asking.
        let mut i = 0;
        let mut jumps = 0;
        let mut visits = vec![0usize; self.plan.phases.len()];
        while i < self.plan.phases.len() {
            let phase = &self.plan.phases[i];
            if self.cancel.is_cancelled() {
                return Err(CANCELLED);
            }
            visits[i] += 1;
            self.visit.store(visits[i], Ordering::SeqCst);
            let token = self.cancel.child_token();
            let mut goto: Option<&str> = None;
            let value = match phase.shape().expect("validated") {
                Shape::Parallel(agents) => {
                    self.parallel(phase, agents, &*scope, "0", &token).await?
                }
                Shape::Each { selector, stages } => {
                    self.each(phase, selector, stages, scope, &token).await?
                }
                Shape::UntilQuiet { cfg, agents } => {
                    self.until_quiet(phase, cfg, agents, scope, &token).await?
                }
                Shape::Human(cfg) => {
                    let (value, next) = self.human(phase, cfg).await?;
                    goto = next;
                    value
                }
            };
            // Last write wins, like every other phase result: a phase reached
            // twice reports what it said the second time.
            scope.phases.retain(|(t, _)| t != &phase.title);
            scope.phases.push((phase.title.clone(), value));
            match goto {
                Some(target) => {
                    jumps += 1;
                    if jumps > MAX_ROUTE_JUMPS {
                        return Err(RunError::RouteLoop {
                            max: MAX_ROUTE_JUMPS,
                        });
                    }
                    i = self
                        .plan
                        .phases
                        .iter()
                        .position(|p| p.title == target)
                        .expect("validated");
                }
                None => i += 1,
            }
        }
        match &self.plan.output {
            Some(sel) => Selector::parse(sel)
                .and_then(|s| s.eval(scope))
                .map_err(|source| RunError::Select {
                    phase: "output".into(),
                    source,
                }),
            None => Ok(scope
                .phases
                .last()
                .map(|(_, v)| v.clone())
                .unwrap_or(Value::Null)),
        }
    }

    /// One `human_input` step: collect the declared fields, then the choice.
    /// Returns the phase's value and where to go next.
    async fn human<'p>(
        &self,
        phase: &'p Phase,
        cfg: &'p HumanInput,
    ) -> Result<(Value, Option<&'p str>), RunError> {
        self.obs
            .note(&format!("{}: waiting for a human", phase.title));
        let asked = self.runner.ask_human(HumanQuestion {
            phase: phase.title.clone(),
            prompt: cfg.prompt.clone(),
            fields: cfg.fields.clone(),
            actions: cfg.actions.iter().map(|a| a.label.clone()).collect(),
            timeout: cfg.timeout_secs.map(std::time::Duration::from_secs),
        });
        let answer = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(CANCELLED),
            answer = asked => answer,
        };
        if self.cancel.is_cancelled() {
            return Err(CANCELLED);
        }
        // An unrecognized label is nobody's answer: route the timeout rather
        // than trusting a string this plan never offered.
        let chosen = answer
            .action
            .as_deref()
            .and_then(|label| cfg.actions.iter().find(|a| a.label == label));
        match chosen {
            Some(action) => Ok((
                json!({"action": action.label, "fields": answer.fields, "timed_out": false}),
                action.next.as_deref(),
            )),
            None => match &cfg.on_timeout {
                Some(target) => Ok((
                    json!({"action": Value::Null, "fields": answer.fields, "timed_out": true}),
                    Some(target.as_str()),
                )),
                None => Err(RunError::NoAnswer {
                    phase: phase.title.clone(),
                }),
            },
        }
    }

    /// Every agent at once; values in listed order, `null` for a failure.
    async fn parallel(
        &self,
        phase: &Phase,
        agents: &[AgentSpec],
        scope: &dyn Lookup,
        n: &str,
        cancel: &CancellationToken,
    ) -> Result<Value, RunError> {
        let needed = agents.iter().map(spec_agents).sum();
        self.room_for(phase, needed)?;
        let values = gather(
            cancel,
            agents
                .iter()
                .map(|spec| self.agent(phase, spec, scope, n, cancel)),
        )
        .await?;
        Ok(Value::Array(values))
    }

    fn room_for(&self, phase: &Phase, needed: usize) -> Result<(), RunError> {
        if self.journal.is_empty() && self.started.load(Ordering::SeqCst) + needed > self.cap {
            return Err(RunError::AgentCap {
                phase: phase.title.clone(),
                cap: self.cap,
            });
        }
        Ok(())
    }

    /// Per-item pipelines, no barrier: item B can be in stage 2 while item A
    /// is still in stage 1. A `null` stage short-circuits the item's rest.
    async fn each(
        &self,
        phase: &Phase,
        selector: &str,
        stages: &[AgentSpec],
        scope: &Scope,
        cancel: &CancellationToken,
    ) -> Result<Value, RunError> {
        let select_err = |source| RunError::Select {
            phase: phase.title.clone(),
            source,
        };
        let sel = Selector::parse(selector).map_err(select_err)?;
        let items = match sel.eval(scope).map_err(select_err)? {
            Value::Array(items) => items,
            other => {
                return Err(select_err(SelectError::Eval {
                    selector: selector.to_string(),
                    message: format!(
                        "`each` needs an array, found {}",
                        crate::select::kind(&other)
                    ),
                }))
            }
        };
        if items.is_empty() {
            self.obs.note(&format!(
                "phase `{}`: `each = \"{selector}\"` selected nothing — skipped",
                phase.title
            ));
            return Ok(Value::Array(Vec::new()));
        }
        self.room_for(phase, items.len() * spec_agents(&stages[0]))?;
        let pipelines = items.iter().enumerate().map(|(i, item)| async move {
            let mut prev: Option<Value> = None;
            for (si, stage) in stages.iter().enumerate() {
                let sc = Overlay {
                    base: scope,
                    names: [("item", Some(item)), ("prev", prev.as_ref())],
                };
                let n = if stages.len() == 1 {
                    i.to_string()
                } else {
                    format!("{i}.{si}")
                };
                let v = self.agent(phase, stage, &sc, &n, cancel).await?;
                if v.is_null() {
                    return Ok(Value::Null);
                }
                prev = Some(v);
            }
            Ok(prev.unwrap_or(Value::Null))
        });
        let values = gather(cancel, pipelines).await?;
        Ok(Value::Array(values))
    }

    /// Rounds of the phase's agents until `rounds` consecutive rounds add no
    /// new key, or `max_rounds`. The union so far is visible as `{{Title}}`.
    async fn until_quiet(
        &self,
        phase: &Phase,
        cfg: &UntilQuiet,
        agents: &[AgentSpec],
        scope: &Scope,
        cancel: &CancellationToken,
    ) -> Result<Value, RunError> {
        let keys: Vec<Vec<&str>> = cfg
            .key
            .split(',')
            .map(|k| k.trim().split('.').collect())
            .collect();
        let mut union: Vec<Value> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut quiet = 0;
        let mut rounds = 0;
        for round in 0..cfg.max_rounds {
            rounds = round + 1;
            let so_far = Value::Array(union.clone());
            let sc = Overlay {
                base: scope,
                names: [(&phase.title, Some(&so_far)), ("", None)],
            };
            let Value::Array(values) = self
                .parallel(phase, agents, &sc, &round.to_string(), cancel)
                .await?
            else {
                unreachable!()
            };
            let mut added = 0;
            for element in values.into_iter().flat_map(flatten) {
                if seen.insert(key_of(&element, &keys)) {
                    union.push(element);
                    added += 1;
                }
            }
            if added == 0 {
                quiet += 1;
                if quiet >= cfg.rounds {
                    break;
                }
            } else {
                quiet = 0;
            }
        }
        self.obs.note(&format!(
            "phase `{}`: {} rounds, {} distinct elements",
            phase.title,
            rounds,
            union.len()
        ));
        Ok(Value::Array(union))
    }

    /// One spec: a single agent, or `votes` identical ones decided by majority.
    async fn agent(
        &self,
        phase: &Phase,
        spec: &AgentSpec,
        scope: &dyn Lookup,
        n: &str,
        cancel: &CancellationToken,
    ) -> Result<Value, RunError> {
        let Some(votes) = spec.votes.filter(|v| *v > 1) else {
            return self.dispatch(phase, spec, scope, n, cancel).await;
        };
        let replies = gather(
            cancel,
            (0..votes).map(|v| {
                let n = format!("{n}.{v}");
                async move { self.dispatch(phase, spec, scope, &n, cancel).await }
            }),
        )
        .await?;
        let accept = spec.accept.as_deref().unwrap_or_default();
        let path: Vec<&str> = accept.split('.').collect();
        let yes = replies
            .iter()
            .filter(|v| truthy(field(v, &path).unwrap_or(&Value::Null)))
            .count();
        Ok(json!({ "accepted": yes * 2 > votes, "votes": replies }))
    }

    /// Start one agent: render, count against the cap, take both permits,
    /// Record an agent the cancel reached before it ever ran. Settled on
    /// arrival: it has no duration to report and never will.
    fn skip(&self, phase: &str, id: &str, label: &str) -> RunError {
        lock(&self.summary).record(
            phase,
            AgentRecord {
                id: id.to_string(),
                label: label.to_string(),
                status: AgentStatus::Skipped,
                tokens: None,
                started: Instant::now(),
                settled: Some(Instant::now()),
                error: None,
                note: None,
            },
        );
        CANCELLED
    }

    /// run, record. `null` for any failure — the run continues.
    async fn dispatch(
        &self,
        phase: &Phase,
        spec: &AgentSpec,
        scope: &dyn Lookup,
        n: &str,
        cancel: &CancellationToken,
    ) -> Result<Value, RunError> {
        let render = |text: &str| {
            Template::parse(text)
                .and_then(|t| t.render(scope))
                .map_err(|source| RunError::Template {
                    phase: phase.title.clone(),
                    label: spec.label.clone(),
                    source,
                })
        };
        let label = render(&spec.label)?;
        let prompt = render(&spec.prompt)?;
        let id = match self.visit.load(Ordering::SeqCst) {
            visit if visit > 1 => format!("{}:{}:{label}:{n}@{visit}", self.run_id, phase.title),
            _ => format!("{}:{}:{label}:{n}", self.run_id, phase.title),
        };
        // Cancelled before admission: recorded `Skipped`, not dropped. A
        // summary that simply omits four of six agents cannot be read — the
        // human cannot tell "never started" from "lost".
        if cancel.is_cancelled() {
            return Err(self.skip(&phase.title, &id, &label));
        }
        // Run width first, then the process gate: a queued run never holds a
        // gate slot it cannot use yet.
        let _local = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(self.skip(&phase.title, &id, &label)),
            p = self.local.acquire() => p.expect("never closed"),
        };
        let _gate = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(self.skip(&phase.title, &id, &label)),
            p = self.gate.acquire() => p.expect("never closed"),
        };
        let req = AgentRequest {
            id: id.clone(),
            phase: phase.title.clone(),
            label: label.clone(),
            prompt,
            schema: spec.schema.clone(),
            agent: spec.agent.clone(),
            model: spec.model.clone(),
            effort: spec.effort,
            isolation: spec.isolation,
            max_turns: spec.max_turns,
        };
        // A call whose content is unchanged from an earlier run replays from
        // the journal (0058 T10) — no agent starts, and no permit is held
        // for one. Recorded `Done` so the summary accounts for it.
        let key =
            crate::journal::content_key(&phase.title, &label, &req.prompt, req.schema.as_ref());
        if let Some(cached) = self.journal.take(&key) {
            let reply = AgentReply {
                value: Ok(cached),
                tokens: None,
                note: Some("replayed from the run journal".into()),
                unverifiable: false,
            };
            lock(&self.summary).record(
                &phase.title,
                AgentRecord {
                    id: id.clone(),
                    label: label.clone(),
                    status: AgentStatus::Done,
                    tokens: None,
                    started: Instant::now(),
                    settled: Some(Instant::now()),
                    error: None,
                    note: reply.note.clone(),
                },
            );
            self.obs.finished(&id, true, None).await;
            return Ok(reply.value.unwrap_or(Value::Null));
        }
        if self.started.fetch_add(1, Ordering::SeqCst) >= self.cap {
            return Err(RunError::AgentCap {
                phase: phase.title.clone(),
                cap: self.cap,
            });
        }
        lock(&self.summary).record(
            &phase.title,
            AgentRecord {
                id: id.clone(),
                label: label.clone(),
                status: AgentStatus::Running,
                tokens: None,
                started: Instant::now(),
                settled: None,
                error: None,
                note: None,
            },
        );
        self.obs.started(&id, &phase.title, &label).await;
        let reply = self.runner.run(req, cancel.child_token()).await;
        let status = match (&reply.value, cancel.is_cancelled(), reply.unverifiable) {
            (Ok(_), ..) => AgentStatus::Done,
            (Err(_), true, _) => AgentStatus::Cancelled,
            (Err(_), false, true) => AgentStatus::Unverifiable,
            (Err(_), false, false) => AgentStatus::Failed,
        };
        lock(&self.summary).settle(&id, status, &reply);
        self.journal.record(
            &key,
            status.as_str(),
            reply.value.as_ref().unwrap_or(&Value::Null),
        );
        self.obs
            .finished(&id, reply.value.is_ok(), reply.tokens)
            .await;
        if cancel.is_cancelled() {
            return Err(CANCELLED);
        }
        Ok(reply.value.unwrap_or(Value::Null))
    }
}

fn spec_agents(spec: &AgentSpec) -> usize {
    spec.votes.filter(|v| *v > 1).unwrap_or(1)
}

async fn gather<F>(
    cancel: &CancellationToken,
    calls: impl IntoIterator<Item = F>,
) -> Result<Vec<Value>, RunError>
where
    F: std::future::Future<Output = Result<Value, RunError>>,
{
    let first: Mutex<Option<RunError>> = Mutex::new(None);
    let results = join_all(calls.into_iter().map(|call| async {
        let result = call.await;
        if let Err(e) = &result {
            if !matches!(e, RunError::Cancelled { .. }) {
                first
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get_or_insert_with(|| e.clone());
                cancel.cancel();
            }
        }
        result
    }))
    .await;
    if let Some(e) = first
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        return Err(e);
    }
    results.into_iter().collect()
}

/// An `until_quiet` value's elements: an array spreads (nulls dropped), a
/// `null` agent contributes nothing, anything else is one element.
fn flatten(v: Value) -> Vec<Value> {
    match v {
        Value::Null => Vec::new(),
        Value::Array(items) => items.into_iter().filter(|i| !i.is_null()).collect(),
        other => vec![other],
    }
}

fn field<'a>(v: &'a Value, path: &[&str]) -> Option<&'a Value> {
    path.iter().try_fold(
        v,
        |cur, k| if k.is_empty() { Some(cur) } else { cur.get(*k) },
    )
}

/// Dedup key: each field path's compact JSON, joined; a missing field is `null`.
fn key_of(element: &Value, keys: &[Vec<&str>]) -> String {
    keys.iter()
        .map(|path| field(element, path).unwrap_or(&Value::Null).to_string())
        .collect::<Vec<_>>()
        .join("\u{1f}")
}

/// JS truthiness: `false`, `null`, `0`, `""` are false; arrays and objects are true.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::time::Duration;

    type Script = Box<dyn Fn(&AgentRequest) -> Result<Value, String> + Send + Sync>;

    /// Scripted runner: a closure answers by request, every answer costs 100
    /// tokens, and the high-water mark of concurrent runs is recorded.
    pub(crate) struct FakeRunner {
        script: Script,
        pub seen: Mutex<Vec<AgentRequest>>,
        running: AtomicUsize,
        pub max_seen: AtomicUsize,
        delay: Duration,
        /// Per-label order of arrival, for pipelining assertions.
        pub order: Mutex<Vec<String>>,
    }

    impl FakeRunner {
        pub(crate) fn new(
            script: impl Fn(&AgentRequest) -> Result<Value, String> + Send + Sync + 'static,
        ) -> Self {
            FakeRunner {
                script: Box::new(script),
                seen: Mutex::new(Vec::new()),
                running: AtomicUsize::new(0),
                max_seen: AtomicUsize::new(0),
                delay: Duration::ZERO,
                order: Mutex::new(Vec::new()),
            }
        }
        pub(crate) fn delay(mut self, d: Duration) -> Self {
            self.delay = d;
            self
        }
        pub(crate) fn labels(&self) -> Vec<String> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .map(|r| r.label.clone())
                .collect()
        }
    }

    impl AgentRunner for FakeRunner {
        fn run(&self, req: AgentRequest, cancel: CancellationToken) -> BoxFuture<'_, AgentReply> {
            Box::pin(async move {
                let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_seen.fetch_max(now, Ordering::SeqCst);
                self.order.lock().unwrap().push(req.label.clone());
                let value = (self.script)(&req);
                self.seen.lock().unwrap().push(req);
                let value = tokio::select! {
                    _ = cancel.cancelled() => Err("cancelled".to_string()),
                    _ = tokio::time::sleep(self.delay) => value,
                };
                self.running.fetch_sub(1, Ordering::SeqCst);
                AgentReply {
                    value,
                    tokens: Some(100),
                    note: None,
                    unverifiable: false,
                }
            })
        }
    }

    /// Records every observer call.
    #[derive(Default)]
    pub(crate) struct Recorder {
        pub events: Mutex<Vec<String>>,
    }

    impl Observer for Recorder {
        fn started<'a>(&'a self, id: &'a str, phase: &'a str, label: &'a str) -> BoxFuture<'a, ()> {
            self.events
                .lock()
                .unwrap()
                .push(format!("start {id} [{phase}/{label}]"));
            Box::pin(std::future::ready(()))
        }
        fn finished<'a>(&'a self, id: &'a str, ok: bool, tokens: Option<u64>) -> BoxFuture<'a, ()> {
            self.events
                .lock()
                .unwrap()
                .push(format!("done {id} ok={ok} tok={tokens:?}"));
            Box::pin(std::future::ready(()))
        }
        fn note(&self, text: &str) {
            self.events.lock().unwrap().push(format!("note {text}"));
        }
    }

    pub(crate) fn plan(json: Value) -> Plan {
        let p = Plan::from_json(json).unwrap();
        assert!(p.errors().is_empty(), "{:?}", p.errors());
        p
    }

    pub(crate) struct Harness {
        pub limits: Limits,
        pub gate: Arc<Semaphore>,
        pub cancel: CancellationToken,
        pub args: Value,
        pub journal: Arc<crate::journal::Journal>,
    }

    impl Default for Harness {
        fn default() -> Self {
            Harness {
                limits: Limits {
                    concurrency: 8,
                    max_agents: 1000,
                },
                gate: Arc::new(Semaphore::new(8)),
                cancel: CancellationToken::new(),
                args: json!({}),
                journal: Arc::new(crate::journal::Journal::disabled()),
            }
        }
    }

    impl Harness {
        pub(crate) async fn run(
            &self,
            plan: &Plan,
            runner: &dyn AgentRunner,
            obs: &dyn Observer,
        ) -> (RunOutcome, Arc<Mutex<RunSummary>>) {
            let summary = Arc::new(Mutex::new(RunSummary::new("r1", plan)));
            let out = run_plan(
                Run {
                    plan,
                    journal: self.journal.clone(),
                    args: self.args.clone(),
                    run_id: "r1".into(),
                    limits: self.limits,
                    gate: self.gate.clone(),
                    cancel: self.cancel.clone(),
                    summary: summary.clone(),
                },
                runner,
                obs,
            )
            .await;
            (out, summary)
        }
    }

    fn by_label(req: &AgentRequest) -> Result<Value, String> {
        match req.label.as_str() {
            "fail" => Err("refused".into()),
            l => Ok(json!({"label": l, "prompt": req.prompt})),
        }
    }

    #[tokio::test]
    async fn parallel_values_keep_listed_order_with_null_for_a_failure() {
        let plan = plan(json!({"name": "p", "phases": [{"title": "A", "agents": [
            {"label": "one", "prompt": "p1 {{args.x}}"},
            {"label": "fail", "prompt": "p2"},
            {"label": "two", "prompt": "p3"}
        ]}]}));
        let runner = FakeRunner::new(by_label).delay(Duration::from_millis(5));
        let obs = Recorder::default();
        let h = Harness {
            args: json!({"x": 42}),
            ..Default::default()
        };
        let (out, summary) = h.run(&plan, &runner, &obs).await;
        let v = out.result.unwrap();
        assert_eq!(v[0]["prompt"], "p1 42");
        assert!(v[1].is_null());
        assert_eq!(v[2]["label"], "two");
        assert_eq!(out.phases, vec![("A".to_string(), v)]);
        let s = lock(&summary);
        assert_eq!(s.status, RunStatus::Done);
        assert_eq!(s.counts(), (3, 3, 1));
        assert_eq!(s.tokens(), 300);
        assert!(s.settled.is_some());
        let rec = &s.phases[0].agents[1];
        assert_eq!(
            (rec.status, rec.error.as_deref()),
            (AgentStatus::Failed, Some("refused"))
        );
        let events = obs.events.lock().unwrap().clone();
        let ids: HashSet<&str> = events
            .iter()
            .filter_map(|e| e.strip_prefix("start "))
            .map(|e| e.split(' ').next().unwrap())
            .collect();
        assert_eq!(ids.len(), 3, "distinct ids: {events:?}");
        assert!(ids.contains("r1:A:one:0"));
        assert!(
            events
                .iter()
                .any(|e| e == "done r1:A:fail:0 ok=false tok=Some(100)"),
            "{events:?}"
        );
        assert_eq!(runner.max_seen.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn the_run_width_is_the_smaller_of_plan_and_gate() {
        let six = json!({"name": "p", "concurrency": 2, "phases": [{"title": "A", "agents": (0..6).map(|i| json!({"label": format!("a{i}"), "prompt": "p"})).collect::<Vec<_>>()}]});
        let plan = plan(six);
        let runner = FakeRunner::new(by_label).delay(Duration::from_millis(20));
        let h = Harness::default();
        h.run(&plan, &runner, &Silent).await.0.result.unwrap();
        assert_eq!(
            runner.max_seen.load(Ordering::SeqCst),
            2,
            "plan.concurrency lowers the width"
        );

        // The gate wins when the plan asks for more than it allows.
        let mut wide = plan.clone();
        wide.concurrency = Some(100);
        let runner = FakeRunner::new(by_label).delay(Duration::from_millis(20));
        let h = Harness {
            limits: Limits {
                concurrency: 3,
                max_agents: 1000,
            },
            gate: Arc::new(Semaphore::new(3)),
            ..Default::default()
        };
        h.run(&wide, &runner, &Silent).await.0.result.unwrap();
        assert_eq!(
            runner.max_seen.load(Ordering::SeqCst),
            3,
            "a plan can never raise the width"
        );
    }

    #[tokio::test]
    async fn max_agents_is_a_run_error_never_a_silent_truncation() {
        let plan = plan(
            json!({"name": "p", "max_agents": 2, "phases": [{"title": "A", "agents": [
                {"label": "a", "prompt": "p"}, {"label": "b", "prompt": "p"}, {"label": "c", "prompt": "p"}
            ]}]}),
        );
        let runner = FakeRunner::new(by_label);
        let (out, summary) = Harness::default().run(&plan, &runner, &Silent).await;
        let err = out.result.unwrap_err();
        assert_eq!(
            err,
            RunError::AgentCap {
                phase: "A".into(),
                cap: 2
            }
        );
        assert_eq!(lock(&summary).status, RunStatus::Failed);
        assert!(lock(&summary)
            .error
            .as_deref()
            .unwrap()
            .contains("max_agents"));

        // During growth: an until_quiet phase that never goes quiet hits the cap live.
        let plan = self::plan(
            json!({"name": "p", "max_agents": 3, "phases": [{"title": "F", "until_quiet": {"rounds": 2, "max_rounds": 50, "key": "n"}, "agents": [{"label": "f", "prompt": "{{F}}"}]}]}),
        );
        let counter = AtomicUsize::new(0);
        let runner =
            FakeRunner::new(move |_| Ok(json!([{"n": counter.fetch_add(1, Ordering::SeqCst)}])));
        let (out, _) = Harness::default().run(&plan, &runner, &Silent).await;
        assert_eq!(
            out.result.unwrap_err(),
            RunError::AgentCap {
                phase: "F".into(),
                cap: 3
            }
        );
        assert_eq!(runner.labels().len(), 3);
    }

    fn journal_in(dir: &std::path::Path) -> Harness {
        Harness {
            journal: Arc::new(crate::journal::Journal::load(dir)),
            ..Default::default()
        }
    }

    fn never_called() -> FakeRunner {
        FakeRunner::new(|req| panic!("no agent should start on resume: {}", req.label))
    }

    fn sorted(values: &Value) -> Vec<String> {
        let mut out: Vec<String> = values
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.to_string())
            .collect();
        out.sort();
        out
    }

    #[tokio::test]
    async fn three_votes_replay_three_stored_answers() {
        let dir = tempfile::tempdir().unwrap();
        let plan = plan(
            json!({"name": "p", "phases": [{"title": "Check", "agents": [
                {"label": "judge", "prompt": "is it real?", "votes": 3, "accept": "ok", "schema": {"type": "object"}}
            ]}]}),
        );
        let answers = [
            json!({"ok": true}),
            json!({"ok": false}),
            json!({"ok": false}),
        ];
        let counter = AtomicUsize::new(0);
        let runner =
            FakeRunner::new(move |_| Ok(answers[counter.fetch_add(1, Ordering::SeqCst)].clone()));
        let first = journal_in(dir.path()).run(&plan, &runner, &Silent).await.0;
        let first = first.result.unwrap();
        assert_eq!(first[0]["accepted"], json!(false));

        let (out, _) = journal_in(dir.path())
            .run(&plan, &never_called(), &Silent)
            .await;
        let v = out.result.unwrap();
        assert_eq!(v[0]["accepted"], json!(false));
        assert_eq!(
            sorted(&v[0]["votes"]),
            vec![
                r#"{"ok":false}"#.to_string(),
                r#"{"ok":false}"#.to_string(),
                r#"{"ok":true}"#.to_string()
            ]
        );
    }

    #[tokio::test]
    async fn until_quiet_rounds_replay_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let plan = plan(json!({"name": "p", "phases": [{"title": "F",
            "until_quiet": {"rounds": 1, "max_rounds": 10, "key": "n"},
            "agents": [{"label": "find", "prompt": "find things"}]}]}));
        let answers = [json!([{"n": "a"}]), json!([{"n": "b"}]), json!([])];
        let counter = AtomicUsize::new(0);
        let runner =
            FakeRunner::new(move |_| Ok(answers[counter.fetch_add(1, Ordering::SeqCst)].clone()));
        let first = journal_in(dir.path()).run(&plan, &runner, &Silent).await.0;
        assert_eq!(first.result.unwrap(), json!([{"n": "a"}, {"n": "b"}]));
        assert_eq!(runner.labels().len(), 3);

        let obs = Recorder::default();
        let (out, _) = journal_in(dir.path())
            .run(&plan, &never_called(), &obs)
            .await;
        assert_eq!(out.result.unwrap(), json!([{"n": "a"}, {"n": "b"}]));
        let events = obs.events.lock().unwrap().clone();
        assert!(
            events
                .iter()
                .any(|e| e == "note phase `F`: 3 rounds, 2 distinct elements"),
            "{events:?}"
        );
        assert!(
            !events.iter().any(|e| e.starts_with("start ")),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn a_partly_recorded_vote_runs_only_the_missing_one() {
        let dir = tempfile::tempdir().unwrap();
        let key = crate::journal::content_key(
            "Check",
            "judge",
            "is it real?",
            Some(&json!({"type": "object"})),
        );
        {
            let j = crate::journal::Journal::load(dir.path());
            j.record(&key, "done", &json!({"ok": true}));
            j.record(&key, "done", &json!({"ok": true}));
        }
        let plan = plan(
            json!({"name": "p", "phases": [{"title": "Check", "agents": [
                {"label": "judge", "prompt": "is it real?", "votes": 3, "accept": "ok", "schema": {"type": "object"}}
            ]}]}),
        );
        let runner = FakeRunner::new(|_| Ok(json!({"ok": false})));
        let (out, _) = journal_in(dir.path()).run(&plan, &runner, &Silent).await;
        let v = out.result.unwrap();
        assert_eq!(runner.labels(), vec!["judge".to_string()]);
        assert_eq!(v[0]["accepted"], json!(true));
        assert_eq!(
            sorted(&v[0]["votes"]),
            vec![
                r#"{"ok":false}"#.to_string(),
                r#"{"ok":true}"#.to_string(),
                r#"{"ok":true}"#.to_string()
            ]
        );
    }

    #[tokio::test]
    async fn replayed_calls_do_not_count_against_max_agents() {
        let dir = tempfile::tempdir().unwrap();
        {
            let j = crate::journal::Journal::load(dir.path());
            for label in ["a", "b"] {
                let key = crate::journal::content_key("A", label, "p", None);
                j.record(&key, "done", &json!(label));
            }
        }
        let plan = plan(
            json!({"name": "p", "max_agents": 1, "phases": [{"title": "A", "agents": [
                {"label": "a", "prompt": "p"}, {"label": "b", "prompt": "p"}, {"label": "c", "prompt": "p"}
            ]}]}),
        );
        let runner = FakeRunner::new(|_| Ok(json!("c")));
        let (out, _) = journal_in(dir.path()).run(&plan, &runner, &Silent).await;
        assert_eq!(out.result.unwrap(), json!(["a", "b", "c"]));
        assert_eq!(runner.labels(), vec!["c".to_string()]);
    }

    #[tokio::test]
    async fn cancel_stops_scheduling_and_interrupts_in_flight_agents() {
        let plan = plan(json!({"name": "p", "phases": [
            {"title": "A", "agents": [{"label": "slow1", "prompt": "p"}, {"label": "slow2", "prompt": "p"}]},
            {"title": "B", "agents": [{"label": "never", "prompt": "p"}]}
        ]}));
        let runner = FakeRunner::new(by_label).delay(Duration::from_secs(30));
        let h = Harness::default();
        let cancel = h.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel.cancel();
        });
        let started = Instant::now();
        let (out, summary) = h.run(&plan, &runner, &Silent).await;
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "in-flight agents were not interrupted"
        );
        assert_eq!(
            out.result.unwrap_err(),
            RunError::Cancelled {
                finished: 0,
                started: 2
            }
        );
        assert_eq!(
            runner.labels(),
            ["slow1", "slow2"],
            "phase B never scheduled"
        );
        let s = lock(&summary);
        assert_eq!(s.status, RunStatus::Cancelled);
        assert!(s.phases[0]
            .agents
            .iter()
            .all(|a| a.status == AgentStatus::Cancelled));
        assert!(out.phases.is_empty());
    }

    #[tokio::test]
    async fn each_pipelines_items_without_a_barrier_and_short_circuits_on_null() {
        let plan = plan(json!({"name": "p", "phases": [
            {"title": "Find", "agents": [{"label": "lister", "prompt": "list"}]},
            {"title": "Check", "each": "Find[0].items[*]", "stages": [
                {"label": "s1:{{item.file}}", "prompt": "first {{item.file}}"},
                {"label": "s2:{{item.file}}", "prompt": "second {{item.file}} after {{prev.stage}}"}
            ]}
        ]}));
        let runner = FakeRunner::new(|req: &AgentRequest| match req.label.as_str() {
            "lister" => Ok(json!({"items": [{"file": "a"}, {"file": "b"}, {"file": "bad"}]})),
            "s1:bad" => Err("refused".into()),
            l => Ok(json!({"stage": l, "prompt": req.prompt})),
        });
        let runner = runner.delay(Duration::from_millis(10));
        let obs = Recorder::default();
        let (out, _) = Harness::default().run(&plan, &runner, &obs).await;
        let v = out.result.unwrap();
        assert_eq!(v[0]["stage"], "s2:a");
        assert_eq!(v[0]["prompt"], "second a after s1:a");
        assert_eq!(v[1]["stage"], "s2:b");
        assert!(v[2].is_null(), "a null stage short-circuits the item: {v}");
        let labels = runner.labels();
        assert!(
            !labels.contains(&"s2:bad".to_string()),
            "stage 2 must not run after a null: {labels:?}"
        );
        // No-barrier pipelining is pinned by `each_has_no_barrier_between_stages`;
        // here the ids must at least be distinct per item and stage.
        let events = obs.events.lock().unwrap().clone();
        let starts: Vec<&str> = events
            .iter()
            .filter_map(|e| e.strip_prefix("start "))
            .collect();
        assert!(
            starts.iter().any(|s| s.starts_with("r1:Check:s1:a:0.0 ")),
            "{starts:?}"
        );
        assert!(
            starts.iter().any(|s| s.starts_with("r1:Check:s2:b:1.1 ")),
            "{starts:?}"
        );
    }

    #[tokio::test]
    async fn each_has_no_barrier_between_stages() {
        // Width 2. Item a's stage 1 blocks until it sees item b reach stage 2
        // — only possible if b is not waiting on a barrier behind a.
        let plan = plan(json!({"name": "p", "phases": [
            {"title": "Check", "each": "args.items", "stages": [
                {"label": "s1:{{item}}", "prompt": "p"},
                {"label": "s2:{{item}}", "prompt": "p"}
            ]}
        ]}));
        struct Gate(std::sync::Arc<tokio::sync::Notify>, AtomicUsize);
        impl AgentRunner for Gate {
            fn run(
                &self,
                req: AgentRequest,
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, AgentReply> {
                Box::pin(async move {
                    if req.label == "s1:a" {
                        tokio::time::timeout(Duration::from_secs(5), self.0.notified())
                            .await
                            .expect("item b never reached stage 2: stages are barriered");
                    }
                    if req.label == "s2:b" {
                        self.0.notify_one();
                    }
                    self.1.fetch_add(1, Ordering::SeqCst);
                    AgentReply {
                        value: Ok(json!(req.label)),
                        tokens: None,
                        note: None,
                        unverifiable: false,
                    }
                })
            }
        }
        let runner = Gate(Arc::new(tokio::sync::Notify::new()), AtomicUsize::new(0));
        let h = Harness {
            args: json!({"items": ["a", "b"]}),
            ..Default::default()
        };
        let (out, _) = h.run(&plan, &runner, &Silent).await;
        assert_eq!(out.result.unwrap(), json!(["s2:a", "s2:b"]));
        assert_eq!(runner.1.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn an_empty_each_selection_is_a_noted_noop() {
        let plan = plan(json!({"name": "p", "phases": [
            {"title": "Check", "each": "args.items", "stages": [{"label": "s", "prompt": "{{item}}"}]}
        ]}));
        let runner = FakeRunner::new(by_label);
        let obs = Recorder::default();
        let h = Harness {
            args: json!({"items": []}),
            ..Default::default()
        };
        let (out, _) = h.run(&plan, &runner, &obs).await;
        assert_eq!(out.result.unwrap(), json!([]));
        assert!(runner.labels().is_empty());
        let events = obs.events.lock().unwrap().clone();
        assert!(
            events.iter().any(|e| e.contains("selected nothing")),
            "{events:?}"
        );

        // A selector that misses is a run error naming the phase and path.
        let h = Harness {
            args: json!({"nope": 1}),
            ..Default::default()
        };
        let (out, summary) = h.run(&plan, &runner, &obs).await;
        let err = out.result.unwrap_err().to_string();
        assert!(
            err.starts_with("phase `Check`: selector `args.items`"),
            "{err}"
        );
        assert_eq!(lock(&summary).status, RunStatus::Failed);
        let h = Harness {
            args: json!({"items": "not an array"}),
            ..Default::default()
        };
        let err = h
            .run(&plan, &runner, &obs)
            .await
            .0
            .result
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("`each` needs an array, found a string"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn votes_decide_by_majority_and_a_null_vote_is_a_no() {
        let plan = plan(json!({"name": "p", "phases": [{"title": "V", "agents": [
            {"label": "yes", "prompt": "p", "votes": 3, "accept": "verdict.real", "schema": {"type": "object"}},
            {"label": "tie", "prompt": "p", "votes": 3, "accept": "real", "schema": {"type": "object"}}
        ]}]}));
        let n = AtomicUsize::new(0);
        let runner = FakeRunner::new(move |req: &AgentRequest| {
            let i = n.fetch_add(1, Ordering::SeqCst);
            match req.label.as_str() {
                // 2 of 3 yes → accepted (the third is a failure → null → no).
                "yes" if req.id.ends_with(".2") => Err("refused".into()),
                "yes" => Ok(json!({"verdict": {"real": true}})),
                // 1 yes, 1 no, 1 null → not accepted.
                "tie" if req.id.ends_with(".0") => Ok(json!({"real": 1})),
                "tie" if req.id.ends_with(".1") => Ok(json!({"real": ""})),
                _ => Err(format!("refused {i}")),
            }
        });
        let (out, summary) = Harness::default().run(&plan, &runner, &Silent).await;
        let v = out.result.unwrap();
        assert_eq!(v[0]["accepted"], true);
        assert_eq!(v[0]["votes"].as_array().unwrap().len(), 3);
        assert!(v[0]["votes"][2].is_null());
        assert_eq!(v[1]["accepted"], false);
        let ids: Vec<String> = lock(&summary).phases[0]
            .agents
            .iter()
            .map(|a| a.id.clone())
            .collect();
        assert_eq!(ids.len(), 6);
        assert!(
            ids.contains(&"r1:V:yes:0.0".to_string()) && ids.contains(&"r1:V:tie:0.2".to_string()),
            "{ids:?}"
        );
    }

    #[tokio::test]
    async fn until_quiet_stops_after_quiet_rounds_dedups_by_composite_key_and_sees_the_union() {
        let plan = plan(
            json!({"name": "p", "phases": [{"title": "Find", "until_quiet": {"rounds": 2, "max_rounds": 10, "key": "file,line"}, "agents": [
                {"label": "f1", "prompt": "so far: {{Find}}"},
                {"label": "f2", "prompt": "so far: {{Find}}"}
            ]}]}),
        );
        let round = Arc::new(AtomicUsize::new(0));
        let seen_round = round.clone();
        let runner = FakeRunner::new(move |req: &AgentRequest| {
            let r: usize = req.id.rsplit(':').next().unwrap().parse().unwrap();
            seen_round.fetch_max(r, Ordering::SeqCst);
            Ok(match (r, req.label.as_str()) {
                (0, "f1") => json!([{"file": "a", "line": 1}, {"file": "a", "line": 2}]),
                (0, "f2") => json!([{"file": "a", "line": 1, "extra": "dup"}]),
                (1, "f1") => json!([{"file": "b", "line": 1}]),
                (1, "f2") => json!({"file": "a", "line": 2, "non-array": "one element"}),
                // Rounds 2 and 3 add nothing → quiet twice → stop at 4 rounds.
                _ => json!([{"file": "a", "line": 1}]),
            })
        });
        let obs = Recorder::default();
        let (out, _) = Harness::default().run(&plan, &runner, &obs).await;
        let v = out.result.unwrap();
        assert_eq!(
            v,
            json!([{"file": "a", "line": 1}, {"file": "a", "line": 2}, {"file": "b", "line": 1}]),
            "first-seen order, dedup by key"
        );
        assert_eq!(round.load(Ordering::SeqCst), 3, "rounds 0..=3 ran");
        let seen = runner.seen.lock().unwrap();
        let r1 = seen.iter().find(|r| r.id == "r1:Find:f1:1").unwrap();
        assert_eq!(
            r1.prompt,
            r#"so far: [{"file":"a","line":1},{"file":"a","line":2}]"#
        );
        let events = obs.events.lock().unwrap().clone();
        assert!(
            events
                .iter()
                .any(|e| e == "note phase `Find`: 4 rounds, 3 distinct elements"),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn until_quiet_respects_max_rounds() {
        let plan = plan(
            json!({"name": "p", "phases": [{"title": "Find", "until_quiet": {"rounds": 2, "max_rounds": 3, "key": "n"}, "agents": [{"label": "f", "prompt": "p"}]}]}),
        );
        let n = AtomicUsize::new(0);
        let runner = FakeRunner::new(move |_| Ok(json!([{"n": n.fetch_add(1, Ordering::SeqCst)}])));
        let (out, _) = Harness::default().run(&plan, &runner, &Silent).await;
        assert_eq!(out.result.unwrap(), json!([{"n": 0}, {"n": 1}, {"n": 2}]));
        assert_eq!(runner.labels().len(), 3);
    }

    #[tokio::test]
    async fn output_defaults_to_the_last_phase_or_follows_the_selector() {
        let two = json!([
            {"title": "A", "agents": [{"label": "a", "prompt": "p"}]},
            {"title": "B", "agents": [{"label": "b", "prompt": "{{A[0].label}}"}]}
        ]);
        let plan = plan(json!({"name": "p", "phases": two}));
        let runner = FakeRunner::new(by_label);
        let (out, _) = Harness::default().run(&plan, &runner, &Silent).await;
        let v = out.result.unwrap();
        assert_eq!(v[0]["label"], "b");
        assert_eq!(v[0]["prompt"], "a");

        let plan = self::plan(json!({"name": "p", "output": "A[0].label", "phases": two}));
        let (out, _) = Harness::default().run(&plan, &runner, &Silent).await;
        assert_eq!(out.result.unwrap(), json!("a"));
        assert_eq!(out.phases.len(), 2);
    }

    #[tokio::test]
    async fn an_invalid_plan_runs_nothing() {
        let plan = Plan::from_json(json!({"name": "Bad", "phases": []})).unwrap();
        let runner = FakeRunner::new(by_label);
        let (out, summary) = Harness::default().run(&plan, &runner, &Silent).await;
        assert!(matches!(out.result, Err(RunError::Invalid(ref e)) if e.len() == 2));
        assert!(runner.labels().is_empty());
        assert_eq!(lock(&summary).status, RunStatus::Failed);
    }

    #[test]
    fn summary_json_has_the_wire_shape() {
        let plan = plan(
            json!({"name": "p", "phases": [{"title": "A", "agents": [{"label": "a", "prompt": "p"}]}]}),
        );
        let mut s = RunSummary::new("r9", &plan);
        s.record(
            "A",
            AgentRecord {
                id: "r9:A:a:0".into(),
                label: "a".into(),
                status: AgentStatus::Running,
                tokens: None,
                started: Instant::now(),
                settled: None,
                error: None,
                note: None,
            },
        );
        s.settle(
            "r9:A:a:0",
            AgentStatus::Done,
            &AgentReply {
                value: Ok(json!(1)),
                tokens: Some(1200),
                note: Some("kept".into()),
                unverifiable: false,
            },
        );
        let j = s.to_json();
        assert_eq!(j["id"], "r9");
        assert_eq!(j["name"], "p");
        assert_eq!(j["status"], "running");
        assert_eq!(j["tokens"], 1200);
        assert_eq!(j["phases"][0]["title"], "A");
        assert_eq!(j["phases"][0]["agents"][0]["label"], "a");
        assert_eq!(j["phases"][0]["agents"][0]["status"], "done");
        assert_eq!(j["phases"][0]["agents"][0]["tokens"], 1200);
        assert_eq!(j["phases"][0]["agents"][0]["note"], "kept");
        assert!(j["phases"][0]["agents"][0]["elapsed_ms"].is_u64());
    }

    /// 0058 T9: a `human_input` phase parks, and the chosen action routes
    /// the rest of the run. `deny_unknown_fields` stays intact.
    #[tokio::test]
    async fn human_input_validates_and_routes_by_the_chosen_action() {
        struct Answers(&'static str);
        impl AgentRunner for Answers {
            fn run(&self, req: AgentRequest, _c: CancellationToken) -> BoxFuture<'_, AgentReply> {
                Box::pin(std::future::ready(AgentReply {
                    value: Ok(json!(req.phase)),
                    tokens: None,
                    note: None,
                    unverifiable: false,
                }))
            }
            fn ask_human(&self, q: HumanQuestion) -> BoxFuture<'_, HumanAnswer> {
                assert_eq!(q.phase, "Approve");
                assert_eq!(q.actions, vec!["ship".to_string(), "redo".to_string()]);
                assert_eq!(q.fields[0].name, "reason");
                Box::pin(std::future::ready(HumanAnswer {
                    action: Some(self.0.to_string()),
                    fields: json!({"reason": "looks fine"}).as_object().unwrap().clone(),
                }))
            }
        }
        let spec = json!({
            "name": "hitl",
            "phases": [
                {"title": "Fix", "agents": [{"label": "f", "prompt": "p"}]},
                {"title": "Approve", "human_input": {
                    "prompt": "Ship it?",
                    "fields": [{"name": "reason", "kind": "text"}],
                    "actions": [{"label": "ship"}, {"label": "redo", "next": "Fix"}],
                    "timeout_secs": 60,
                    "on_timeout": "Done"
                }},
                {"title": "Done", "agents": [{"label": "d", "prompt": "p"}]}
            ]
        });
        let plan = plan(spec.clone());
        assert!(plan.errors().is_empty(), "{:?}", plan.errors());

        // `ship` falls through to the next phase.
        let (out, _) = Harness::default()
            .run(&plan, &Answers("ship"), &Silent)
            .await;
        assert_eq!(out.result.unwrap(), json!(["Done"]));
        let approve = out
            .phases
            .iter()
            .find(|(t, _)| t == "Approve")
            .expect("the pause is a phase like any other");
        assert_eq!(approve.1["action"], "ship");
        assert_eq!(approve.1["fields"]["reason"], "looks fine");
        assert_eq!(approve.1["timed_out"], false);

        // An unknown field is still refused.
        let mut bad = spec.clone();
        bad["phases"][1]["human_input"]["sneaky"] = json!(true);
        assert!(
            Plan::from_json(bad).is_err(),
            "deny_unknown_fields must hold"
        );
    }

    /// A timeout is nobody's answer: it routes `on_timeout`, and an action
    /// this plan never offered is treated the same way.
    #[tokio::test]
    async fn a_human_timeout_routes_on_timeout_and_an_unknown_label_does_too() {
        struct Silent2(Option<&'static str>);
        impl AgentRunner for Silent2 {
            fn run(&self, req: AgentRequest, _c: CancellationToken) -> BoxFuture<'_, AgentReply> {
                Box::pin(std::future::ready(AgentReply {
                    value: Ok(json!(req.phase)),
                    tokens: None,
                    note: None,
                    unverifiable: false,
                }))
            }
            fn ask_human(&self, _q: HumanQuestion) -> BoxFuture<'_, HumanAnswer> {
                Box::pin(std::future::ready(HumanAnswer {
                    action: self.0.map(str::to_string),
                    fields: Default::default(),
                }))
            }
        }
        let plan = plan(json!({
            "name": "hitl",
            "phases": [
                {"title": "Approve", "human_input": {
                    "prompt": "Ship it?",
                    "actions": [{"label": "ship", "next": "Ship"}],
                    "timeout_secs": 1,
                    "on_timeout": "Abandon"
                }},
                {"title": "Ship", "agents": [{"label": "s", "prompt": "p"}]},
                {"title": "Abandon", "agents": [{"label": "a", "prompt": "p"}]}
            ]
        }));
        for answer in [None, Some("something-else")] {
            let (out, _) = Harness::default()
                .run(&plan, &Silent2(answer), &Silent)
                .await;
            assert_eq!(out.result.unwrap(), json!(["Abandon"]), "answer={answer:?}");
            assert!(!out.phases.iter().any(|(t, _)| t == "Ship"));
            let approve = out.phases.iter().find(|(t, _)| t == "Approve").unwrap();
            assert_eq!(approve.1["timed_out"], true);
        }
    }

    /// Nobody answered and the plan named no `on_timeout`: the run fails
    /// saying exactly that, rather than parking forever or silently going on.
    #[tokio::test]
    async fn no_answer_without_an_on_timeout_is_an_error_that_says_so() {
        struct Nobody;
        impl AgentRunner for Nobody {
            fn run(&self, _r: AgentRequest, _c: CancellationToken) -> BoxFuture<'_, AgentReply> {
                unreachable!("no agent phase in this plan")
            }
        }
        let plan = plan(json!({
            "name": "hitl",
            "phases": [{"title": "Approve", "human_input": {
                "prompt": "Ship it?",
                "actions": [{"label": "ship"}]
            }}]
        }));
        let (out, summary) = Harness::default().run(&plan, &Nobody, &Silent).await;
        let err = out.result.unwrap_err().to_string();
        assert!(err.contains("nobody answered"), "{err}");
        assert!(err.contains("on_timeout"), "{err}");
        assert_eq!(lock(&summary).status, RunStatus::Failed);
    }

    /// The validator refuses a route to a phase that does not exist, an
    /// action list with nothing in it, and a choice field with no options.
    #[test]
    fn human_input_routes_and_fields_are_validated() {
        let errs = |v: Value| {
            Plan::from_json(v)
                .unwrap()
                .errors()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let e = errs(
            json!({"name": "p", "phases": [{"title": "A", "human_input": {
                "prompt": "?", "actions": [{"label": "x", "next": "Nowhere"}]
            }}]}),
        );
        assert!(e.contains("`Nowhere`, which is not a phase"), "{e}");

        let e = errs(
            json!({"name": "p", "phases": [{"title": "A", "human_input": {
                "prompt": "?", "actions": []
            }}]}),
        );
        assert!(e.contains("needs something to choose"), "{e}");

        let e = errs(
            json!({"name": "p", "phases": [{"title": "A", "human_input": {
                "prompt": "?",
                "fields": [{"name": "size", "kind": "choice", "options": ["only-one"]}],
                "actions": [{"label": "ok"}]
            }}]}),
        );
        assert!(e.contains("at least two `options`"), "{e}");

        let e = errs(
            json!({"name": "p", "phases": [{"title": "A", "human_input": {
                "prompt": "?", "actions": [{"label": "ok"}], "on_timeout": "A"
            }}]}),
        );
        assert!(e.contains("needs a `timeout_secs`"), "{e}");
    }

    /// 0058 T8: a cancel drains rather than truncating. The agents already
    /// running settle normally; the ones never admitted are recorded
    /// `Skipped`, so a summary that lists six agents accounts for all six.
    /// Nothing in flight is ever marked skipped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancelling_a_phase_settles_what_ran_and_skips_the_rest() {
        use std::sync::atomic::AtomicUsize;
        /// Two agents run at a time; the second one to start cancels the run,
        /// so exactly two are in flight when it lands.
        struct CancelOnSecond {
            started: AtomicUsize,
            cancel: CancellationToken,
        }
        impl AgentRunner for CancelOnSecond {
            fn run(&self, req: AgentRequest, _c: CancellationToken) -> BoxFuture<'_, AgentReply> {
                Box::pin(async move {
                    if self.started.fetch_add(1, Ordering::SeqCst) + 1 == 2 {
                        self.cancel.cancel();
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    AgentReply {
                        value: Ok(json!(req.label)),
                        tokens: None,
                        note: None,
                        unverifiable: false,
                    }
                })
            }
        }
        let agents: Vec<Value> = (0..6)
            .map(|i| json!({"label": format!("a{i}"), "prompt": "p"}))
            .collect();
        let plan = plan(json!({"name": "p", "phases": [{"title": "A", "agents": agents}]}));
        let cancel = CancellationToken::new();
        let harness = Harness {
            // Width 2, so exactly two are admitted before the cancel lands.
            limits: Limits {
                concurrency: 2,
                max_agents: 1000,
            },
            gate: Arc::new(Semaphore::new(2)),
            cancel: cancel.clone(),
            ..Default::default()
        };
        let runner = CancelOnSecond {
            started: AtomicUsize::new(0),
            cancel,
        };
        let (_out, summary) = harness.run(&plan, &runner, &Silent).await;
        let s = lock(&summary);
        let by_status = |want: AgentStatus| {
            s.phases[0]
                .agents
                .iter()
                .filter(|a| a.status == want)
                .count()
        };
        assert_eq!(by_status(AgentStatus::Done), 2, "the two in flight settled");
        assert_eq!(
            by_status(AgentStatus::Skipped),
            4,
            "the rest are accounted for"
        );
        assert_eq!(
            by_status(AgentStatus::Running),
            0,
            "no agent may be left running, and none may be skipped while it was"
        );
        assert_eq!(s.phases[0].agents.len(), 6, "all six are in the summary");
        // Skipped never counts as finished, and never as failed.
        assert_eq!(s.counts(), (6, 2, 0));
        assert!(s.to_json()["phases"][0]["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["status"] == "skipped"));
    }

    /// An agent that answered but never validated is its own status: it ran,
    /// so it is settled and it counts against the run, but "failed" would say
    /// it never got anywhere.
    #[tokio::test]
    async fn an_answer_that_never_validates_settles_unverifiable() {
        struct Unvalidated;
        impl AgentRunner for Unvalidated {
            fn run(&self, _req: AgentRequest, _c: CancellationToken) -> BoxFuture<'_, AgentReply> {
                Box::pin(std::future::ready(AgentReply {
                    value: Err("output did not validate after 2 retries".into()),
                    tokens: Some(7),
                    note: None,
                    unverifiable: true,
                }))
            }
        }
        let plan = plan(
            json!({"name": "p", "phases": [{"title": "A", "agents": [{"label": "a", "prompt": "p"}]}]}),
        );
        let (_out, summary) = Harness::default().run(&plan, &Unvalidated, &Silent).await;
        let s = lock(&summary);
        assert_eq!(
            s.to_json()["phases"][0]["agents"][0]["status"],
            "unverifiable"
        );
        assert_eq!(
            s.counts(),
            (1, 1, 1),
            "settled, and counted against the run"
        );
    }

    struct RedoOnce {
        asked: AtomicUsize,
    }

    impl AgentRunner for RedoOnce {
        fn run(&self, req: AgentRequest, _c: CancellationToken) -> BoxFuture<'_, AgentReply> {
            Box::pin(std::future::ready(AgentReply {
                value: Ok(json!(req.phase)),
                tokens: Some(1),
                note: None,
                unverifiable: false,
            }))
        }
        fn ask_human(&self, _q: HumanQuestion) -> BoxFuture<'_, HumanAnswer> {
            let action = if self.asked.fetch_add(1, Ordering::SeqCst) == 0 {
                "redo"
            } else {
                "ship"
            };
            Box::pin(std::future::ready(HumanAnswer {
                action: Some(action.to_string()),
                fields: Default::default(),
            }))
        }
    }

    fn redo_plan() -> Plan {
        plan(json!({
            "name": "hitl",
            "phases": [
                {"title": "Fix", "agents": [{"label": "f", "prompt": "p"}]},
                {"title": "Approve", "human_input": {
                    "prompt": "Ship it?",
                    "actions": [{"label": "ship"}, {"label": "redo", "next": "Fix"}]
                }}
            ]
        }))
    }

    #[tokio::test]
    async fn a_revisited_phase_leaves_no_agent_running() {
        let runner = RedoOnce {
            asked: AtomicUsize::new(0),
        };
        let (out, summary) = Harness::default().run(&redo_plan(), &runner, &Silent).await;
        out.result.unwrap();
        let s = lock(&summary);
        assert!(
            s.records().all(|r| r.status != AgentStatus::Running),
            "{:?}",
            s.to_json()
        );
        assert!(s.records().all(|r| r.settled.is_some()));
        assert_eq!(s.counts(), (2, 2, 0));
        assert_eq!(s.tokens(), 2);
    }

    #[tokio::test]
    async fn a_revisited_phase_gives_its_agents_new_ids() {
        let runner = RedoOnce {
            asked: AtomicUsize::new(0),
        };
        let obs = Recorder::default();
        let (out, summary) = Harness::default().run(&redo_plan(), &runner, &obs).await;
        out.result.unwrap();
        let ids: Vec<String> = lock(&summary).records().map(|r| r.id.clone()).collect();
        assert_eq!(
            ids,
            vec!["r1:Fix:f:0".to_string(), "r1:Fix:f:0@2".to_string()]
        );
        let starts: Vec<String> = obs
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.starts_with("start "))
            .cloned()
            .collect();
        assert_eq!(
            starts,
            vec![
                "start r1:Fix:f:0 [Fix/f]".to_string(),
                "start r1:Fix:f:0@2 [Fix/f]".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn cancel_ends_a_wait_for_a_human_with_no_timeout() {
        struct NeverAnswers;
        impl AgentRunner for NeverAnswers {
            fn run(&self, _r: AgentRequest, _c: CancellationToken) -> BoxFuture<'_, AgentReply> {
                unreachable!("no agent phase in this plan")
            }
            fn ask_human(&self, _q: HumanQuestion) -> BoxFuture<'_, HumanAnswer> {
                Box::pin(std::future::pending())
            }
        }
        let plan = plan(json!({
            "name": "hitl",
            "phases": [{"title": "Approve", "human_input": {
                "prompt": "Ship it?",
                "actions": [{"label": "ship"}]
            }}]
        }));
        let h = Harness::default();
        let cancel = h.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            cancel.cancel();
        });
        let (out, summary) =
            tokio::time::timeout(Duration::from_secs(1), h.run(&plan, &NeverAnswers, &Silent))
                .await
                .expect("cancel must end the wait for a human");
        assert_eq!(
            out.result.unwrap_err(),
            RunError::Cancelled {
                finished: 0,
                started: 0
            }
        );
        assert_eq!(lock(&summary).status, RunStatus::Cancelled);
    }

    #[tokio::test]
    async fn a_phase_over_the_cap_starts_no_agent() {
        let plan = plan(
            json!({"name": "p", "max_agents": 2, "phases": [{"title": "A", "agents": [
                {"label": "a", "prompt": "p"}, {"label": "b", "prompt": "p"}, {"label": "c", "prompt": "p"}
            ]}]}),
        );
        let runner = FakeRunner::new(by_label);
        let (out, summary) = Harness::default().run(&plan, &runner, &Silent).await;
        assert_eq!(
            out.result.unwrap_err(),
            RunError::AgentCap {
                phase: "A".into(),
                cap: 2
            }
        );
        assert!(runner.labels().is_empty(), "{:?}", runner.labels());
        assert_eq!(lock(&summary).counts(), (0, 0, 0));

        let plan = self::plan(json!({"name": "p", "max_agents": 3, "phases": [
            {"title": "List", "agents": [{"label": "l", "prompt": "p"}]},
            {"title": "Each", "each": "List[0]", "stages": [
                {"label": "s1", "prompt": "{{item}}"},
                {"label": "s2", "prompt": "{{prev}}"}
            ]}
        ]}));
        let runner = FakeRunner::new(|req| match req.label.as_str() {
            "l" => Ok(json!([1, 2, 3])),
            _ => Ok(json!("x")),
        });
        let (out, _) = Harness::default().run(&plan, &runner, &Silent).await;
        assert_eq!(
            out.result.unwrap_err(),
            RunError::AgentCap {
                phase: "Each".into(),
                cap: 3
            }
        );
        assert_eq!(runner.labels(), vec!["l".to_string()]);
    }

    #[tokio::test]
    async fn a_template_error_stops_sibling_agents() {
        struct WaitsForCancel;
        impl AgentRunner for WaitsForCancel {
            fn run(&self, _r: AgentRequest, c: CancellationToken) -> BoxFuture<'_, AgentReply> {
                Box::pin(async move {
                    c.cancelled().await;
                    AgentReply {
                        value: Err("cancelled".into()),
                        tokens: None,
                        note: None,
                        unverifiable: false,
                    }
                })
            }
        }
        let plan = plan(json!({"name": "p", "phases": [{"title": "A", "agents": [
            {"label": "w1", "prompt": "p"},
            {"label": "w2", "prompt": "p"},
            {"label": "bad", "prompt": "{{args.missing}}"}
        ]}]}));
        let (out, summary) = tokio::time::timeout(
            Duration::from_secs(1),
            Harness::default().run(&plan, &WaitsForCancel, &Silent),
        )
        .await
        .expect("the run must not wait for the siblings to finish on their own");
        let err = out.result.unwrap_err();
        assert!(matches!(err, RunError::Template { .. }), "{err:?}");
        let s = lock(&summary);
        assert_eq!(s.status, RunStatus::Failed);
        let statuses: Vec<AgentStatus> = s.records().map(|r| r.status).collect();
        assert_eq!(
            statuses,
            vec![AgentStatus::Cancelled, AgentStatus::Cancelled],
            "{:?}",
            s.to_json()
        );
    }
}
