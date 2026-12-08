pub(crate) mod args;
pub(crate) mod surface;

use crate::agent::headless::args::parse_args;
use crate::agent::headless::args::set_launch_flags;
use crate::agent::headless::args::Args;
use crate::agent::headless::args::LaunchFlags;
use crate::agent::headless::args::Prompt;
use crate::agent::headless::surface::write_stdout;
use crate::agent::headless::surface::Surface;
use crate::agent::paths::data_dir;
use crate::agent::paths::sessions_dir;
use crate::agent::provider_select::select_provider;
use crate::agent::scaffold::container::warm_sandbox_probe;
use crate::agent::scaffold::headless_sandbox_warning;
use crate::agent::scaffold::plan_mirror_at;
use crate::agent::scaffold::print_warnings;
use crate::agent::scaffold::scaffold;
use crate::agent::scaffold::Scaffold;
use crate::agent::session::lineage::cold_cache_note;
use crate::agent::session::lineage::headless_lineage;
use crate::agent::session_open;
use hotl_platform::EnvSecrets;
use hotl_provider::CacheTtl;
use hotl_tools::sandbox;
use std::path::PathBuf;
use std::sync::Arc;

pub(crate) async fn agent_main(
    args: Vec<String>,
    loaded: Result<crate::config::Config, crate::config::ConfigError>,
) -> i32 {
    let mut parsed = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(code) => return code,
    };
    let cfg = crate::config::Config::or_refuse(loaded);
    set_launch_flags(LaunchFlags {
        plan: parsed.plan,
        sandbox: parsed.sandbox.clone(),
    });
    warm_sandbox_probe(&cfg);
    let prompt = headless_prompt(parsed.prompt.take(), parsed.goal.as_deref());
    match (parsed.schema.take(), prompt) {
        (Some(schema), Some(prompt)) => match prompt.resolve() {
            Ok((text, _)) => structured_main(&text, &schema, parsed.name, cfg).await,
            Err(code) => code,
        },
        (None, Some(prompt)) => match prompt.resolve() {
            Ok((text, typed)) => run_session(parsed, text, typed, cfg).await,
            Err(code) => code,
        },
        // Reachable via e.g. `hotl --json` with no -p (main.rs routes any
        // headless flag here); the interactive console is bare `hotl`.
        (_, None) => {
            eprintln!(
                "hotl: -p \"prompt\" (or --goal <condition>) is required headless — the interactive console is bare `hotl` in a terminal"
            );
            2
        }
    }
}

/// `--goal` alone is a run whose prompt is the condition — "the condition
/// itself as the directive" (0048). An explicit `-p` wins; stdin is never
/// consulted on the goal's behalf.
pub(crate) fn headless_prompt(prompt: Option<Prompt>, goal: Option<&str>) -> Option<Prompt> {
    prompt.or_else(|| goal.map(|g| Prompt::Text(g.to_string())))
}

/// `hotl -p "…" --json-schema <file>` (T2): run one headless turn, validate the
/// answer against the schema (with bounded retry), print the JSON or exit 1.
pub(crate) async fn structured_main(
    prompt: &str,
    schema_path: &std::path::Path,
    name: Option<String>,
    cfg: crate::config::Config,
) -> i32 {
    let schema: serde_json::Value = match std::fs::read_to_string(schema_path)
        .map_err(|e| e.to_string())
        .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))
    {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "hotl: could not read --json-schema `{}`: {e}",
                schema_path.display()
            );
            return 2;
        }
    };
    let secrets = EnvSecrets;
    let (provider, model, key_source, provider_warnings) = match select_provider(&cfg, &secrets) {
        Ok(selected) => selected,
        Err(msg) => {
            eprintln!("hotl: {msg}");
            return 1;
        }
    };
    let _wire_arm = provider.arm();
    let scaffold = match scaffold(
        provider,
        model,
        &secrets,
        &cfg,
        key_source,
        provider_warnings,
    )
    .await
    {
        Ok(s) => s,
        Err(msg) => {
            eprintln!("hotl: {msg}");
            return 1;
        }
    };
    print_warnings(&scaffold.warnings);
    print_warnings(&headless_sandbox_warning(&sandbox::probe()));
    let base = scaffold.cwd.clone();
    let spec_schema = schema.clone();
    let (_scaffold, opened) =
        session_open::open_off_thread(scaffold, Arc::new(cfg), move |store| {
            session_open::structured_spec(name, &spec_schema, base, store)
        })
        .await;
    let opened = match opened {
        Ok(o) => o,
        Err(e) => {
            let code = e.exit_code();
            eprintln!("hotl: {}", String::from(e));
            return code;
        }
    };
    print_warnings(&opened.session.warnings);
    let mut handle = opened.session.handle;
    let result = crate::structured::run_structured(
        &mut handle,
        &schema,
        prompt,
        crate::structured::MAX_RETRIES,
    )
    .await;
    // Finding 1 fix: this is a one-shot CLI exit path — drain in-flight
    // `Notification` hook tasks and await the actor's (now synchronous)
    // `SessionEnd` hook before `main.rs::block_on` drops its runtime.
    handle
        .finish(hotl_engine::hooks::NOTIFICATION_TIMEOUT)
        .await;
    match result {
        Ok(value) => write_stdout(&format!("{value}\n")),
        Err(e) => {
            eprintln!("hotl: {e}");
            1
        }
    }
}

pub(crate) async fn run_session(
    mut args: Args,
    prompt: String,
    typed: bool,
    cfg: crate::config::Config,
) -> i32 {
    // The worktree's cheap refusals (0065) before a provider is even selected.
    if let Some(arg) = &args.worktree {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        if let Err(e) = hotl_store::worktree::SessionWorktree::precheck(&cwd, arg.name()) {
            eprintln!("hotl: {e}");
            return 2;
        }
    }
    // Resolved before the provider is even selected: a bad `--fork-from` is a
    // usage error, and paying for a scaffold to discover it is silly.
    let (lineage, is_fork) = match headless_lineage(
        &sessions_dir(),
        args.resume.as_deref(),
        args.fork_from.as_deref(),
        args.keep,
        args.keep_turns,
    ) {
        Ok(Some((l, is_fork))) => (Some(l), is_fork),
        Ok(None) => (None, false),
        Err(msg) => {
            eprintln!("hotl: {msg}");
            return 2;
        }
    };
    // Headless keeps the 5m default TTL (only the TUI/ACP paths buy the 1h
    // write premium), so that is the window a `-p` pipeline is racing.
    if let Some(l) = &lineage {
        if let Some(note) = cold_cache_note(&sessions_dir(), &l.parent_id, CacheTtl::FiveMinutes) {
            eprintln!("hotl: {note}");
        }
    }
    let secrets = EnvSecrets;
    let (provider, model, key_source, provider_warnings) = match select_provider(&cfg, &secrets) {
        Ok(selected) => selected,
        Err(msg) => {
            eprintln!("hotl: {msg}");
            return 1;
        }
    };
    // §S3.2: arm the connection pool now, concurrent with scaffold()'s
    // registry/skill walk and SessionLog::create below — the handshake
    // overlaps disk-bound setup instead of sitting in front of the first
    // real sample (the client's pool is shared, so that sample just joins
    // whatever the warm request already started). Held for the rest of this
    // one-shot session so a still-in-flight warm request survives past
    // `scaffold`; harmless to keep alive longer than needed since a
    // finished warm task's guard is a no-op on drop.
    let _wire_arm = provider.arm();
    let scaffold = match scaffold(
        provider,
        model,
        &secrets,
        &cfg,
        key_source,
        provider_warnings,
    )
    .await
    {
        Ok(s) => s,
        Err(msg) => {
            eprintln!("hotl: {msg}");
            return 1;
        }
    };
    print_warnings(&scaffold.warnings);
    print_warnings(&headless_sandbox_warning(&sandbox::probe()));

    let base = scaffold.cwd.clone();
    let mut spec_args = Args {
        name: args.name.take(),
        worktree: args.worktree.take(),
        goal: args.goal.take(),
        ephemeral: args.ephemeral,
        no_worktree: args.no_worktree,
        ..Args::default()
    };
    let (scaffold, opened) = session_open::open_off_thread(scaffold, Arc::new(cfg), move |store| {
        session_open::headless_spec(&mut spec_args, lineage, is_fork, base, store)
    })
    .await;
    let opened = match opened {
        Ok(o) => o,
        Err(e) => {
            let code = e.exit_code();
            eprintln!("hotl: {}", String::from(e));
            return code;
        }
    };
    print_warnings(&opened.session.warnings);
    let crate::acp::SessionOpen {
        handle,
        lease: _lease,
        plan,
        mode,
        ..
    } = opened.session;
    let running_bare = opened
        .running_model
        .split_once('/')
        .map_or(opened.running_model.as_str(), |(_, m)| m)
        .to_string();
    let mut surface = match Surface::new(
        handle,
        args.json_events,
        scaffold.config.max_turns,
        running_bare,
    ) {
        Ok(surface) => surface.with_mode(mode),
        Err(e) => {
            eprintln!("hotl: could not start: {e}");
            return 1;
        }
    };
    if plan {
        let workspace = opened.root.unwrap_or_else(|| scaffold.cwd.clone());
        let mirror = plan_mirror_at(scaffold.plan_repo_dir.as_deref(), &workspace);
        surface = surface.in_plan_mode(workspace, mirror).await;
    }
    // 0075 T4: the shell trace rides after the expanded prompt, masked and
    // enveloped untrusted. `-p` only — the `: ` plugin never produces more.
    let text = crate::shell_trace::append_trace(
        crate::setup::expand_file_refs(&prompt, &headless_file_refs(&scaffold, typed)),
        args.shell_trace.as_deref(),
        &scaffold.masker(),
    );
    surface.handle.prompt(text).await;
    crate::timing::mark("prompt_sent");
    crate::timing::add(crate::timing::Count::Fsyncs, opened.startup_fsyncs);
    let code = surface.run_until_idle().await;
    // Finding 1 fix: this is a one-shot CLI exit path — `main.rs::block_on`
    // drops its `current_thread` runtime the instant this function returns,
    // which used to silently kill any in-flight detached `Notification` hook
    // task and race `SessionEnd`. `Surface` has no `Drop` impl, so moving
    // `handle` out (rather than just letting `surface` fall out of scope) is
    // safe and lets `finish` consume it: drain in-flight notifications, then
    // await the actor's shutdown (which now runs `SessionEnd` synchronously)
    // before returning.
    surface.finish().await;
    code
}

fn headless_file_refs(scaffold: &Scaffold, typed: bool) -> crate::setup::FileRefPolicy {
    if !typed {
        return crate::setup::FileRefPolicy::not_typed();
    }
    crate::setup::FileRefPolicy::typed(
        scaffold.deps.rules.clone(),
        &scaffold.deps.config_dir,
        &data_dir(),
        crate::config::home_dir().as_deref(),
    )
}

#[cfg(test)]
mod timing_tests {
    use super::*;
    use crate::testsupport::runs_in_its_own_process;
    use hotl_testkit::fake_anthropic::{FakeAnthropic, Script};

    const MARKS: [&str; 15] = [
        "args",
        "config",
        "runtime",
        "provider",
        "key_helper",
        "rules",
        "sandbox_probe",
        "registry",
        "project_id",
        "session_log",
        "seed_built",
        "seed_logged",
        "actor",
        "prompt_sent",
        "first_byte",
    ];

    fn config_loads(text: &str) -> u64 {
        let tail = text
            .split("config loads ")
            .nth(1)
            .unwrap_or_else(|| panic!("{text}"));
        tail.split(',').next().unwrap().parse().unwrap()
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_headless_run_reports_every_startup_mark() {
        if !runs_in_its_own_process(module_path!(), "a_headless_run_reports_every_startup_mark") {
            return;
        }
        let server = tokio::runtime::Runtime::new().unwrap();
        let fake = server.block_on(FakeAnthropic::start(Script::default()));
        std::env::set_var("HOTL_PROVIDER_BASE_URL", fake.base_url());
        crate::timing::switch_on();
        let code = crate::block_on(|loaded| agent_main(vec!["-p".into(), "hello".into()], loaded));
        assert_eq!(code, 0);
        std::thread::sleep(std::time::Duration::from_millis(200));
        let text = crate::timing::text().expect("the switch is on");
        assert!(
            text.starts_with("hotl: start-up timing (ms since process start)\n"),
            "{text}"
        );
        for mark in MARKS {
            let lines = text
                .lines()
                .filter(|l| l.starts_with(&format!("  {mark}  ")))
                .count();
            assert_eq!(lines, 1, "{mark}:\n{text}");
        }
        assert_eq!(config_loads(&text), 1, "{text}");
    }
}
