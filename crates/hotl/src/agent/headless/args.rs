use std::path::PathBuf;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LaunchFlags {
    pub plan: bool,
    pub sandbox: Option<String>,
}

static LAUNCH_FLAGS: std::sync::OnceLock<LaunchFlags> = std::sync::OnceLock::new();

pub(crate) fn set_launch_flags(flags: LaunchFlags) {
    let _ = LAUNCH_FLAGS.set(flags);
}

pub(crate) fn launch_flags() -> LaunchFlags {
    LAUNCH_FLAGS.get().cloned().unwrap_or_default()
}

pub(crate) fn plan_request(flag: bool, env: Option<String>) -> Option<String> {
    if flag {
        Some("1".to_string())
    } else {
        env
    }
}

pub(crate) fn sandbox_request(flag: Option<String>, env: Option<String>) -> Option<String> {
    flag.or(env)
}

/// `(-p prompt, --json)`; `Err(exit_code)` on bad usage.
/// Where the headless prompt comes from. `-p -`, and a bare `-p`, mean
/// stdin — the shape people actually type when piping.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Prompt {
    Text(String),
    Stdin,
}

impl Prompt {
    /// Resolve to the prompt text, reading stdin to EOF when that is the
    /// source. `Err` carries the exit code.
    pub(crate) fn resolve(self) -> Result<(String, bool), i32> {
        let typed = matches!(self, Prompt::Text(_));
        let text = match self {
            Prompt::Text(t) => t,
            Prompt::Stdin => {
                use std::io::IsTerminal;
                // A tty with no prompt is the old usage error, not a hang
                // waiting for someone to type a document and press Ctrl-D.
                if std::io::stdin().is_terminal() {
                    eprintln!("hotl: -p requires a prompt (or pipe one in: `echo … | hotl -p -`)");
                    return Err(2);
                }
                let mut buf = String::new();
                if let Err(e) = std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf) {
                    eprintln!("hotl: could not read the prompt from stdin: {e}");
                    return Err(2);
                }
                buf
            }
        };
        if text.trim().is_empty() {
            eprintln!("hotl: -p requires a prompt");
            return Err(2);
        }
        Ok((text, typed))
    }
}

#[derive(Debug, Default)]
pub(crate) struct Args {
    pub(crate) prompt: Option<Prompt>,
    pub(crate) json_events: bool,
    pub(crate) schema: Option<PathBuf>,
    /// `--shell-trace FILE` (0075 T4): the zsh plugin's record of the last
    /// command, appended to the prompt masked and enveloped untrusted.
    pub(crate) shell_trace: Option<PathBuf>,
    pub(crate) name: Option<String>,
    /// `--plan`: start with the plan overlay on, whatever the mode resolves to.
    pub(crate) plan: bool,
    /// `--fork-from <n|id|name|@last>`: seed this run with another session's
    /// history. Unresolved here — resolution needs the sessions dir, which
    /// argument parsing must stay free of to stay testable.
    pub(crate) fork_from: Option<String>,
    pub(crate) keep: Option<usize>,
    pub(crate) keep_turns: Option<usize>,
    /// `--goal <condition>`: run the goal loop headless — the turn keeps
    /// continuing until the evaluator judges the condition met/impossible.
    pub(crate) goal: Option<String>,
    /// `--ephemeral`: the log lives in a temp dir for the run and is removed
    /// at exit. Sub-agents of the run vanish with it.
    pub(crate) ephemeral: bool,
    /// `--resume <id|name|@last>`: continue a session headless — the ACP
    /// `Load` shape, a new log pinned to the chain's tip.
    pub(crate) resume: Option<String>,
    /// `-w [name]` (0065): work in a git worktree on that branch.
    pub(crate) worktree: Option<crate::tui::WorktreeArg>,
    /// `--no-worktree`: resume in the main checkout.
    pub(crate) no_worktree: bool,
    pub(crate) sandbox: Option<String>,
}

pub(crate) fn read_as_flag(who: &str, arg: &str) -> String {
    let mut shown: String = arg.chars().take(40).collect();
    if shown.len() < arg.len() {
        shown.push('…');
    }
    format!(
        "{who}: \"{shown}\" was read as a flag. A prompt that starts with - goes after --: \
         hotl -p -- \"…\""
    )
}

pub(crate) fn unknown_argument(who: &str, other: &str) -> String {
    if other.starts_with('-') && other.contains(' ') {
        return read_as_flag(who, other);
    }
    if who == "hotl" {
        format!("{who}: unknown argument `{other}` (try --help)")
    } else {
        format!("{who}: unknown argument `{other}`")
    }
}

pub(crate) fn parse_args(args: Vec<String>) -> Result<Args, i32> {
    parse_args_as("hotl", args)
}

pub(crate) fn headless_args_parse(who: &str, args: &[String]) -> bool {
    parse_args_as(who, args.to_vec()).is_ok()
}

fn parse_args_as(who: &str, args: Vec<String>) -> Result<Args, i32> {
    let mut prompt: Option<Prompt> = None;
    let mut json_events = false;
    let mut shell_trace: Option<PathBuf> = None;
    let mut schema: Option<PathBuf> = None;
    let mut name: Option<String> = None;
    let mut plan = false;
    let mut fork_from: Option<String> = None;
    let mut keep: Option<usize> = None;
    let mut keep_turns: Option<usize> = None;
    let mut goal: Option<String> = None;
    let mut ephemeral = false;
    let mut resume: Option<String> = None;
    let mut worktree: Option<crate::tui::WorktreeArg> = None;
    let mut no_worktree = false;
    let mut sandbox: Option<String> = None;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            // Optional value, the `-r` peek pattern.
            "-w" | "--worktree" => {
                worktree = Some(match iter.as_slice().first() {
                    Some(next) if !next.starts_with('-') => {
                        crate::tui::WorktreeArg::Named(iter.next().expect("peeked"))
                    }
                    _ => crate::tui::WorktreeArg::Derived,
                })
            }
            "--no-worktree" => no_worktree = true,
            // `-p -` and a bare `-p` both read stdin. A following flag is
            // not a prompt: `-p --json` means "prompt on stdin, JSON out".
            "-p" | "--print" => {
                prompt = Some(match iter.as_slice().first() {
                    Some(next) if next == "-" => {
                        iter.next();
                        Prompt::Stdin
                    }
                    Some(next) if next.starts_with('-') => Prompt::Stdin,
                    None => Prompt::Stdin,
                    _ => Prompt::Text(iter.next().expect("peeked")),
                })
            }
            "--json" => json_events = true,
            // The plan axis, not a mode: `--plan` composes with whatever
            // `[permissions] mode` resolves to, headless or interactive.
            "--plan" => plan = true,
            "--ephemeral" => ephemeral = true,
            "--sandbox" => match iter.next() {
                Some(v) if v == hotl_tools::sandbox::CONTAINER_SANDBOX_VALUE => sandbox = Some(v),
                _ => {
                    eprintln!("{who}: {SANDBOX_FLAG_ERROR}");
                    return Err(2);
                }
            },
            "-r" | "--resume" => match iter.next() {
                Some(v) if !v.starts_with('-') => resume = Some(v),
                _ => {
                    eprintln!(
                        "{who}: {arg} needs a session when used with -p: an id, a name, or @last \
                         (hotl sessions lists them)"
                    );
                    return Err(2);
                }
            },
            "--" => {
                let rest: Vec<String> = iter.by_ref().collect();
                match (rest.as_slice(), &prompt) {
                    ([text], Some(Prompt::Stdin)) => prompt = Some(Prompt::Text(text.clone())),
                    _ => {
                        eprintln!(
                            "{who}: -- takes one prompt after -p: hotl -p -- \"- [ ] finish the list\""
                        );
                        return Err(2);
                    }
                }
            }
            "--json-schema" | "--shell-trace" => {
                let Some(v) = iter.next() else {
                    eprintln!("{who}: {arg} needs a value");
                    return Err(2);
                };
                if arg == "--json-schema" {
                    schema = Some(PathBuf::from(v));
                } else {
                    shell_trace = Some(PathBuf::from(v));
                }
            }
            "--fork-from" | "--keep" | "--keep-turns" => {
                let Some(v) = iter.next() else {
                    eprintln!("{who}: {arg} needs a value");
                    return Err(2);
                };
                let number = |raw: &str| -> Result<usize, i32> {
                    raw.parse().map_err(|_| {
                        eprintln!("{who}: {arg} needs a non-negative whole number, got `{raw}`");
                        2
                    })
                };
                match arg.as_str() {
                    "--fork-from" => fork_from = Some(v),
                    "--keep" => keep = Some(number(&v)?),
                    _ => keep_turns = Some(number(&v)?),
                }
            }
            "-n" | "--name" => {
                match iter
                    .next()
                    .as_deref()
                    .and_then(hotl_types::normalize_session_name)
                {
                    Some(n) => name = Some(n),
                    None => {
                        eprintln!("{who}: -n/--name needs a value of 1–64 chars");
                        return Err(2);
                    }
                }
            }
            "--goal" => match iter.next().as_deref().and_then(hotl_types::normalize_goal) {
                Some(g) => goal = Some(g),
                None => {
                    eprintln!(
                        "{who}: --goal needs a completion condition of 1–{} chars",
                        hotl_types::GOAL_MAX_CHARS
                    );
                    return Err(2);
                }
            },
            other => {
                eprintln!("{}", unknown_argument(who, other));
                return Err(2);
            }
        }
    }
    if schema.is_some() && prompt.is_none() {
        eprintln!("{who}: --json-schema requires -p \"<prompt>\"");
        return Err(2);
    }
    // `structured_main` is its own session-construction path and does not seed
    // from a lineage. Say so rather than accepting the flag and ignoring it.
    if schema.is_some() && fork_from.is_some() {
        eprintln!("{who}: --fork-from is not supported with --json-schema");
        return Err(2);
    }
    // Same posture for the goal loop: a structured run is one validated
    // turn by construction.
    if schema.is_some() && goal.is_some() {
        eprintln!("{who}: --goal is not supported with --json-schema");
        return Err(2);
    }
    if schema.is_some() && ephemeral {
        eprintln!("{who}: --ephemeral is not supported with --json-schema");
        return Err(2);
    }
    if schema.is_some() && resume.is_some() {
        eprintln!("{who}: --resume is not supported with --json-schema");
        return Err(2);
    }
    // The shared check owns resume-vs-fork, --keep-without-a-fork and the
    // two-coordinates rules, in the same words the console uses.
    if let Err(e) =
        crate::tui::check_lineage_flags(resume.is_some(), fork_from.is_some(), keep, keep_turns)
    {
        eprintln!("{who}: {e}");
        return Err(2);
    }
    if let Err(e) =
        crate::tui::check_worktree_flags(worktree.is_some(), resume.is_some(), no_worktree)
    {
        eprintln!("{who}: {e}");
        return Err(2);
    }
    // `structured_main` is its own construction path; no root is threaded.
    if schema.is_some() && worktree.is_some() {
        eprintln!("{who}: -w/--worktree is not supported with --json-schema");
        return Err(2);
    }
    let name = name.or_else(|| crate::tui::implied_name(worktree.as_ref()));
    Ok(Args {
        prompt,
        json_events,
        schema,
        shell_trace,
        name,
        plan,
        fork_from,
        keep,
        keep_turns,
        goal,
        ephemeral,
        resume,
        worktree,
        no_worktree,
        sandbox,
    })
}

pub(crate) const SANDBOX_FLAG_ERROR: &str =
    "--sandbox takes one value, container-sandbox: run shell commands with no kernel sandbox \
     because this machine is a disposable container (needs bypass mode)";
