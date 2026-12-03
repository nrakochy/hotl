use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const WRONG_TYPED: &str = "[permissions]\nmode = \"ask\"\n[behavior]\nmax_turns = \"5\"\n";
const REFUSAL: &str = "could not be loaded";

struct Home {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Home {
    fn with_config(text: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        for sub in ["home", "xdg-config/hotl", "xdg-data", "xdg-runtime", "work"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        std::fs::write(root.join("xdg-config/hotl/config.toml"), text).unwrap();
        Home { _dir: dir, root }
    }

    fn data(&self) -> PathBuf {
        self.root.join("xdg-data")
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with(args, &[])
    }

    #[allow(clippy::disallowed_methods)]
    fn run_with(&self, args: &[&str], vars: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_hotl"));
        cmd.args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("xdg-config"))
            .env("XDG_DATA_HOME", self.data())
            .env("XDG_RUNTIME_DIR", self.root.join("xdg-runtime"))
            .current_dir(self.root.join("work"))
            .envs(vars.iter().copied())
            .stdin(Stdio::null());
        cmd.output().expect("hotl runs")
    }
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files_under(&path));
        } else {
            found.push(path);
        }
    }
    found
}

fn on_loopback(rest: &str) -> String {
    format!("[provider]\nbase_url = \"http://127.0.0.1:9\"\n\n{rest}")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn headless_refuses_a_config_with_a_wrong_typed_value() {
    let home = Home::with_config(WRONG_TYPED);
    let out = home.run(&["-p", "hi"]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains(REFUSAL), "{stderr}");
    assert!(stderr.contains("max_turns"), "{stderr}");
    assert_eq!(stderr.matches(REFUSAL).count(), 1, "{stderr}");
    let sessions = files_under(&home.data().join("hotl/sessions"));
    assert!(sessions.is_empty(), "{sessions:?}");
}

#[test]
fn bg_refuses_a_broken_config_before_starting_a_server() {
    let home = Home::with_config(WRONG_TYPED);
    let out = home.run(&["bg", "hi"]);
    let stdout = text(&out.stdout);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stdout}{stderr}");
    assert!(!stdout.contains("started background session"), "{stdout}");
    assert!(stderr.contains(REFUSAL), "{stderr}");
}

#[test]
fn bg_refuses_what_the_server_would_refuse_before_starting_it() {
    for (config, vars, want) in [
        (
            "[[deny]]\ntool = \"read\"\npath_prefix = 5\n",
            &[][..],
            "hotl: config.toml [[deny]] could not be read, so hotl did not start: ",
        ),
        (
            "[[hook]]\nevent = \"pre-tool\"\ncommand = \"guard\"\n",
            &[][..],
            "hotl: ",
        ),
        (
            "",
            &[("HOTL_MAX_COST_USD", "$5")][..],
            "hotl: HOTL_MAX_COST_USD=`$5` is not an amount in dollars",
        ),
    ] {
        let home = Home::with_config(&on_loopback(config));
        let out = home.run_with(&["bg", "hi"], vars);
        let stdout = text(&out.stdout);
        let stderr = text(&out.stderr);
        assert!(!out.status.success(), "{config}: {stdout}{stderr}");
        assert!(
            !stdout.contains("started background session"),
            "{config}: {stdout}"
        );
        assert!(stderr.starts_with(want), "{config}: {stderr}");
        let run = files_under(&home.data().join("hotl/run"));
        assert!(run.is_empty(), "{config}: {run:?}");
    }
}

#[test]
fn gc_refuses_a_broken_config() {
    let home = Home::with_config(WRONG_TYPED);
    let out = home.run(&["gc"]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains(REFUSAL), "{stderr}");
}

#[test]
fn setup_and_doctor_still_run_with_a_broken_config() {
    let home = Home::with_config(WRONG_TYPED);
    for args in [&["setup"][..], &["doctor"][..]] {
        let out = home.run(args);
        let all = format!("{}{}", text(&out.stdout), text(&out.stderr));
        assert!(out.status.code().is_some(), "{args:?}: {all}");
        assert!(!all.contains(REFUSAL), "{args:?}: {all}");
    }
}

#[test]
fn headless_refuses_a_deny_rule_that_does_not_parse() {
    let home = Home::with_config(&on_loopback("[[deny]]\ntool = \"read\"\npath_prefix = 5\n"));
    let out = home.run_with(&["-p", "hi"], &[("ANTHROPIC_API_KEY", "sk-ant-test")]);
    let stderr = text(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(
        stderr.contains("config.toml [[deny]] could not be read, so hotl did not start: "),
        "{stderr}"
    );
    assert!(
        stderr.contains("A deny rule that is not loaded blocks nothing."),
        "{stderr}"
    );
    let sessions = files_under(&home.data().join("hotl/sessions"));
    assert!(sessions.is_empty(), "{sessions:?}");
}

#[test]
fn headless_refuses_a_hook_with_a_misspelled_event() {
    let home = Home::with_config(&on_loopback(
        "[[hook]]\nevent = \"pre-tool\"\ncommand = \"guard\"\n",
    ));
    let out = home.run_with(&["-p", "hi"], &[("ANTHROPIC_API_KEY", "sk-ant-test")]);
    let stderr = text(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(
        stderr.contains(
            "config.toml [[hook]] event = \"pre-tool\" is not an event (pre_tool, post_tool, \
             user_prompt, notification, stop, session_end, pre_compact, post_compact), so hotl \
             did not start."
        ),
        "{stderr}"
    );
    let sessions = files_under(&home.data().join("hotl/sessions"));
    assert!(sessions.is_empty(), "{sessions:?}");
    let doctor = home.run(&["doctor"]);
    let report = format!("{}{}", text(&doctor.stdout), text(&doctor.stderr));
    assert!(
        report.contains("hooks: config.toml [[hook]] event = \"pre-tool\""),
        "{report}"
    );
}

#[test]
fn headless_runs_past_a_bad_allow_rule_with_a_warning() {
    let home = Home::with_config(&on_loopback("[[allow]]\ntool = \"bash\"\nprefix = 5\n"));
    let out = home.run_with(&["-p", "hi"], &[("ANTHROPIC_API_KEY", "sk-ant-test")]);
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("config.toml [[allow]] ignored: "),
        "{stderr}"
    );
    assert!(
        stderr.contains(" — no allow rule is in force; [[deny]] rules still apply"),
        "{stderr}"
    );
    assert!(!stderr.contains("did not start"), "{stderr}");
}

const KEEP_ONE: &str = "[retention]\nmax_sessions = 1\n";

fn with_three_sessions() -> Home {
    let home = Home::with_config(KEEP_ONE);
    let sessions = home.data().join("hotl/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    for id in ["01OLDSESSIONA", "01OLDSESSIONB", "01OLDSESSIONC"] {
        std::fs::write(sessions.join(format!("{id}.jsonl")), "{}\n").unwrap();
    }
    home
}

fn session_count(home: &Home) -> usize {
    files_under(&home.data().join("hotl/sessions")).len()
}

#[test]
fn gc_help_prunes_nothing() {
    let home = with_three_sessions();
    let out = home.run(&["gc", "--help"]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}{}", text(&out.stderr));
    assert!(
        stdout.starts_with("usage: hotl gc [--dry-run|-n] [--days N] [--keep N]\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "\n  --days or --keep typed on a terminal asks before deleting; --yes (-y) skips the \
             question.\n  with --dry-run nothing is deleted, --yes or not.\n"
        ),
        "{stdout}"
    );
    assert_eq!(session_count(&home), 3);
}

#[test]
fn gc_dryrun_typo_prunes_nothing() {
    let home = with_three_sessions();
    let out = home.run(&["gc", "--dryrun"]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("hotl gc: unknown argument `--dryrun`"),
        "{stderr}"
    );
    assert!(stderr.contains("usage: hotl gc"), "{stderr}");
    assert_eq!(session_count(&home), 3);
}

#[test]
fn setup_help_writes_nothing() {
    let home = with_three_sessions();
    let config = home.root.join("xdg-config/hotl/config.toml");
    std::fs::remove_file(&config).unwrap();
    let out = home.run(&["setup", "--help"]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}{}", text(&out.stderr));
    assert!(stdout.starts_with("usage: hotl setup"), "{stdout}");
    assert!(!config.exists());
}

#[test]
fn bg_help_starts_nothing() {
    let home = with_three_sessions();
    let out = home.run(&["bg", "--help"]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}{}", text(&out.stderr));
    assert!(stdout.starts_with("usage: hotl bg"), "{stdout}");
    assert!(!stdout.contains("started background session"), "{stdout}");
    let run = files_under(&home.data().join("hotl/run"));
    assert!(run.is_empty(), "{run:?}");
}

#[test]
fn doctor_help_prints_usage() {
    let home = with_three_sessions();
    let out = home.run(&["doctor", "--help"]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}{}", text(&out.stderr));
    assert!(stdout.starts_with("usage: hotl doctor"), "{stdout}");
}

#[test]
fn acp_help_prints_usage_and_exits() {
    let home = with_three_sessions();
    let out = home.run(&["acp", "--help"]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}{}", text(&out.stderr));
    assert!(stdout.starts_with("usage: hotl acp"), "{stdout}");
}

#[test]
fn headless_refuses_a_spend_cap_it_cannot_read() {
    let home = Home::with_config(&on_loopback(""));
    let out = home.run_with(
        &["-p", "hi"],
        &[
            ("ANTHROPIC_API_KEY", "sk-test-not-used"),
            ("HOTL_MAX_COST_USD", "$5"),
        ],
    );
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("hotl: HOTL_MAX_COST_USD=`$5` is not an amount in dollars"),
        "{stderr}"
    );
    assert!(stderr.contains("did not start"), "{stderr}");
    let sessions = files_under(&home.data().join("hotl/sessions"));
    assert!(sessions.is_empty(), "{sessions:?}");
}

#[test]
fn headless_refuses_a_cap_variable_that_is_set_but_empty() {
    for (name, want) in [
        (
            "HOTL_MAX_COST_USD",
            "hotl: HOTL_MAX_COST_USD=`` is not an amount in dollars (write 5 or 2.50), so hotl \
             did not start: the spend cap would be off.",
        ),
        (
            "HOTL_MAX_TOOL_CALLS",
            "hotl: HOTL_MAX_TOOL_CALLS=`` is not a whole number, so hotl did not start: the \
             tool-call cap would be off.",
        ),
        (
            "HOTL_MAX_TURNS",
            "hotl: HOTL_MAX_TURNS=`` is not a whole number (-1 removes the cap), so hotl did \
             not start: the step cap would be off.",
        ),
    ] {
        let home = Home::with_config(&on_loopback(""));
        let out = home.run_with(
            &["-p", "hi"],
            &[("ANTHROPIC_API_KEY", "sk-test-not-used"), (name, "")],
        );
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{name}: {stderr}");
        assert!(stderr.contains(want), "{name}: {stderr}");
        let sessions = files_under(&home.data().join("hotl/sessions"));
        assert!(sessions.is_empty(), "{name}: {sessions:?}");
    }
}

fn snapshot(home: &Home) -> Vec<(PathBuf, Vec<u8>)> {
    let mut all: Vec<(PathBuf, Vec<u8>)> = files_under(&home.root)
        .into_iter()
        .map(|p| {
            let bytes = std::fs::read(&p).unwrap_or_default();
            (p, bytes)
        })
        .collect();
    all.sort();
    all
}

fn assert_refused_untouched(home: &Home, args: &[&str], cmd: &str, bad: &str) {
    let before = snapshot(home);
    let out = home.run(args);
    let stdout = text(&out.stdout);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{args:?}: {stdout}{stderr}");
    assert!(
        stderr.contains(&format!("hotl {cmd}: unknown argument `{bad}`")),
        "{args:?}: {stderr}"
    );
    assert!(stderr.contains("usage:"), "{args:?}: {stderr}");
    assert!(
        stderr.contains(&format!("hotl {cmd}")),
        "{args:?}: {stderr}"
    );
    assert!(!stdout.contains("started background session"), "{stdout}");
    assert_eq!(snapshot(home), before, "{args:?} changed files");
}

#[test]
fn resume_rejects_an_unknown_flag_and_starts_nothing() {
    let home = with_three_sessions();
    assert_refused_untouched(
        &home,
        &["resume", "01OLDSESSIONA", "-p", "hi", "--bogus"],
        "resume",
        "--bogus",
    );
    assert_refused_untouched(&home, &["resume", "--bogus"], "resume", "--bogus");
    assert_refused_untouched(
        &home,
        &["resume", "01OLDSESSIONA", "01OLDSESSIONB"],
        "resume",
        "01OLDSESSIONB",
    );
    assert_eq!(session_count(&home), 3);
}

#[test]
fn subcommand_verbs_reject_words_they_do_not_take() {
    let home = with_three_sessions();
    let cases: &[(&[&str], &str, &str)] = &[
        (&["skills", "update", "--bogus"], "skills", "--bogus"),
        (&["skills", "remove", "x", "--force"], "skills", "--force"),
        (&["skills", "list", "extra"], "skills", "extra"),
        (&["plugins", "remove", "x", "--force"], "plugins", "--force"),
        (&["plugins", "update", "x", "y"], "plugins", "y"),
        (
            &["plugins", "add", "h", "./src", "--bogus"],
            "plugins",
            "--bogus",
        ),
        (&["mcp", "show", "x", "extra"], "mcp", "extra"),
        (&["mcp", "untrust", "x", "--force"], "mcp", "--force"),
        (&["mcp", "test", "x", "--bogus"], "mcp", "--bogus"),
        (&["mcp", "list", "--bogus"], "mcp", "--bogus"),
        (
            &[
                "mcp",
                "add",
                "srv",
                "--url",
                "http://127.0.0.1:9",
                "--bogus",
            ],
            "mcp",
            "--bogus",
        ),
        (
            &["workflows", "check", "f.toml", "--bogus"],
            "workflows",
            "--bogus",
        ),
        (
            &["workflows", "show", "w", "--mermaid", "x"],
            "workflows",
            "x",
        ),
        (
            &["workflows", "show", "w", "--bogus"],
            "workflows",
            "--bogus",
        ),
        (&["schema", "acp", "extra"], "schema", "extra"),
        (&["schema", "--bogus"], "schema", "--bogus"),
        (&["features", "--md", "extra"], "features", "extra"),
        (&["features", "--bogus"], "features", "--bogus"),
        (&["update", "--bogus"], "update", "--bogus"),
        (
            &["approve", "01NOSUCHSESSION", "--bogus"],
            "approve",
            "--bogus",
        ),
        (
            &["approve", "01NOSUCHSESSION", "--ask", "1", "allow", "extra"],
            "approve",
            "extra",
        ),
    ];
    for (args, cmd, bad) in cases {
        assert_refused_untouched(&home, args, cmd, bad);
    }
}

#[test]
fn doctor_honours_sandbox_false_in_config_unless_the_variable_is_set() {
    let home = Home::with_config("[behavior]\nsandbox = false\n");
    let stdout = text(&home.run(&["doctor"]).stdout);
    assert!(
        stdout.contains("sandbox: disabled by [behavior] sandbox = false"),
        "{stdout}"
    );
    let stdout = text(
        &home
            .run_with(&["doctor"], &[("HOTL_SANDBOX", "off")])
            .stdout,
    );
    assert!(
        stdout.contains("sandbox: disabled via HOTL_SANDBOX=off"),
        "{stdout}"
    );
}
