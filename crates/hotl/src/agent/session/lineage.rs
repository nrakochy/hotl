use crate::acp::KeepSpec;
use hotl_provider::CacheTtl;
use hotl_provider::Effort;
use hotl_store::Masker;
use hotl_store::SessionLog;

// The `-p --json` stream's schema version and every frame's shape live
// together in `crate::wire` — `JSON_STREAM_SCHEMA_VERSION` moved there so the
// version and the frames it describes cannot drift apart. `render_json` below
// contributes only the side effects.

/// Context inherited from an earlier session (`hotl resume` — M3b).
#[derive(Debug)]
pub(crate) struct Resumed {
    pub parent_id: String,
    /// The model the lineage log records — what actually produced the
    /// inherited transcript. Resume re-derives the running model from config,
    /// so the factory compares the two and announces a switch
    /// (`SessionOpen::previous_model`) rather than swapping silently (§5.7).
    pub parent_model: String,
    /// The parent's tip at load time — the fork-point pin the new log records
    /// so nothing the parent logs afterwards can rewrite this session's
    /// inherited history (`hotl_store::ParentRef::tip_entry_id`). Resume
    /// carries it too: a resumed parent is usually dead, but "usually" is not
    /// an invariant.
    pub parent_tip_entry_id: Option<String>,
    pub inherited_items: usize,
    /// The chain's display name (last `Rename`, child wins). Resume adopts it;
    /// a **fork** deliberately ignores it — see D-A3.
    pub inherited_name: Option<String>,
    /// The chain's generated title (last `Title`, child wins; 0071 T4). Same
    /// inheritance as the name; a resumed chain is never re-titled.
    pub title: Option<String>,
    /// The chain's last `/model` switch (last `ModelSet`, child wins; 0067),
    /// a `provider/model` spec. Resume runs it when this machine can.
    pub model: Option<String>,
    pub items: Vec<hotl_types::Item>,
    /// The parent's last `ModeSet`, if any (durable, last-wins — same
    /// inheritance shape as the display name). `None` = the parent never
    /// left its startup default, so the resumed session keeps its own.
    pub mode: Option<String>,
    /// The parent's last `PlanSet`, if any — the other permission axis, same
    /// inheritance shape. `None` = never set, so the resumed session falls
    /// back to a legacy `mode: "plan"` if present, else its own default.
    pub plan: Option<bool>,
    /// The chain's git worktree as `(path, branch)` (last `WorktreeSet`,
    /// child wins; 0065). Resume reopens it; a fork inherits it unless `-w`
    /// opens a new one.
    pub worktree: Option<(String, String)>,
    pub color: Option<String>,
    /// The parent's last `EffortSet`, if any. Doubly optional like
    /// `hotl_store::Replayed::effort`: outer `None` = never set, inner `None`
    /// = deliberately cleared back to the provider's default.
    pub effort: Option<Option<String>>,
    /// The parent's last `Todos` snapshot, if any (durable, last-wins —
    /// same inheritance shape as `mode`/`name`). Empty = the parent never
    /// had a list, so the resumed session starts with none, same as fresh.
    pub todos: Vec<hotl_types::Todo>,
    /// The decisions log that rode that same `Todos` entry (0056 T2).
    pub decisions: Vec<hotl_types::Decision>,
    /// The chain's active goal, if any (last `GoalSet`, tombstones applied).
    /// Resume adopts it; a **fork** deliberately drops it — see decision 6
    /// (0034): a fork exists to be redirected.
    pub goal: Option<String>,
}

/// What a resumed session carries over from its own log, resolved. Grouped
/// because the three travel together everywhere and are meaningless apart.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Inherited {
    pub mode: Option<hotl_tools::rules::PermissionMode>,
    pub plan: Option<bool>,
    /// Doubly optional like `hotl_store::Replayed::effort`: outer `None` =
    /// never set (keep the configured default), inner `None` = deliberately
    /// cleared back to the provider's default.
    pub effort: Option<Option<Effort>>,
    /// Title this session after its first completed turn (0071 T4). Only
    /// the interactive factory sets it, and only for an unnamed, untitled
    /// session.
    pub auto_title: bool,
}

/// A resumed `/model` switch (0067), resolved by the factory: the provider
/// (when the dialect differs from the configured one), the bare model, the
/// spec the log recorded, and the profile the model name decides.
pub(crate) struct ResumedModel {
    pub switch: hotl_engine::ModelSwitch,
    /// The configured provider's names (fallbacks, `fast_model`,
    /// `utility_model`) do not apply on another dialect.
    pub dialect_changed: bool,
}

/// Resolve a [`KeepSpec`] to a projection length, rejecting anything that is
/// not a turn boundary (D-A10).
///
/// One constraint kills three defects: a mid-turn seed would need
/// `pair_tool_results` repair (and a repaired projection is *not* byte-identical
/// to the parent's prefix, quietly voiding the cache read the fork exists for),
/// it would leave the fork ending on an unanswered turn, and it would hand the
/// model a dangling half-turn as history.
fn resolve_keep(items: &[hotl_types::Item], keep: KeepSpec) -> Result<usize, String> {
    let is_assistant = |i: usize| matches!(items.get(i), Some(hotl_types::Item::Assistant { .. }));
    match keep {
        KeepSpec::All => Ok(items.len()),
        KeepSpec::Items(n) => {
            if n > items.len() {
                return Err(format!(
                    "--keep {n} is more than this session has ({} items). Fork at head by \
                     omitting --keep, or pick a smaller prefix.",
                    items.len()
                ));
            }
            if n > 0 && is_assistant(n - 1) {
                return Ok(n);
            }
            // Name the nearest lower boundary so the retry is one edit away.
            match (1..n).rev().find(|k| is_assistant(k - 1)) {
                Some(k) => Err(format!(
                    "--keep {n} lands mid-turn; a fork has to start where the parent finished \
                     answering. The nearest boundary below it is --keep {k}."
                )),
                None => Err(format!(
                    "--keep {n} lands mid-turn and there is no completed turn below it — the \
                     session has no answered turn that early. Use --keep-turns to pick by turn."
                )),
            }
        }
        KeepSpec::Turns(t) => {
            if t == 0 {
                return Err(
                    "--keep-turns 0 would keep no conversation at all; start a fresh session \
                     instead."
                        .to_string(),
                );
            }
            let mut turn = 0usize;
            let mut boundary = None;
            for (i, item) in items.iter().enumerate() {
                match item {
                    // Only a real user turn counts: the memory and
                    // project-instruction items seeded at session start are
                    // synthetic, and nobody thinks of them as turn 1.
                    hotl_types::Item::User {
                        synthetic: None, ..
                    } => {
                        if turn == t {
                            break;
                        }
                        turn += 1;
                    }
                    // The last assistant item of turn `t` is the boundary —
                    // a turn can hold several (assistant → tool results →
                    // assistant), and the fork keeps the whole of it.
                    hotl_types::Item::Assistant { .. } if turn == t => boundary = Some(i + 1),
                    _ => {}
                }
            }
            boundary.ok_or_else(|| {
                format!("--keep-turns {t} is more completed turns than this session has.")
            })
        }
    }
}

/// Replay a lineage and truncate it to `keep`. The one path both the ACP
/// factory and the headless runner take to seed a resumed or forked session,
/// so the pin, the boundary rule and the todo rule cannot diverge between them.
pub(crate) fn load_lineage(
    sessions_dir: &std::path::Path,
    sid: &str,
    keep: KeepSpec,
) -> Result<Resumed, String> {
    let replayed = hotl_store::replay_chain(sessions_dir, sid)
        .map_err(|e| format!("could not load session {sid}: {e}"))?;
    let hotl_store::Replayed {
        header,
        mut items,
        name,
        title,
        mode,
        plan,
        effort,
        model,
        todos,
        decisions,
        goal,
        worktree,
        color,
        tip_entry_id,
        ..
    } = replayed;
    let n = resolve_keep(&items, keep)?;
    let inherited_items = items.len();
    let truncated = n < inherited_items;
    items.truncate(n);
    Ok(Resumed {
        parent_id: header.session_id,
        // The last `/model` switch, else the header's model (0067): what the
        // "model changed since this session last ran" notice compares.
        parent_model: model.clone().unwrap_or(header.model),
        model,
        parent_tip_entry_id: tip_entry_id,
        inherited_items,
        inherited_name: name,
        title,
        items,
        mode,
        plan,
        worktree,
        color,
        effort,
        // D-A11: todos describe the parent's *final* state. A fork cut back to
        // an earlier prefix would inherit a checklist about work its own
        // history no longer contains — actively misleading, so drop it.
        todos: if truncated { Vec::new() } else { todos },
        // Same reasoning: a decisions log about work the fork no longer has.
        decisions: if truncated { Vec::new() } else { decisions },
        // The goal is the same shape as todos (a claim about the parent's
        // final state); the fork arms drop it even untruncated.
        goal: if truncated { None } else { goal },
    })
}

/// Record the fork point in the child's own log: `keep_items` is the seeded
/// projection length, so replaying the *child* reproduces its seed from disk
/// with no new mechanism — and stays that length however far the parent runs
/// on. Written for every fork, head included (D-A12): the entry costs one line
/// and makes the child's replay self-describing even if its pin is later
/// unresolvable.
pub(crate) fn record_fork_point(
    log: &mut SessionLog,
    keep_items: usize,
    now_ms: u64,
) -> Result<(), String> {
    log.append(&hotl_types::EntryPayload::BranchMove { keep_items }, now_ms)
        .map_err(|e| format!("could not record the fork point: {e}"))?;
    Ok(())
}

/// Sessions newest-first — the order `@last` and the picker's list numbers
/// both mean.
pub(crate) fn sessions_newest_first(
    sessions_dir: &std::path::Path,
) -> Vec<hotl_store::SessionSummary> {
    hotl_store::summaries(sessions_dir)
}

/// `@last` → id-prefix → exact name. The half of session resolution that has
/// no picker behind it, so the headless runner and the console can share it
/// verbatim — `hotl -p --fork-from auth-explore` and `hotl --fork-from
/// auth-explore` must never disagree about which session that is. The TUI
/// layers picker list numbers on top (`resolve_session_arg`).
///
/// Ambiguity is an error; resolution never falls through past a hit.
pub(crate) fn resolve_session_ref(
    arg: &str,
    sessions: &[hotl_store::SessionSummary],
) -> Result<String, String> {
    // `@last` is what makes a phase pipeline scriptable: each phase forks the
    // one before it without the script having to capture an id.
    if arg == "@last" {
        return match sessions.first() {
            Some(s) => Ok(s.id.clone()),
            None => Err("`@last` needs a previous session and there are none yet".to_string()),
        };
    }
    let by_id: Vec<_> = sessions.iter().filter(|s| s.id.starts_with(arg)).collect();
    match by_id.len() {
        1 => return Ok(by_id[0].id.clone()),
        0 => {}
        _ => return Err(ambiguous_sessions(arg, &by_id)),
    }
    let by_name: Vec<_> = sessions
        .iter()
        .filter(|s| s.name.as_deref() == Some(arg))
        .collect();
    match by_name.len() {
        1 => Ok(by_name[0].id.clone()),
        0 => Err(format!("no session matches `{arg}`")),
        n => {
            let ids: Vec<&str> = by_name.iter().map(|s| s.id.as_str()).collect();
            Err(format!(
                "{n} sessions are named `{arg}` — use the id: {}",
                ids.join(", ")
            ))
        }
    }
}

pub(crate) fn ambiguous_sessions(arg: &str, matches: &[&hotl_store::SessionSummary]) -> String {
    const SHOWN: usize = 10;
    let mut out = format!("`{arg}` matches {} sessions:", matches.len());
    for s in matches.iter().take(SHOWN) {
        out.push_str(&format!("\n  {}", s.id));
        if let Some(label) = crate::tui::picker_label(s.name.clone(), s.title.clone()) {
            out.push_str(&format!("  {label}"));
        }
        out.push_str(&format!("  {}", crate::tui::age(s.modified)));
    }
    if matches.len() > SHOWN {
        out.push_str(&format!("\n  … and {} more", matches.len() - SHOWN));
    }
    out.push_str("\ntype more of the id, or use the name");
    out
}

/// Turn the headless fork flags into a lineage to seed from, resolving the
/// session reference and the keep coordinate against the real store. Split out
/// of `run_session` so the whole decision is testable without a provider: that
/// function does real disk and env I/O from its first line onward.
///
/// `Ok(None)` = neither; seed as a fresh session does. The bool is `is_fork`:
/// a `--resume` is the ACP `Load` shape (a new child log pinned to the
/// parent's tip, whole chain kept, no `BranchMove`), a fork may cut back.
pub(crate) fn headless_lineage(
    sessions_dir: &std::path::Path,
    resume: Option<&str>,
    fork_from: Option<&str>,
    keep: Option<usize>,
    keep_turns: Option<usize>,
) -> Result<Option<(Resumed, bool)>, String> {
    if let Some(arg) = resume {
        let id = resolve_session_ref(arg, &sessions_newest_first(sessions_dir))?;
        return load_lineage(sessions_dir, &id, KeepSpec::All).map(|r| Some((r, false)));
    }
    let Some(arg) = fork_from else {
        return Ok(None);
    };
    let id = resolve_session_ref(arg, &sessions_newest_first(sessions_dir))?;
    let keep = match (keep, keep_turns) {
        (Some(n), _) => KeepSpec::Items(n),
        (_, Some(t)) => KeepSpec::Turns(t),
        _ => KeepSpec::All,
    };
    load_lineage(sessions_dir, &id, keep).map(|r| Some((r, true)))
}

/// The honesty clause, as a line the CLI can print. A fork always has perfect
/// recall of the parent's raw transcript — that part has no TTL. The ~10%
/// cache read only happens when the fork's first request lands inside the
/// parent's cache window, so a parent that has been idle longer than the TTL
/// means paying full input price once. Say so before the sample, not after
/// the invoice.
///
/// `None` when the parent looks warm (or its mtime is unreadable — never warn
/// on a guess).
pub(crate) fn cold_cache_note(
    sessions_dir: &std::path::Path,
    session_id: &str,
    ttl: CacheTtl,
) -> Option<String> {
    let window = match ttl {
        CacheTtl::FiveMinutes => std::time::Duration::from_secs(5 * 60),
        CacheTtl::OneHour => std::time::Duration::from_secs(60 * 60),
    };
    let idle = std::fs::metadata(sessions_dir.join(format!("{session_id}.jsonl")))
        .and_then(|m| m.modified())
        .ok()?
        .elapsed()
        .ok()?;
    if idle <= window {
        return None;
    }
    let (n, unit) = match ttl {
        CacheTtl::FiveMinutes => (5, "m"),
        CacheTtl::OneHour => (1, "h"),
    };
    Some(format!(
        "{session_id} was last active more than {n}{unit} ago, so its prompt cache has expired \
         — this fork's first request pays full input price for the inherited transcript, and \
         caches normally after that. The history it inherits is complete either way."
    ))
}

/// Commit a **fresh** session's seed — the memory and project-instruction
/// items `initial_items` assembles — to its own log.
///
/// Without this the seed exists only in the actor's head, so `replay_chain`
/// reconstructs the conversation *minus its leading context block*. That is
/// invisible while a session is alive and fatal the moment anything replays
/// it: a fork's inherited projection would start at the parent's first logged
/// turn, one block short of what the parent actually sampled, and every
/// message would sit at a different index. Not a prefix, no cache read, and a
/// fork that has quietly forgotten the project's instructions.
///
/// Fresh sessions only. A resumed or forked session's items already live in
/// an ancestor's log; re-logging them would duplicate them on the next replay.
///
/// INVARIANT: a session's replayed projection equals the projection it ran
/// with. Enforced by
/// `a_forks_first_request_extends_the_parents_last_request_byte_identically`
/// (hotl-testkit) and `a_fresh_sessions_seed_survives_into_its_own_replay`.
pub(crate) fn record_fresh_seed(
    log: &mut SessionLog,
    items: &[hotl_types::Item],
    now_ms: u64,
) -> Result<(), String> {
    let payloads: Vec<hotl_types::EntryPayload> = items
        .iter()
        .map(|item| hotl_types::EntryPayload::Item { item: item.clone() })
        .collect();
    log.append_all(&payloads, now_ms)
        .map(|_| ())
        .map_err(|e| format!("could not write the opening context to the session log: {e}"))
}

pub(crate) fn log_or_stop(
    log: &mut SessionLog,
    payload: &hotl_types::EntryPayload,
    now_ms: u64,
    what: &str,
) -> Result<(), String> {
    log.append(payload, now_ms)
        .map(|_| ())
        .map_err(|e| format!("could not write {what} to the session log: {e}"))
}

pub(crate) fn copy_forward_mode(
    log: &mut SessionLog,
    inherited_mode: Option<String>,
    mode_override: Option<hotl_tools::rules::PermissionMode>,
    legacy_plan: bool,
    plan_override: Option<bool>,
    now_ms: u64,
) -> Result<(), String> {
    if let Some(m) = inherited_mode {
        // Re-log the *coerced* mode so a `security-enforced` build's log
        // never claims `bypass` while the session actually runs `ask` —
        // mirroring the runtime `SetMode` path. A recognized mode passes
        // through `enforced_mode`; an unrecognized (future) mode copies
        // forward verbatim, since we can't coerce what we can't parse.
        // A legacy `"plan"` is *not* copied forward as a mode: it is
        // re-logged below as the `PlanSet` it now means.
        if !legacy_plan {
            let logged = mode_override
                .map(|pm| hotl_tools::rules::enforced_mode(pm).as_str().to_string())
                .unwrap_or(m);
            log_or_stop(
                log,
                &hotl_types::EntryPayload::ModeSet { mode: logged },
                now_ms,
                "the permission mode",
            )?;
        }
    }
    if let Some(p) = plan_override {
        log_or_stop(
            log,
            &hotl_types::EntryPayload::PlanSet { on: p },
            now_ms,
            "plan mode",
        )?;
    }
    Ok(())
}

/// Create the new session's log for a fresh / resumed / forked open. The one
/// place the ACP factory and the headless runner agree on what a fork's log
/// starts with: the pinned lineage in the header, then the `BranchMove` seed
/// marker, before this session logs anything of its own.
///
/// INVARIANT: a fork's own replay reproduces its seed and stays immune to
/// everything the parent logs afterwards. Enforced by
/// `every_fork_writes_a_branch_move_its_own_replay_reproduces` and
/// `a_forks_replay_is_immune_to_the_parent_working_after_the_fork`.
#[cfg(test)]
pub(crate) fn create_session_log(
    sessions_dir: &std::path::Path,
    model: &str,
    masker: Masker,
    now_ms: u64,
    lineage: Option<&Resumed>,
    is_fork: bool,
) -> Result<SessionLog, String> {
    create_session_log_in(
        LogHome::Store(sessions_dir),
        model,
        masker,
        now_ms,
        lineage,
        is_fork,
    )
}

/// Where a headless run's log lives: the real store, or a temp dir that
/// vanishes at exit (`-p --ephemeral`).
#[derive(Clone, Copy)]
pub(crate) enum LogHome<'a> {
    Store(&'a std::path::Path),
    Ephemeral,
}

/// `create_session_log` with the ephemeral choice. The lineage, if any, is
/// still read from the real store; only the new log moves.
pub(crate) fn create_session_log_in(
    home: LogHome<'_>,
    model: &str,
    masker: Masker,
    now_ms: u64,
    lineage: Option<&Resumed>,
    is_fork: bool,
) -> Result<SessionLog, String> {
    let parent = lineage.map(|r| hotl_store::ParentRef {
        session_id: r.parent_id.clone(),
        tip_entry_id: r.parent_tip_entry_id.clone(),
        inherited_items: Some(r.inherited_items as u64),
    });
    let mut log = match home {
        LogHome::Store(dir) => SessionLog::create(dir, model, parent, masker, now_ms),
        LogHome::Ephemeral => SessionLog::create_ephemeral(model, parent, masker, now_ms),
    }
    .map_err(|e| format!("could not create session log: {e}"))?;
    crate::timing::mark("session_log");
    if let Some(color) = lineage.and_then(|r| r.color.clone()) {
        log.append(
            &hotl_types::EntryPayload::ColorSet { color: Some(color) },
            now_ms,
        )
        .map_err(|e| format!("could not create session log: {e}"))?;
    }
    if is_fork {
        record_fork_point(
            &mut log,
            lineage.map(|r| r.items.len()).unwrap_or(0),
            now_ms,
        )?;
    }
    Ok(log)
}

#[cfg(test)]
mod fork_tests {
    use super::*;
    use crate::acp::KeepSpec;
    use crate::agent::headless::args::parse_args;
    use crate::testsupport::test_child_builder;
    use hotl_types::{EntryPayload, Item};

    /// Three complete turns, plus the synthetic memory item every real session
    /// is seeded with — so the turn resolver is exercised against a projection
    /// shaped like a real one, not a tidy alternating pair list.
    ///
    /// Projection: `[synthetic User, User, Assistant] * 3` → 7 items.
    fn parent_with_three_turns(dir: &std::path::Path) -> (String, SessionLog) {
        let mut log = SessionLog::create(dir, "m", None, Masker::empty(), 1).unwrap();
        let push = |log: &mut SessionLog, item: Item| {
            log.append(&EntryPayload::Item { item }, 2).unwrap();
        };
        push(
            &mut log,
            Item::User {
                text: "<memory>…</memory>".into(),
                synthetic: Some(hotl_types::SyntheticReason::SubagentResult),
                images: Vec::new(),
            },
        );
        for n in 1..=3 {
            push(
                &mut log,
                Item::User {
                    text: format!("ask {n}"),
                    synthetic: None,
                    images: Vec::new(),
                },
            );
            push(
                &mut log,
                Item::Assistant {
                    blocks: vec![serde_json::json!({"type":"text","text":format!("answer {n}")})],
                    model: None,
                },
            );
        }
        (log.session_id.clone(), log)
    }

    /// 0067: the previous-model notice compares against the last `/model`
    /// switch, not the header, when the chain switched.
    #[test]
    fn parent_model_is_the_last_model_set_else_the_header() {
        let dir = tempfile::tempdir().unwrap();
        let (parent_id, mut parent) = parent_with_three_turns(dir.path());
        let r = load_lineage(dir.path(), &parent_id, KeepSpec::All).unwrap();
        assert_eq!(r.parent_model, "m");
        assert_eq!(r.model, None);
        parent
            .append(
                &EntryPayload::ModelSet {
                    model: "openai/gpt-5".into(),
                },
                3,
            )
            .unwrap();
        drop(parent);
        let r = load_lineage(dir.path(), &parent_id, KeepSpec::All).unwrap();
        assert_eq!(r.parent_model, "openai/gpt-5");
        assert_eq!(r.model.as_deref(), Some("openai/gpt-5"));
    }

    #[test]
    fn a_fork_log_replays_to_the_truncated_prefix_and_carries_lineage() {
        let dir = tempfile::tempdir().unwrap();
        let (parent_id, _parent) = parent_with_three_turns(dir.path());

        let resumed = load_lineage(dir.path(), &parent_id, KeepSpec::Items(5)).unwrap();
        assert_eq!(resumed.items.len(), 5, "through the end of turn 2");
        assert_eq!(resumed.parent_id, parent_id);
        assert_eq!(
            resumed.parent_model, "m",
            "the lineage log's model rides the resume — the factory compares \
             it against the running model to announce a silent switch (0040)"
        );
        assert!(
            resumed.parent_tip_entry_id.is_some(),
            "the pin is captured from the replay, not invented at the CLI"
        );
    }

    #[test]
    fn keep_items_off_a_turn_boundary_is_rejected_naming_the_nearest_valid_one() {
        let dir = tempfile::tempdir().unwrap();
        let (parent_id, _parent) = parent_with_three_turns(dir.path());

        // Item 4 is `User { "ask 2" }` — a fork there would start mid-turn.
        let err = load_lineage(dir.path(), &parent_id, KeepSpec::Items(4)).unwrap_err();
        assert!(err.contains("--keep 3"), "must name the way out: {err}");

        // And the boundaries themselves are accepted.
        for n in [3, 5, 7] {
            load_lineage(dir.path(), &parent_id, KeepSpec::Items(n))
                .unwrap_or_else(|e| panic!("--keep {n} is a turn boundary: {e}"));
        }
    }

    #[test]
    fn keep_turns_resolves_to_the_boundary_after_the_nth_completed_turn() {
        let dir = tempfile::tempdir().unwrap();
        let (parent_id, _parent) = parent_with_three_turns(dir.path());

        let one = load_lineage(dir.path(), &parent_id, KeepSpec::Turns(1)).unwrap();
        assert_eq!(one.items.len(), 3, "synthetic seed + the first turn");
        let two = load_lineage(dir.path(), &parent_id, KeepSpec::Turns(2)).unwrap();
        assert_eq!(two.items.len(), 5);
        let all = load_lineage(dir.path(), &parent_id, KeepSpec::Turns(3)).unwrap();
        assert_eq!(all.items.len(), 7);

        let err = load_lineage(dir.path(), &parent_id, KeepSpec::Turns(4)).unwrap_err();
        assert!(err.contains("more completed turns"), "{err}");
    }

    #[test]
    fn a_truncated_fork_drops_inherited_todos_but_a_head_fork_keeps_them() {
        let dir = tempfile::tempdir().unwrap();
        let (parent_id, mut parent) = parent_with_three_turns(dir.path());
        parent
            .append(
                &EntryPayload::Todos {
                    decisions: Vec::new(),
                    items: vec![hotl_types::Todo {
                        content: "finish turn 3's follow-up".into(),
                        status: hotl_types::TodoStatus::Pending,
                        active_form: None,
                        ..Default::default()
                    }],
                },
                3,
            )
            .unwrap();

        let head = load_lineage(dir.path(), &parent_id, KeepSpec::All).unwrap();
        assert_eq!(head.todos.len(), 1, "fork-at-head keeps resume parity");
        let cut = load_lineage(dir.path(), &parent_id, KeepSpec::Turns(1)).unwrap();
        assert!(
            cut.todos.is_empty(),
            "a checklist about work the fork's history no longer contains is worse than none"
        );
    }

    #[test]
    fn every_fork_writes_a_branch_move_its_own_replay_reproduces() {
        let dir = tempfile::tempdir().unwrap();
        let (parent_id, _parent) = parent_with_three_turns(dir.path());

        let resumed = load_lineage(dir.path(), &parent_id, KeepSpec::All).unwrap();
        let seeded = resumed.items.len();
        let child =
            create_session_log(dir.path(), "m", Masker::empty(), 9, Some(&resumed), true).unwrap();

        let replayed = hotl_store::replay_chain(dir.path(), &child.session_id).unwrap();
        assert_eq!(
            replayed.items.len(),
            seeded,
            "a BranchMove is written at head too, so the fork's length is self-describing"
        );
        assert_eq!(
            replayed.header.parent_session_id.as_deref(),
            Some(parent_id.as_str())
        );
        assert!(
            replayed.header.parent_tip_entry_id.is_some(),
            "pin persisted"
        );
    }

    #[test]
    fn a_resumed_log_records_how_many_items_it_inherited() {
        let dir = tempfile::tempdir().unwrap();
        let (parent_id, _parent) = parent_with_three_turns(dir.path());

        let resumed = load_lineage(dir.path(), &parent_id, KeepSpec::All).unwrap();
        assert_eq!(resumed.inherited_items, 7);
        let child =
            create_session_log(dir.path(), "m", Masker::empty(), 9, Some(&resumed), false).unwrap();
        let header = hotl_store::replay(child.path()).unwrap().header;
        assert_eq!(header.inherited_items, Some(7));

        let forked = load_lineage(dir.path(), &parent_id, KeepSpec::Items(5)).unwrap();
        assert_eq!(forked.items.len(), 5);
        assert_eq!(forked.inherited_items, 7);
        let fork =
            create_session_log(dir.path(), "m", Masker::empty(), 9, Some(&forked), true).unwrap();
        let header = hotl_store::replay(fork.path()).unwrap().header;
        assert_eq!(header.inherited_items, Some(7));

        let fresh = create_session_log(dir.path(), "m", Masker::empty(), 9, None, false).unwrap();
        let raw = std::fs::read_to_string(fresh.path()).unwrap();
        assert!(!raw.contains("inherited_items"), "{raw}");
    }

    #[test]
    fn a_forks_replay_is_immune_to_the_parent_working_after_the_fork() {
        let dir = tempfile::tempdir().unwrap();
        let (parent_id, mut parent) = parent_with_three_turns(dir.path());

        let resumed = load_lineage(dir.path(), &parent_id, KeepSpec::All).unwrap();
        let seeded = resumed.items.len();
        let child =
            create_session_log(dir.path(), "m", Masker::empty(), 9, Some(&resumed), true).unwrap();

        // The parent's session keeps going: two more items, then a compaction
        // — the one entry class that rewrites the projection *prefix*.
        for text in ["ask 4", "answer 4"] {
            parent
                .append(
                    &EntryPayload::Item {
                        item: Item::User {
                            text: text.into(),
                            synthetic: None,
                            images: Vec::new(),
                        },
                    },
                    10,
                )
                .unwrap();
        }
        parent
            .append(
                &EntryPayload::Compaction {
                    digest: vec![Item::User {
                        text: "DIGEST".into(),
                        synthetic: None,
                        images: Vec::new(),
                    }],
                    prefix_end: 0,
                    kept_from: 8,
                    degraded: false,
                    pinned: Vec::new(),
                    source_range: None,
                    focus: None,
                },
                11,
            )
            .unwrap();

        let replayed = hotl_store::replay_chain(dir.path(), &child.session_id).unwrap();
        assert_eq!(replayed.items, resumed.items, "frozen at the fork point");
        assert_eq!(replayed.items.len(), seeded);
    }

    #[test]
    fn headless_fork_flags_parse_and_reject_the_same_nonsense_the_console_does() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let a = parse_args(v(&[
            "-p",
            "write the plan",
            "--fork-from",
            "@last",
            "--keep-turns",
            "3",
        ]))
        .unwrap();
        assert_eq!(a.fork_from.as_deref(), Some("@last"));
        assert_eq!(a.keep_turns, Some(3));

        let a = parse_args(v(&[
            "-p",
            "x",
            "--fork-from",
            "auth-explore",
            "--keep",
            "12",
        ]))
        .unwrap();
        assert_eq!(a.keep, Some(12));

        for bad in [
            vec!["-p", "x", "--keep", "3"],
            vec![
                "-p",
                "x",
                "--fork-from",
                "y",
                "--keep",
                "3",
                "--keep-turns",
                "1",
            ],
            vec!["-p", "x", "--fork-from", "y", "--keep", "half"],
            vec!["-p", "x", "--fork-from"],
            vec!["-p", "x", "--json-schema", "s.json", "--fork-from", "y"],
        ] {
            assert!(parse_args(v(&bad)).is_err(), "{bad:?} must not parse");
        }
    }

    #[test]
    fn the_headless_seed_is_the_parents_projection_under_a_pinned_new_log() {
        let dir = tempfile::tempdir().unwrap();
        let (parent_id, mut parent) = parent_with_three_turns(dir.path());
        parent
            .append(
                &EntryPayload::Rename {
                    name: "auth-explore".into(),
                },
                3,
            )
            .unwrap();

        // Resolved by name, exactly as `hotl -p … --fork-from auth-explore` does.
        let (lineage, is_fork) =
            headless_lineage(dir.path(), None, Some("auth-explore"), None, Some(2))
                .unwrap()
                .expect("a fork was requested");
        assert!(is_fork);
        assert_eq!(lineage.items.len(), 5, "through the end of turn 2");
        assert_eq!(lineage.parent_id, parent_id);

        let log =
            create_session_log(dir.path(), "m", Masker::empty(), 9, Some(&lineage), true).unwrap();
        let header = hotl_store::replay(log.path()).unwrap().header;
        assert_eq!(
            header.parent_session_id.as_deref(),
            Some(parent_id.as_str())
        );
        assert!(
            header.parent_tip_entry_id.is_some(),
            "pinned, not just linked"
        );

        // And with no --fork-from at all, nothing is inherited.
        assert!(headless_lineage(dir.path(), None, None, None, None)
            .unwrap()
            .is_none());
    }

    /// `hotl -p … --resume <name>` is the ACP `Load` shape: a new log pinned
    /// to the parent's tip, the whole chain, no `BranchMove`.
    #[test]
    fn a_headless_resume_pins_the_parent_and_writes_no_branch_move() {
        let dir = tempfile::tempdir().unwrap();
        let (_older, _a) = parent_with_three_turns(dir.path());
        let (parent_id, mut parent) = parent_with_three_turns(dir.path());
        parent
            .append(
                &EntryPayload::Rename {
                    name: "nightly".into(),
                },
                3,
            )
            .unwrap();
        drop(parent);

        let (lineage, is_fork) = headless_lineage(dir.path(), Some("nightly"), None, None, None)
            .unwrap()
            .expect("a resume was requested");
        assert!(!is_fork);
        assert_eq!(lineage.parent_id, parent_id);
        assert_eq!(lineage.items.len(), 7, "the whole chain, never cut back");

        let child =
            create_session_log(dir.path(), "m", Masker::empty(), 9, Some(&lineage), false).unwrap();
        let own = hotl_store::replay(child.path()).unwrap();
        assert_eq!(
            own.header.parent_session_id.as_deref(),
            Some(parent_id.as_str())
        );
        assert_eq!(own.header.parent_tip_entry_id, lineage.parent_tip_entry_id);
        let raw = std::fs::read_to_string(child.path()).unwrap();
        assert!(
            !raw.contains("branch_move"),
            "a resume is not a fork: {raw}"
        );
        let chain = hotl_store::replay_chain(dir.path(), &child.session_id).unwrap();
        let parent_chain = hotl_store::replay_chain(dir.path(), &parent_id).unwrap();
        assert_eq!(chain.items, parent_chain.items);
    }

    /// The chain's name, todos and goal ride the resume; `-n` beats the name.
    #[test]
    fn a_headless_resume_inherits_name_todos_and_goal_but_an_explicit_name_wins() {
        let dir = tempfile::tempdir().unwrap();
        let (parent_id, mut parent) = parent_with_three_turns(dir.path());
        parent
            .append(
                &EntryPayload::Rename {
                    name: "nightly".into(),
                },
                3,
            )
            .unwrap();
        parent
            .append(
                &EntryPayload::Todos {
                    items: vec![hotl_types::Todo {
                        content: "finish".into(),
                        ..Default::default()
                    }],
                    decisions: Vec::new(),
                },
                3,
            )
            .unwrap();
        parent
            .append(
                &EntryPayload::GoalSet {
                    condition: Some("tests pass".into()),
                    outcome: None,
                },
                3,
            )
            .unwrap();
        drop(parent);

        let (lineage, is_fork) = headless_lineage(dir.path(), Some(&parent_id), None, None, None)
            .unwrap()
            .unwrap();
        assert!(!is_fork);
        assert_eq!(lineage.inherited_name.as_deref(), Some("nightly"));
        assert_eq!(lineage.todos.len(), 1);
        assert_eq!(lineage.goal.as_deref(), Some("tests pass"));
        // The fork arm resolves the same lineage; `run_session` drops the
        // goal and the name for a fork (0034 decision 6), by `is_fork`.
        let (_, is_fork) = headless_lineage(dir.path(), None, Some(&parent_id), None, None)
            .unwrap()
            .unwrap();
        assert!(is_fork);
    }

    /// 0071 T4: a generated title is a label, not an address.
    #[test]
    fn resolve_session_ref_never_matches_a_title() {
        let dir = tempfile::tempdir().unwrap();
        let (id, mut log) = parent_with_three_turns(dir.path());
        log.append(
            &EntryPayload::Title {
                title: "nightly".into(),
            },
            3,
        )
        .unwrap();
        drop(log);
        let sessions = sessions_newest_first(dir.path());
        assert!(resolve_session_ref("nightly", &sessions).is_err());
        assert_eq!(resolve_session_ref(&id[..20], &sessions).unwrap(), id);
    }

    #[test]
    fn at_last_and_a_bad_reference_resolve_the_way_the_console_resolves_them() {
        let dir = tempfile::tempdir().unwrap();
        let (older, _a) = parent_with_three_turns(dir.path());
        let (newest, _b) = parent_with_three_turns(dir.path());
        assert_ne!(older, newest);

        let sessions = sessions_newest_first(dir.path());
        assert_eq!(resolve_session_ref("@last", &sessions).unwrap(), newest);
        // Past the ULID's shared timestamp half, into its random tail — two
        // sessions minted in the same millisecond share their first 10 chars.
        assert_eq!(resolve_session_ref(&older[..20], &sessions).unwrap(), older);
        assert!(resolve_session_ref("nope", &sessions)
            .unwrap_err()
            .contains("no session matches"));
        assert!(resolve_session_ref("@last", &[])
            .unwrap_err()
            .contains("none yet"));
    }

    #[test]
    fn a_cold_parent_warns_and_a_warm_one_stays_quiet() {
        let dir = tempfile::tempdir().unwrap();
        let (id, log) = parent_with_three_turns(dir.path());
        assert!(
            cold_cache_note(dir.path(), &id, CacheTtl::FiveMinutes).is_none(),
            "a session written a moment ago is warm"
        );

        let path = log.path().to_path_buf();
        // The live SessionLog keeps an exclusive write handle on Windows; a
        // second writable open collides (os error 32) until it is dropped.
        drop(log);
        let f = std::fs::File::options().write(true).open(&path).unwrap();
        f.set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(600)),
        )
        .unwrap();
        let note = cold_cache_note(dir.path(), &id, CacheTtl::FiveMinutes)
            .expect("10 minutes idle is past the 5m window");
        assert!(note.contains("full input price"), "{note}");
        // …and the same file is still warm against the 1h window.
        assert!(cold_cache_note(dir.path(), &id, CacheTtl::OneHour).is_none());
    }

    /// Find the log in the injected store whose header names `parent` — a
    /// unique planted id, so this never races another test's children the way
    /// "the newest log" would.
    fn push_user(log: &mut SessionLog, text: &str, ts: u64) -> String {
        log.append(
            &EntryPayload::Item {
                item: Item::User {
                    text: text.into(),
                    synthetic: None,
                    images: Vec::new(),
                },
            },
            ts,
        )
        .unwrap()
    }

    fn child_of(dir: &std::path::Path, parent: &str) -> Option<std::path::PathBuf> {
        hotl_store::list_sessions(dir)
            .into_iter()
            .map(|(_, path, _)| path)
            .find(|p| hotl_store::session_parent(p).as_deref() == Some(parent))
    }

    /// The spawned-fork regression. `spawn(fork: true)` used to write
    /// `parent_session_id: None`: the child was a store orphan the
    /// lineage-aware GC would not protect, and its log — whose seed lives only
    /// in memory — replayed *empty*. The naive fix is worse than the bug: the
    /// parent is live **by definition** here (it just issued the spawn), so an
    /// id alone would turn "replays incomplete" into "replays the parent's
    /// entire future".
    #[hotl_test_macros::test]
    async fn a_forked_subagent_carries_pinned_lineage_a_plain_one_carries_none() {
        let (cb, store) = test_child_builder();
        let dir = store.path().to_path_buf();
        let mut parent = SessionLog::create(&dir, "m", None, Masker::empty(), 1).unwrap();
        let parent_id = parent.session_id.clone();
        let tip = push_user(&mut parent, "explored the auth flow", 2);
        let seed = vec![Item::User {
            text: "explored the auth flow".into(),
            synthetic: None,
            images: Vec::new(),
        }];

        // Through the real `ChildBuilder` entry point, so the seed-to-lineage
        // wiring is under test and not just `spawn_child`'s signature.
        let def = hotl_tools::agents::resolve(&cb.cwd, true, "general-purpose")
            .0
            .expect("built-in");
        let handle = crate::spawn::ChildBuilder::build_fork(
            &cb,
            &def,
            "write the handoff summary",
            None,
            crate::spawn::ForkSeed {
                history: seed.clone(),
                parent_session_id: parent_id.clone(),
                parent_tip_entry_id: Some(tip.clone()),
            },
            crate::spawn::Isolation::Shared,
        )
        .expect("child spawns");
        let child_path = child_of(&dir, &parent_id).expect("the forked child records its parent");
        let child_id = hotl_store::replay(&child_path).unwrap().header.session_id;
        assert_eq!(
            hotl_store::replay(&child_path)
                .unwrap()
                .header
                .parent_tip_entry_id
                .as_deref(),
            Some(tip.as_str()),
            "the seed's read point is the horizon; an id alone would have the child \
             replay the parent's entire future"
        );

        // The live parent keeps working — the only case there is.
        push_user(&mut parent, "and then some more", 3);

        let replayed = hotl_store::replay_chain(&dir, &child_id).unwrap();
        // The seed itself rides `initial_items` and is never appended to the
        // child's log (unchanged from before this task), so replay reproduces
        // the *inherited* prefix — and, load-bearing here, nothing the parent
        // logged after the fork.
        assert_eq!(
            replayed.items, seed,
            "the child replays the parent as of the fork point, not its later work"
        );
        assert!(hotl_store::ancestor_ids(&dir, &child_id).contains(&parent_id));
        drop(handle);

        // A plain (non-fork) subagent shares no transcript, so it stays
        // lineage-free: giving it one would make GC over-retain a history it
        // never had.
        let plain = crate::spawn::ChildBuilder::build(
            &cb,
            &def,
            "unrelated subtask",
            None,
            crate::spawn::Isolation::Shared,
        )
        .expect("child spawns");
        assert!(
            child_of(&dir, &parent_id)
                .map(|p| p == child_path)
                .unwrap_or(false),
            "a plain subagent must not have recorded this parent too"
        );
        drop(plain);
    }

    /// Found by the wire-level fork proof, not by reading: `initial_items`
    /// seed the actor's head and were never appended to the log, so
    /// `replay_chain` reconstructed every session *minus its leading context
    /// block*. Harmless while a session is alive; fatal to a fork, whose
    /// projection would then start one block short of the parent's — not a
    /// prefix, no cache read, and no memory or project instructions either.
    #[test]
    fn a_fresh_sessions_seed_survives_into_its_own_replay() {
        let dir = tempfile::tempdir().unwrap();
        let seed = vec![
            Item::User {
                text: "<memory>the project uses hotl</memory>".into(),
                synthetic: Some(hotl_types::SyntheticReason::SubagentResult),
                images: Vec::new(),
            },
            Item::User {
                text: "<project_instructions>squash-merge only</project_instructions>".into(),
                synthetic: Some(hotl_types::SyntheticReason::SubagentResult),
                images: Vec::new(),
            },
        ];
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        record_fresh_seed(&mut log, &seed, 2).unwrap();
        // The conversation the session then has.
        push_user(&mut log, "explore the auth flow", 3);

        let replayed = hotl_store::replay_chain(dir.path(), &log.session_id).unwrap();
        assert_eq!(
            replayed.items[..2],
            seed[..],
            "a fork of this session inherits the same context block the session itself ran with"
        );
        assert_eq!(replayed.items.len(), 3);

        // And a fork of it re-seeds nothing: the block is already items 0..k
        // of what it inherits (D-A6).
        let forked = load_lineage(dir.path(), &log.session_id, KeepSpec::All).unwrap();
        assert_eq!(forked.items, replayed.items);
    }

    #[test]
    fn a_failed_seed_write_stops_the_open() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        log.inject_fault(hotl_store::WriteFault::FailBeforeWrite);
        let seed = vec![Item::User {
            text: "<memory>the project uses hotl</memory>".into(),
            synthetic: None,
            images: Vec::new(),
        }];
        let err = record_fresh_seed(&mut log, &seed, 2).unwrap_err();
        assert!(
            err.starts_with("could not write the opening context to the session log: "),
            "{err}"
        );
    }

    #[test]
    fn a_failed_mode_write_stops_a_resume_instead_of_running_in_the_default_mode() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        log.inject_fault(hotl_store::WriteFault::FailBeforeWrite);
        let err = copy_forward_mode(
            &mut log,
            Some("bypass".into()),
            hotl_tools::rules::PermissionMode::from_str("bypass"),
            false,
            Some(true),
            2,
        )
        .unwrap_err();
        assert!(
            err.starts_with("could not write the permission mode to the session log: "),
            "{err}"
        );
    }

    #[test]
    fn no_start_up_append_discards_its_result() {
        fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    rust_files(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        let agent =
            std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets it"))
                .join("src/agent");
        let mut files = Vec::new();
        rust_files(&agent, &mut files);
        for must in ["session/lineage.rs", "serve.rs", "session/worktree.rs"] {
            assert!(files.contains(&agent.join(must)), "{must} is not read");
        }
        let needle = concat!("let _ = log", ".append(");
        for file in files {
            let src = std::fs::read_to_string(&file).unwrap();
            assert!(
                !src.contains(needle),
                "{}: a start-up write to the session log must stop the open when it fails",
                file.display()
            );
        }
    }

    #[test]
    fn a_fresh_seed_costs_one_fsync() {
        let dir = tempfile::tempdir().unwrap();
        let seed: Vec<Item> = (0..4)
            .map(|n| Item::User {
                text: format!("<context>block {n}</context>"),
                synthetic: Some(hotl_types::SyntheticReason::SubagentResult),
                images: Vec::new(),
            })
            .collect();
        let mut log = SessionLog::create(dir.path(), "m", None, Masker::empty(), 1).unwrap();
        let before = log.fsync_count();

        record_fresh_seed(&mut log, &seed, 2).unwrap();

        assert_eq!(log.fsync_count(), before + 1);
        let replayed = hotl_store::replay_chain(dir.path(), &log.session_id).unwrap();
        assert_eq!(replayed.items, seed);
    }

    #[test]
    fn a_resume_inherits_the_chains_color() {
        let dir = tempfile::tempdir().unwrap();
        let (parent_id, mut parent) = parent_with_three_turns(dir.path());
        parent
            .append(
                &EntryPayload::ColorSet {
                    color: Some("pink".into()),
                },
                3,
            )
            .unwrap();
        let resumed = load_lineage(dir.path(), &parent_id, KeepSpec::All).unwrap();
        assert_eq!(resumed.color.as_deref(), Some("pink"));
        let mut sid = parent_id;
        for _ in 0..=hotl_store::LINEAGE_DEPTH_CAP {
            let resumed = load_lineage(dir.path(), &sid, KeepSpec::All).unwrap();
            assert_eq!(resumed.color.as_deref(), Some("pink"));
            sid = create_session_log(dir.path(), "m", Masker::empty(), 9, Some(&resumed), false)
                .unwrap()
                .session_id
                .clone();
        }
        let deep = load_lineage(dir.path(), &sid, KeepSpec::All).unwrap();
        assert_eq!(deep.color.as_deref(), Some("pink"));
    }

    #[test]
    fn a_fork_does_not_inherit_the_parents_name() {
        let dir = tempfile::tempdir().unwrap();
        let (parent_id, mut parent) = parent_with_three_turns(dir.path());
        parent
            .append(
                &EntryPayload::Rename {
                    name: "auth-explore".into(),
                },
                3,
            )
            .unwrap();

        let resumed = load_lineage(dir.path(), &parent_id, KeepSpec::All).unwrap();
        assert_eq!(
            resumed.inherited_name.as_deref(),
            Some("auth-explore"),
            "the name is reported…"
        );
        // …and the Fork arm simply never adopts it — two live sessions sharing
        // one name would break `-r <name>` resolution outright (D-A3). The
        // factory's `Load` arm is the only caller that reads this field.
        let child =
            create_session_log(dir.path(), "m", Masker::empty(), 9, Some(&resumed), true).unwrap();
        assert_eq!(
            hotl_store::session_name(child.path()),
            None,
            "the fork's own log carries no rename until the user gives it one"
        );
    }
}
