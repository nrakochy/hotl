//! Terminal-level smoke scenarios (0074): the real `hotl` binary under a
//! private tmux, pointed at the testkit's scripted Anthropic server. Each
//! scenario is a script of keys and the rows it expects; a frame golden only
//! where the strip is at rest. Skips with a reason where tmux is absent or
//! cannot start — unless `HOTL_TMUX_SMOKE=required`, where a skip is a
//! failure.
//!
//! Serialized under both runners: nextest's `tmux` test group (one at a
//! time, `.config/nextest.toml`) and this binary's own mutex for `cargo
//! test`. Private servers would not collide; timing assertions want the CPU.

#![allow(clippy::unwrap_used)]
#![cfg(unix)]

use std::ops::Range;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use hotl_testkit::fake_anthropic::{self as fake, FakeAnthropic, Script};
use hotl_testkit::tmux::{normalize_rows, Availability, Launch, Masks, TmuxSession};

static SMOKE: Mutex<()> = Mutex::new(());

const SHELL_BACK: &str = "shell-back-after-hotl";

/// The strip row at 80×24 — the same index `tui_e2e` draws it at.
const STRIP: usize = 19;
const TRANSCRIPT: Range<usize> = 0..STRIP;

struct SmokeConfig {
    cols: u16,
    rows: u16,
    mode: &'static str,
    vim_mode: bool,
    extra_toml: &'static str,
    editor: Option<String>,
    /// A headless `-p` run first, named `seeded`: a second session on disk.
    seed_prompt: Option<&'static str>,
    first_run: bool,
    mouse: bool,
    quiet_clipboard: bool,
    env: Vec<(&'static str, &'static str)>,
    keep_shell: bool,
}

impl Default for SmokeConfig {
    fn default() -> Self {
        Self {
            cols: 80,
            rows: 24,
            mode: "bypass",
            vim_mode: false,
            extra_toml: "",
            editor: None,
            seed_prompt: None,
            first_run: false,
            mouse: false,
            quiet_clipboard: false,
            env: Vec::new(),
            keep_shell: false,
        }
    }
}

struct Smoke {
    _dir: tempfile::TempDir,
    fake: FakeAnthropic,
    tmux: TmuxSession,
    work: PathBuf,
    secret: String,
    masks: Masks,
    launch: Launch,
    cfg_path: PathBuf,
    marker: PathBuf,
}

impl Drop for Smoke {
    fn drop(&mut self) {
        // The wire check every scenario ends with: nothing the binary sent
        // carries the planted secret. Skipped while unwinding — a second
        // panic would abort with no message.
        if !std::thread::panicking() {
            for body in self.fake.bodies() {
                assert!(
                    !body.contains(&self.secret),
                    "the planted secret reached the wire: {body}"
                );
            }
            let refused = self.fake.rejections();
            assert!(
                refused.is_empty(),
                "the fake Anthropic server refused requests the real API would refuse: {refused:?}"
            );
        }
    }
}

fn masks() -> Masks {
    Masks {
        at_rest: hotl_tui::anim::at_rest(),
        frames: hotl_tui::view::WORKING_FRAMES
            .iter()
            .map(|s| s.to_string())
            .collect(),
        wave_glyphs: "⠀⠁⠂⠃⠄⠅⠆⠇⡀⡁⡂⡃⡄⡅⡆⡇⠈⠉⠊⠋⠌⠍⠎⠏⡈⡉⡊⡋⡌⡍⡎⡏⠐⠑⠒⠓⠔⠕⠖⠗⡐⡑⡒⡓⡔⡕⡖⡗⠘⠙⠚⠛⠜⠝⠞⠟⡘⡙⡚⡛⡜⡝⡞⡟⠠⠡⠢⠣⠤⠥⠦⠧⡠⡡⡢⡣⡤⡥⡦⡧⠨⠩⠪⠫⠬⠭⠮⠯⡨⡩⡪⡫⡬⡭⡮⡯⠰⠱⠲⠳⠴⠵⠶⠷⡰⡱⡲⡳⡴⡵⡶⡷⠸⠹⠺⠻⠼⠽⠾⠿⡸⡹⡺⡻⡼⡽⡾⡿⢀⢁⢂⢃⢄⢅⢆⢇⣀⣁⣂⣃⣄⣅⣆⣇⢈⢉⢊⢋⢌⢍⢎⢏⣈⣉⣊⣋⣌⣍⣎⣏⢐⢑⢒⢓⢔⢕⢖⢗⣐⣑⣒⣓⣔⣕⣖⣗⢘⢙⢚⢛⢜⢝⢞⢟⣘⣙⣚⣛⣜⣝⣞⣟⢠⢡⢢⢣⢤⢥⢦⢧⣠⣡⣢⣣⣤⣥⣦⣧⢨⢩⢪⢫⢬⢭⢮⢯⣨⣩⣪⣫⣬⣭⣮⣯⢰⢱⢲⢳⢴⢵⢶⢷⣰⣱⣲⣳⣴⣵⣶⣷⢸⢹⢺⢻⢼⢽⢾⢿⣸⣹⣺⣻⣼⣽⣾⣿"
            .chars()
            .collect(),
    }
}

/// `None` = skipped (the reason is printed). Holds the serial lock for the
/// scenario's life through the returned guard's `_serial`.
#[allow(clippy::disallowed_methods)]
async fn launch(
    cfg: SmokeConfig,
    script: Script,
) -> Option<(Smoke, std::sync::MutexGuard<'static, ()>)> {
    // The fake binds before the lock: the only await in here, and a loopback
    // listener needs no serialization. Everything tmux is behind the lock.
    let fake = FakeAnthropic::start(script.strict()).await;
    let serial = SMOKE.lock().unwrap_or_else(|e| e.into_inner());
    match TmuxSession::availability() {
        Availability::Available => {}
        other => {
            if std::env::var("HOTL_TMUX_SMOKE").as_deref() == Ok("required") {
                panic!("HOTL_TMUX_SMOKE=required but tmux is {other:?}");
            }
            eprintln!("skipped: tmux {other:?}");
            return None;
        }
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let cfg_dir = dir.path().join("cfg");
    let data = dir.path().join("data");
    let work = dir.path().join("work");
    for d in [&home, &cfg_dir.join("hotl"), &data, &work] {
        std::fs::create_dir_all(d).unwrap();
    }
    let _ = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&work)
        .output();
    std::fs::write(
        cfg_dir.join("hotl/config.toml"),
        format!(
            "{}[provider]\nmodel = \"claude-smoke\"\nbase_url = \"{}\"\n\n[permissions]\nmode = \"{}\"\n\n[behavior]\nsandbox = false\nvim_mode = {}\nmouse = {}\n{}\n",
            if cfg.first_run {
                ""
            } else {
                "[settings.theme]\npreset = \"tokyo-night\"\n\n"
            },
            fake.base_url(),
            cfg.mode,
            cfg.vim_mode,
            cfg.mouse,
            cfg.extra_toml
        ),
    )
    .unwrap();
    let secret = format!("PLANTED-{}-{}", std::process::id(), fastrand_u64());
    let mut env = vec![
        ("HOME".to_string(), home.to_string_lossy().to_string()),
        (
            "XDG_CONFIG_HOME".to_string(),
            cfg_dir.to_string_lossy().to_string(),
        ),
        (
            "XDG_DATA_HOME".to_string(),
            data.to_string_lossy().to_string(),
        ),
        ("ANTHROPIC_API_KEY".to_string(), "x".to_string()),
        ("HOTL_SMOKE_PLANTED_SECRET".to_string(), secret.clone()),
        ("TERM".to_string(), "xterm-256color".to_string()),
    ];
    if let Some(editor) = &cfg.editor {
        env.push(("EDITOR".to_string(), editor.clone()));
    }
    for (k, v) in &cfg.env {
        env.push((k.to_string(), v.to_string()));
    }
    if cfg.quiet_clipboard {
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for name in ["pbcopy", "wl-copy", "xclip", "xsel"] {
            let stub = bin.join(name);
            std::fs::write(&stub, "#!/bin/sh\ncat >/dev/null\n").unwrap();
            let mut perms = std::fs::metadata(&stub).unwrap().permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
            std::fs::set_permissions(&stub, perms).unwrap();
        }
        let path = std::env::var("PATH").unwrap_or_default();
        env.push(("PATH".to_string(), format!("{}:{path}", bin.display())));
    }
    if let Some(prompt) = cfg.seed_prompt {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_hotl"))
            .args(["-n", "seeded", "-p", prompt])
            .current_dir(&work)
            .envs(env.iter().cloned())
            .output()
            .expect("seed run");
        assert!(out.status.success(), "seed run failed: {out:?}");
    }
    // The TUI draws on stdout; startup warnings go to stderr, which would
    // land in the pane and corrupt every frame. A file keeps them readable.
    let stderr = dir.path().join("hotl.stderr");
    let launch = Launch {
        cols: cfg.cols,
        rows: cfg.rows,
        cwd: work.clone(),
        env,
        cmd: vec![
            "sh".into(),
            "-c".into(),
            if cfg.keep_shell {
                format!(
                    "'{}' -n smoke 2>'{}'; echo {SHELL_BACK}; exec sleep 600",
                    env!("CARGO_BIN_EXE_hotl"),
                    stderr.display()
                )
            } else {
                format!(
                    "exec '{}' -n smoke 2>'{}'",
                    env!("CARGO_BIN_EXE_hotl"),
                    stderr.display()
                )
            },
        ],
    };
    let tmux = TmuxSession::start(&launch).expect("tmux session");
    let smoke = Smoke {
        _dir: dir,
        fake,
        tmux,
        work,
        secret,
        masks: masks(),
        launch,
        cfg_path: cfg_dir.join("hotl/config.toml"),
        marker: data.join("hotl/palette-asked"),
    };
    if cfg.first_run {
        smoke.wait_any_row("the palette screen", "Pick a color palette", s(30));
        return Some((smoke, serial));
    }
    // The deadline absorbs a debug binary's startup.
    let at_rest = smoke.masks.at_rest.clone();
    // At 80×24 the strip is the readiness signal; at other sizes (160×40
    // draws no strip row above the box under tmux — tracker row) the box is.
    let standard = cfg.cols == 80 && cfg.rows == 24;
    smoke.tmux.wait_for(
        "the console to come up",
        |rows| {
            if standard {
                // `starting…` sits on the resting wave until the session opens.
                strip_of(rows).is_some_and(|r| r.starts_with(&at_rest) && !r.contains("starting…"))
            } else {
                rows.iter().any(|r| r.starts_with("  ┌"))
            }
        },
        Duration::from_secs(20),
    );
    Some((smoke, serial))
}

/// The strip is the row just above the composer box, at any terminal size.
fn strip_of(rows: &[String]) -> Option<&String> {
    let boxed = rows.iter().rposition(|r| r.starts_with("  ┌"))?;
    rows.get(boxed.checked_sub(1)?)
}

fn fastrand_u64() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(7)
}

impl Smoke {
    fn normalized(&self) -> Vec<String> {
        normalize_rows(&self.tmux.capture(), TRANSCRIPT, &self.masks)
    }

    fn wait_strip(&self, what: &str, needle: &str, within: Duration) -> Vec<String> {
        self.tmux.wait_for(
            what,
            |rows| strip_of(rows).is_some_and(|r| r.contains(needle)),
            within,
        )
    }

    fn wait_any_row(&self, what: &str, needle: &str, within: Duration) -> Vec<String> {
        self.tmux
            .wait_for(what, |rows| rows.iter().any(|r| r.contains(needle)), within)
    }

    fn wait_at_rest(&self, within: Duration) -> Vec<String> {
        let at_rest = self.masks.at_rest.clone();
        self.tmux.wait_for(
            "the strip back at rest",
            |rows| strip_of(rows).is_some_and(|r| r.starts_with(&at_rest)),
            within,
        )
    }

    #[allow(clippy::disallowed_methods)]
    fn relaunch(&mut self) {
        let _ = std::process::Command::new("tmux")
            .args(["-L", self.tmux.socket(), "kill-server"])
            .output();
        self.wait_exit();
        self.tmux = TmuxSession::start(&self.launch).expect("tmux session");
    }

    fn wait_resting_strip(&self) {
        let at_rest = self.masks.at_rest.clone();
        self.tmux.wait_for(
            "the console to come up",
            |rows| {
                strip_of(rows).is_some_and(|r| r.starts_with(&at_rest) && !r.contains("starting…"))
            },
            s(30),
        );
    }

    #[allow(clippy::disallowed_methods)]
    fn sigkill_pane(&self) {
        let out = std::process::Command::new("tmux")
            .args([
                "-L",
                self.tmux.socket(),
                "display-message",
                "-p",
                "-t",
                "smoke",
                "#{pane_pid}",
            ])
            .output()
            .expect("tmux display-message");
        let pid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert!(pid.parse::<u32>().is_ok(), "pane pid: {pid:?}");
        let rc = unsafe { libc::kill(pid.parse::<i32>().unwrap(), libc::SIGKILL) };
        assert_eq!(rc, 0, "kill -9 {pid}");
        self.wait_exit();
    }

    #[allow(clippy::disallowed_methods)]
    fn wait_exit(&self) {
        let deadline = std::time::Instant::now() + s(10);
        while TmuxSession::server_alive(self.tmux.socket()) {
            assert!(
                std::time::Instant::now() < deadline,
                "hotl did not exit:\n{}",
                self.tmux.capture().join("\n")
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn file(&self, rel: &str) -> PathBuf {
        self.work.join(rel)
    }
}

fn s(secs: u64) -> Duration {
    Duration::from_secs(secs)
}

// --- Task 5: scaffold + first golden ------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fresh_session_boots_to_the_resting_strip_golden() {
    let Some((smoke, _serial)) = launch(SmokeConfig::default(), Script::default()).await else {
        return;
    };
    let rows = smoke.normalized();
    assert_eq!(rows.len(), 24, "{rows:#?}");
    assert!(
        rows[STRIP].starts_with(&smoke.masks.at_rest),
        "{}",
        rows[STRIP]
    );
    assert!(rows[STRIP].contains("claude-smoke"), "{}", rows[STRIP]);
    // The composer box is drawn below the strip and nothing has been typed;
    // the hint line closes the frame.
    assert!(rows[STRIP + 1].starts_with("  ┌"), "{rows:#?}");
    assert!(rows[STRIP + 3].starts_with("  └"), "{rows:#?}");
    assert!(rows[23].starts_with("? help · / commands"), "{rows:#?}");
    assert!(
        !rows.iter().any(|r| r.contains("esc interrupt")),
        "{rows:#?}"
    );
    assert_eq!(smoke.fake.request_count(), 0, "boot sends nothing");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_smoke_sends_its_prompt_to_the_fake_and_reads_the_reply() {
    let Some((smoke, _serial)) = launch(
        SmokeConfig::default(),
        Script::queue(vec![fake::text("all done via tmux").into()]),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("go");
    smoke.wait_any_row("the reply", "all done via tmux", s(15));
    smoke.wait_at_rest(s(10));
    let reqs = smoke.fake.requests();
    assert_eq!(reqs.len(), 1, "{reqs:#?}");
    assert_eq!(reqs[0]["model"], "claude-smoke");
    // The prompt rides as a user text block beside the orientation items.
    let messages = reqs[0]["messages"].as_array().expect("messages");
    assert!(
        messages.iter().all(|m| m["role"] == "user"),
        "{messages:#?}"
    );
    assert!(
        messages.iter().any(|m| m["content"][0]["text"] == "go"),
        "{messages:#?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bang_command_output_reaches_the_transcript_and_the_model() {
    let Some((smoke, _serial)) = launch(
        SmokeConfig::default(),
        Script::queue(vec![fake::text("noted").into()]),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("!echo hello-bang");
    smoke.tmux.wait_for(
        "the command's output",
        |rows| {
            rows.iter()
                .any(|r| r.contains("hello-bang") && !r.contains("echo"))
        },
        s(15),
    );
    assert_eq!(smoke.fake.request_count(), 0, "a ! command starts no turn");
    smoke.tmux.type_line("what did it print");
    smoke.wait_any_row("the reply", "noted", s(15));
    smoke.wait_at_rest(s(10));
    let bodies = smoke.fake.bodies();
    assert_eq!(bodies.len(), 1, "{bodies:#?}");
    assert!(bodies[0].contains("hello-bang"), "{}", bodies[0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn escape_cancels_a_running_bang_command() {
    let Some((smoke, _serial)) = launch(SmokeConfig::default(), Script::default()).await else {
        return;
    };
    smoke.tmux.type_line("!sleep 30");
    smoke.wait_any_row("the running card", "running…", s(5));
    let started = std::time::Instant::now();
    smoke.tmux.send_keys(&["Escape"]);
    smoke.wait_any_row("the cancelled card", "[cancelled]", s(5));
    assert!(started.elapsed() < s(3), "{:?}", started.elapsed());
    assert_eq!(smoke.fake.request_count(), 0);
}

// --- Task 6: strip liveness (tracker 184, 87) ---------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::disallowed_methods)]
async fn the_strip_reads_preparing_while_a_long_tool_input_streams_and_never_quiet() {
    let big = "x".repeat(12 * 1024);
    let Some((smoke, _serial)) = launch(
        SmokeConfig::default(),
        Script::queue(vec![
            fake::tool_use_streamed(
                "t1",
                "write",
                serde_json::json!({"path": "big.txt", "content": big}),
                1024,
                s(1),
            )
            .into(),
            fake::text("wrote it").into(),
        ]),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("write the big file");
    smoke.wait_strip("preparing on the strip", "preparing 1 call", s(10));
    // Past QUIET_AFTER (10 s): never `quiet`, and the byte count never drops.
    let deadline = std::time::Instant::now() + s(13);
    let mut last_kb = 0.0f64;
    while std::time::Instant::now() < deadline {
        let rows = smoke.tmux.capture();
        let strip = &rows[STRIP];
        assert!(!strip.contains("quiet"), "{strip}");
        if let Some(kb) = parse_kb(strip) {
            assert!(kb + 0.01 >= last_kb, "bytes went down: {strip}");
            last_kb = kb;
        }
        if !strip.contains("preparing") {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    // The card names big.txt while the input still streams; the follow-up
    // reply is only sampled after the write's result.
    wait_allowing(&smoke, "the reply after the write", "wrote it", s(20));
    let rows = smoke.wait_at_rest(s(20));
    let on_disk = std::fs::read_to_string(smoke.file("big.txt"))
        .unwrap_or_else(|e| panic!("big.txt on disk: {e}\n{}", rows.join("\n")));
    assert_eq!(on_disk.len(), 12 * 1024);
}

/// `preparing 1 call · 4.2 KB · 3s` → 4.2 (KB); `512 B` → 0.5.
fn parse_kb(strip: &str) -> Option<f64> {
    let i = strip.find("preparing")?;
    let after = &strip[i..];
    let mut parts = after.split('·').map(str::trim);
    parts.next()?;
    let bytes = parts.next()?;
    let (num, unit) = bytes.split_once(' ')?;
    let n: f64 = num.parse().ok()?;
    Some(match unit {
        "B" => n / 1024.0,
        "KB" => n,
        "MB" => n * 1024.0,
        _ => return None,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::disallowed_methods)]
async fn a_running_card_wanders_and_settles_to_the_hand_off_glyph() {
    let Some((smoke, _serial)) = launch(
        SmokeConfig::default(),
        Script::queue(vec![
            fake::tool_use(
                "t1",
                "bash",
                serde_json::json!({"command": "sleep 2; echo hi"}),
            )
            .into(),
            fake::text("said hi").into(),
        ]),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("say hi slowly");
    let frames = smoke.masks.frames.clone();
    let working_row = |r: &str| {
        let t = r.trim_start();
        frames.iter().any(|f| t.starts_with(f.as_str()))
    };
    // An unsandboxed bash asks even in bypass; answer it, then watch the spine.
    let deadline = std::time::Instant::now() + s(15);
    let mut first: Option<String> = None;
    while std::time::Instant::now() < deadline {
        let rows = smoke.tmux.capture();
        if rows[STRIP].contains("waiting on you") && !rows.iter().any(|r| r.contains("hold on")) {
            smoke.tmux.send_keys(&["y"]);
        }
        if let Some(r) = rows[..STRIP].iter().find(|r| working_row(r)) {
            first = Some(r.clone());
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let first = first.expect("a working card within 15 s");
    std::thread::sleep(Duration::from_millis(300));
    if let Some(later) = smoke.tmux.capture()[..STRIP]
        .iter()
        .find(|r| working_row(r))
    {
        let glyph = |r: &str| r.trim_start().chars().next();
        assert_ne!(
            glyph(&first),
            glyph(later),
            "the spine did not move: {first} / {later}"
        );
    }
    smoke.wait_any_row("the settled card", "→", s(20));
    smoke.wait_at_rest(s(10));
}

/// Answer any ask that shows up while waiting for `needle` on any row.
#[allow(clippy::disallowed_methods)]
fn wait_allowing(smoke: &Smoke, what: &str, needle: &str, within: Duration) -> Vec<String> {
    let deadline = std::time::Instant::now() + within;
    loop {
        let rows = smoke.tmux.capture();
        if rows.iter().any(|r| r.contains(needle)) {
            return rows;
        }
        if rows[STRIP].contains("waiting on you") && !rows.iter().any(|r| r.contains("hold on")) {
            smoke.tmux.send_keys(&["y"]);
        }
        if std::time::Instant::now() > deadline {
            panic!(
                "timed out waiting for {what}; last frame:\n{}",
                rows.join("\n")
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

// --- Task 7: agent band (tracker 94) ----------------------------------------------

fn three_children() -> Script {
    let spawn = |id: &str, task: &str| {
        fake::tool_use(
            id,
            "spawn",
            serde_json::json!({"agent_type": "explore", "task": task}),
        )
    };
    let report = |text: &str| {
        fake::tool_use(
            "r1",
            "report_result",
            serde_json::json!({"outcome": "completed", "summary": text, "files_touched": [], "commits": [], "citations": []}),
        )
    };
    Script::queue(vec![
        fake::batch(vec![
            spawn("t1", "child-A look around"),
            spawn("t2", "child-B look around"),
            spawn("t3", "child-C look around"),
        ])
        .into(),
        fake::text("three children done").into(),
    ])
    .route("child-A look around", report("A done").after(s(3)))
    .route("child-B look around", report("B done").after(s(6)))
    .route("child-C look around", report("C done").after(s(9)))
    // Each child samples once more after its report; routes are consumed in
    // order, so the second match per child lands here, not on the parent.
    .route("child-A look around", fake::text("A finished"))
    .route("child-B look around", fake::text("B finished"))
    .route("child-C look around", fake::text("C finished"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_band_lists_running_spawns_and_the_esc_ladder_walks_back() {
    let Some((smoke, _serial)) = launch(SmokeConfig::default(), three_children()).await else {
        return;
    };
    smoke.tmux.type_line("go");
    // (a) the band: `● main` plus a row per running child.
    let rows = wait_allowing(&smoke, "the agent band", "● main", s(15));
    assert!(rows.iter().any(|r| r.contains("● main")), "{rows:#?}");
    // (b) highlight the first spawn while others still run; Enter swaps to its
    // stream, Escape walks back without interrupting.
    smoke.tmux.send_keys(&["Down"]);
    smoke.tmux.send_keys(&["Escape"]);
    // (c) rows vanish as children settle; the band is gone after the last.
    smoke.tmux.wait_for(
        "the band gone",
        |rows| !rows.iter().any(|r| r.contains("● main")),
        s(30),
    );
    smoke.wait_any_row("the parent's answer", "three children done", s(20));
    smoke.wait_at_rest(s(10));
    let rows = smoke.tmux.capture();
    assert!(!rows[STRIP].contains("esc interrupt"), "{}", rows[STRIP]);
    // (c) Up recalls the last prompt into the composer once the band is gone.
    smoke.tmux.send_keys(&["Up"]);
    smoke.tmux.wait_for(
        "the recalled prompt",
        |rows| rows[STRIP + 2].contains("go"),
        s(5),
    );
    assert!(
        smoke.fake.request_count() >= 5,
        "parent ×2 + three children"
    );
}

// --- Task 8: composer and modals (tracker 107) ------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn composer_chords_edit_the_line() {
    for vim in [false, true] {
        let Some((smoke, _serial)) = launch(
            SmokeConfig {
                vim_mode: vim,
                ..SmokeConfig::default()
            },
            Script::default(),
        )
        .await
        else {
            return;
        };
        if vim {
            smoke.tmux.send_keys(&["i"]);
        }
        smoke.tmux.type_text("the quick brwon fox");
        smoke.wait_any_row("the typed line", "the quick brwon fox", s(5));
        // Back over `n fox`: the cursor sits after `brwo`; two backspaces
        // and `ow` make `brown`.
        for _ in 0..5 {
            smoke.tmux.send_keys(&["Left"]);
        }
        smoke.tmux.send_keys(&["BSpace", "BSpace"]);
        smoke.tmux.type_text("ow");
        smoke.wait_any_row("the fixed word", "the quick brown fox", s(5));
        smoke.tmux.send_keys(&["C-e", "C-w"]);
        smoke.tmux.wait_for(
            "ctrl-w took the last word",
            |rows| {
                rows.iter().any(|r| r.contains("the quick brown"))
                    && !rows.iter().any(|r| r.contains("brown fox"))
            },
            s(5),
        );
        smoke.tmux.send_keys(&["C-a", "C-k"]);
        smoke.tmux.wait_for(
            "ctrl-k cleared the line",
            |rows| !rows.iter().any(|r| r.contains("the quick")),
            s(5),
        );
        assert_eq!(
            smoke.fake.request_count(),
            0,
            "vim={vim}: editing sends nothing"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::disallowed_methods)]
async fn ctrl_g_round_trips_the_composer_through_editor() {
    let dir = tempfile::tempdir().unwrap();
    let editor = dir.path().join("editor.sh");
    std::fs::write(&editor, "#!/bin/sh\nprintf ' edited' >> \"$1\"\n").unwrap();
    let mut perms = std::fs::metadata(&editor).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&editor, perms).unwrap();
    let Some((smoke, _serial)) = launch(
        SmokeConfig {
            editor: Some(editor.to_string_lossy().to_string()),
            ..SmokeConfig::default()
        },
        Script::default(),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("/color red");
    smoke.wait_any_row("the notice", "session color: red", s(5));
    let titled = |want: &str| {
        let deadline = std::time::Instant::now() + s(5);
        loop {
            let t = smoke.tmux.pane_title();
            if t.contains(want) || std::time::Instant::now() > deadline {
                break t;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let before = titled("● red");
    assert!(before.contains("● red"), "{before}");
    smoke.tmux.type_text("draft");
    smoke.wait_any_row("the draft", "draft", s(5));
    smoke.tmux.send_keys(&["C-g"]);
    smoke.wait_any_row("the editor's append", "draft edited", s(10));
    let after = titled("● red");
    assert_eq!(after, before, "the editor round trip keeps hotl's title");
    assert_eq!(smoke.fake.request_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slash_completion_and_help_name_the_right_things() {
    let Some((smoke, _serial)) = launch(SmokeConfig::default(), Script::default()).await else {
        return;
    };
    smoke.tmux.type_text("/eff");
    smoke.tmux.send_keys(&["Tab"]);
    smoke.wait_any_row("the completed command", "/effort", s(5));
    smoke.tmux.send_keys(&["C-a", "C-k"]);
    smoke.tmux.type_text("/cop");
    smoke.tmux.send_keys(&["Tab"]);
    smoke.wait_any_row("the completed copy command", "/copy", s(5));
    smoke.tmux.send_keys(&["C-a", "C-k"]);
    smoke.tmux.type_text("?");
    smoke.tmux.wait_for(
        "the help box",
        |rows| {
            let all = rows.join("\n");
            all.contains("┌ help") && all.contains("ctrl-g") && all.contains("docs: ")
        },
        s(5),
    );
    smoke
        .tmux
        .send_keys(&["NPage", "NPage", "NPage", "NPage", "NPage", "NPage"]);
    let rows = smoke.tmux.wait_for(
        "the help box scrolled to its end",
        |rows| {
            let all = rows.join("\n");
            all.contains("/copy") && all.contains("/workflows") && all.contains("/btw")
        },
        s(5),
    );
    let all = rows.join("\n");
    assert!(all.contains("/copy  "), "{all}");
    smoke.tmux.send_keys(&["Escape"]);
    smoke.tmux.wait_for(
        "the help box closed",
        |rows| !rows.iter().any(|r| r.contains("┌ help")),
        s(5),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ask_user_and_permission_modals_look_different() {
    let Some((smoke, _serial)) = launch(
        SmokeConfig {
            mode: "ask",
            ..SmokeConfig::default()
        },
        Script::queue(vec![
            fake::tool_use(
                "t1",
                "ask_user",
                serde_json::json!({"header": "Scope", "prompt": "How far?", "options": [{"label": "MVP"}, {"label": "Full"}, {"label": "Later"}]}),
            )
            .into(),
            fake::tool_use("t2", "bash", serde_json::json!({"command": "echo hi"})).into(),
            fake::text("all done").into(),
        ]),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("decide");
    let question = smoke.wait_any_row("the question modal", "1-3 pick", s(15));
    assert!(
        question.iter().any(|r| r.contains("Scope")),
        "{question:#?}"
    );
    smoke.tmux.send_keys(&["Down", "Down", "Enter"]);
    let ask = smoke.tmux.wait_for(
        "the permission modal",
        |rows| {
            rows.iter().any(|r| r.contains("echo hi"))
                && rows.iter().any(|r| r.contains("y allow once"))
                && rows[STRIP].contains("waiting on you")
        },
        s(15),
    );
    assert_ne!(question, ask, "the two modals must look different");
    smoke.tmux.send_keys(&["y"]);
    smoke.wait_any_row("the answer", "all done", s(15));
    let reqs = smoke.fake.requests();
    assert_eq!(reqs.len(), 3);
    assert!(
        reqs[1].to_string().contains("Later"),
        "the third option: {}",
        reqs[1]
    );
}

// --- Task 9: layout (tracker 113) --------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_shows_a_stop_glyph_and_no_interrupt_hint() {
    let Some((smoke, _serial)) = launch(
        SmokeConfig {
            mode: "ask",
            ..SmokeConfig::default()
        },
        Script::queue(vec![
            fake::tool_use("t1", "bash", serde_json::json!({"command": "echo no"})).into(),
            fake::text("denied, so be it").into(),
        ]),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("try");
    smoke.wait_any_row("the ask", "echo no", s(15));
    smoke.wait_any_row("the ask's keys", "y allow once", s(5));
    smoke.tmux.send_keys(&["n"]);
    smoke.wait_any_row("the deny-reason field", "deny reason", s(5));
    smoke.tmux.send_keys(&["Enter"]);
    smoke.wait_any_row("the denied card", "⊘", s(15));
    smoke.wait_at_rest(s(10));
    let rows = smoke.tmux.capture();
    assert!(
        !rows.iter().any(|r| r.contains("esc interrupt")),
        "{rows:#?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_strip_stays_put_when_the_first_answer_overflows() {
    let long: String = (1..=40)
        .map(|i| format!("line {i} of a long answer"))
        .collect::<Vec<_>>()
        .join("\n");
    let Some((smoke, _serial)) = launch(
        SmokeConfig::default(),
        Script::queue(vec![fake::text("short").into(), fake::text(&long).into()]),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("first");
    smoke.wait_any_row("the short answer", "● short", s(15));
    smoke.wait_at_rest(s(10));
    smoke.tmux.type_line("second");
    smoke.wait_any_row("the long answer's tail", "line 40 of a long answer", s(20));
    let rows = smoke.wait_at_rest(s(10));
    assert!(rows[STRIP].starts_with(&smoke.masks.at_rest), "{rows:#?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wheel_up_from_the_bottom_shows_earlier_rows_and_a_full_pane() {
    let answer: String = (1..=60)
        .map(|i| format!("line {i} of the answer"))
        .collect::<Vec<_>>()
        .join("\n");
    let Some((smoke, _serial)) = launch(
        SmokeConfig {
            mouse: true,
            ..SmokeConfig::default()
        },
        Script::queue(vec![fake::text(&answer).into()]),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("talk");
    smoke.wait_any_row("the answer's last line", "line 60 of the answer", s(20));
    let follow = smoke.wait_at_rest(s(10));
    for _ in 0..3 {
        smoke.tmux.type_text("\x1b[<64;10;5M");
    }
    let rows = smoke.tmux.wait_for(
        "the pane scrolled back",
        |rows| rows.len() > STRIP && !rows[TRANSCRIPT].iter().any(|r| r.contains("line 54 of")),
        s(10),
    );
    let pane = &rows[TRANSCRIPT];
    assert!(
        pane.iter().all(|r| !r.trim().is_empty()),
        "a blank row in a scrolled pane: {rows:#?}"
    );
    assert_eq!(
        pane[9..],
        follow[TRANSCRIPT][..STRIP - 9],
        "three notches are nine rows: {follow:#?}\n{rows:#?}"
    );
    smoke.tmux.send_keys(&["C-End"]);
    smoke.tmux.wait_for(
        "ctrl-End back at the bottom",
        |rows| rows.len() > STRIP && rows[TRANSCRIPT].iter().any(|r| r.contains("line 60 of")),
        s(10),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::disallowed_methods)]
async fn dragging_across_a_wrapped_line_copies_it_whole() {
    let answer = "alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima mike november oscar papa quebec romeo sierra tango";
    let Some((smoke, _serial)) = launch(
        SmokeConfig {
            mouse: true,
            quiet_clipboard: true,
            ..SmokeConfig::default()
        },
        Script::queue(vec![fake::text(answer).into()]),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("talk");
    smoke.wait_any_row("the answer's last word", "tango", s(20));
    let rows = smoke.wait_at_rest(s(10));
    let first = rows
        .iter()
        .position(|r| r.contains("alpha bravo"))
        .expect("the answer's first row");
    let last = rows
        .iter()
        .position(|r| r.contains("tango"))
        .expect("the answer's last row");
    assert!(last > first, "the answer must wrap: {rows:#?}");
    let (top, bottom) = (first + 1, last + 1);
    smoke.tmux.type_text(&format!("\x1b[<0;1;{top}M"));
    smoke.tmux.type_text(&format!("\x1b[<32;40;{top}M"));
    smoke.tmux.type_text(&format!("\x1b[<32;80;{bottom}M"));
    smoke.tmux.type_text(&format!("\x1b[<0;80;{bottom}m"));
    smoke.wait_any_row("the copy notice", "copied 1 line", s(10));
    let deadline = std::time::Instant::now() + s(10);
    let buffer = loop {
        let out = std::process::Command::new("tmux")
            .args(["-L", smoke.tmux.socket(), "show-buffer"])
            .output()
            .expect("tmux show-buffer");
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        if text == answer || std::time::Instant::now() > deadline {
            break text;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(buffer, answer);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_answer_wraps_inside_the_measure_on_160_columns() {
    let answer = "word ".repeat(80);
    let Some((smoke, _serial)) = launch(
        SmokeConfig {
            cols: 160,
            rows: 40,
            ..SmokeConfig::default()
        },
        Script::queue(vec![fake::text(answer.trim()).into()]),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("talk");
    let rows = smoke.tmux.wait_for(
        "the wrapped answer",
        |rows| rows.iter().filter(|r| r.contains("word word")).count() >= 2,
        s(15),
    );
    for r in rows.iter().filter(|r| r.contains("word word")) {
        let last = r.trim_end().chars().count();
        assert!(
            last <= 116,
            "a prose row runs past the measure ({last} cols): {r}"
        );
    }
}

// --- /resume: switch sessions without leaving the console ---------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slash_resume_lists_sessions_and_switches_to_the_picked_one() {
    let Some((smoke, _serial)) = launch(
        SmokeConfig {
            seed_prompt: Some("seed question"),
            ..SmokeConfig::default()
        },
        Script::queue(vec![
            fake::text("seeded answer").into(),
            fake::text("resumed answer").into(),
        ]),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("/resume");
    let rows = smoke.wait_any_row("the session listing", "  seeded  ", s(5));
    assert!(
        rows.iter().any(|r| r.contains("saved sessions")),
        "{rows:#?}"
    );
    // Pick by the number the listing gave the seeded session.
    let row = rows.iter().find(|r| r.contains("  seeded  ")).unwrap();
    let n: String = row
        .split(')')
        .next()
        .unwrap()
        .chars()
        .filter(char::is_ascii_digit)
        .collect();
    smoke.tmux.type_line(&format!("/resume {n}"));
    smoke.tmux.wait_for(
        "the view cleared and the strip naming the seeded session",
        |rows| {
            !rows.iter().any(|r| r.contains("saved sessions"))
                && strip_of(rows).is_some_and(|r| r.contains("seeded"))
        },
        s(10),
    );
    // The next prompt continues the seeded session's conversation.
    smoke.tmux.type_line("next");
    smoke.wait_any_row("the reply", "resumed answer", s(15));
    smoke.wait_at_rest(s(10));
    let reqs = smoke.fake.requests();
    assert_eq!(reqs.len(), 2, "{reqs:#?}");
    let sent = reqs[1]["messages"].to_string();
    assert!(sent.contains("seed question"), "{sent}");
    assert!(sent.contains("seeded answer"), "{sent}");
    assert!(sent.contains("next"), "{sent}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_session_shows_the_earlier_prompt_and_answer() {
    let Some((smoke, _serial)) = launch(
        SmokeConfig {
            seed_prompt: Some("seed question"),
            ..SmokeConfig::default()
        },
        Script::queue(vec![fake::text("seeded answer").into()]),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("/resume");
    let rows = smoke.wait_any_row("the session listing", "  seeded  ", s(5));
    let row = rows.iter().find(|r| r.contains("  seeded  ")).unwrap();
    let n: String = row
        .split(')')
        .next()
        .unwrap()
        .chars()
        .filter(char::is_ascii_digit)
        .collect();
    smoke.tmux.type_line(&format!("/resume {n}"));
    let rows = smoke.tmux.wait_for(
        "the earlier prompt and answer in the resumed transcript",
        |rows| {
            !rows.iter().any(|r| r.contains("saved sessions"))
                && rows[TRANSCRIPT].iter().any(|r| r.contains("seed question"))
                && rows[TRANSCRIPT].iter().any(|r| r.contains("seeded answer"))
        },
        s(10),
    );
    let question = rows.iter().position(|r| r.contains("seed question"));
    let answer = rows.iter().position(|r| r.contains("seeded answer"));
    assert!(question < answer, "{rows:#?}");
    assert_eq!(smoke.fake.request_count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::disallowed_methods)]
async fn slash_color_completes_and_colors_the_pane_title() {
    let Some((smoke, _serial)) = launch(SmokeConfig::default(), Script::default()).await else {
        return;
    };
    smoke.tmux.type_text("/col");
    smoke.tmux.send_keys(&["Tab"]);
    smoke.wait_any_row("the completed command", "/color", s(5));
    smoke.tmux.send_keys(&["C-a", "C-k"]);
    smoke.tmux.type_line("/color red");
    smoke.wait_any_row("the notice", "session color: red", s(5));
    let deadline = std::time::Instant::now() + s(5);
    let title = loop {
        let t = smoke.tmux.pane_title();
        if t.contains("● red") || std::time::Instant::now() > deadline {
            break t;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(title.contains("● red"), "{title}");
    assert_eq!(watch_tmux::hotl_title_color(&title).as_deref(), Some("red"));
    assert_eq!(smoke.fake.request_count(), 0);
}

fn first_run() -> SmokeConfig {
    SmokeConfig {
        first_run: true,
        ..SmokeConfig::default()
    }
}

fn no_picker(rows: &[String]) -> bool {
    !rows.iter().any(|r| r.contains("Pick a color palette"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_run_palette_choice_is_saved_and_not_asked_again() {
    let Some((mut smoke, _serial)) = launch(first_run(), Script::default()).await else {
        return;
    };
    let rows = smoke.tmux.capture();
    assert!(rows.iter().any(|r| r.contains("catppuccin")), "{rows:#?}");
    assert!(rows.iter().any(|r| r.contains("enter choose")), "{rows:#?}");
    smoke.tmux.send_keys(&["Down"]);
    smoke.tmux.send_keys(&["Enter"]);
    smoke.tmux.wait_for("the picker closed", no_picker, s(10));
    smoke.wait_resting_strip();
    let saved = std::fs::read_to_string(&smoke.cfg_path).unwrap();
    assert!(saved.contains("preset = \"catppuccin\""), "{saved}");
    smoke.tmux.send_keys(&["C-d"]);
    smoke.relaunch();
    smoke.wait_resting_strip();
    assert!(no_picker(&smoke.tmux.capture()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_run_palette_killed_without_a_choice_is_asked_again() {
    let Some((mut smoke, _serial)) = launch(first_run(), Script::default()).await else {
        return;
    };
    let before = std::fs::read_to_string(&smoke.cfg_path).unwrap();
    smoke.sigkill_pane();
    assert!(!smoke.marker.exists(), "{:?}", smoke.marker);
    smoke.relaunch();
    smoke
        .tmux
        .wait_for("the picker again", |rows| !no_picker(rows), s(10));
    assert_eq!(std::fs::read_to_string(&smoke.cfg_path).unwrap(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_on_the_first_run_palette_quits_without_writing() {
    let Some((mut smoke, _serial)) = launch(first_run(), Script::default()).await else {
        return;
    };
    let before = std::fs::read_to_string(&smoke.cfg_path).unwrap();
    smoke.tmux.send_keys(&["C-c"]);
    smoke.wait_exit();
    assert_eq!(std::fs::read_to_string(&smoke.cfg_path).unwrap(), before);
    assert!(!before.contains("preset"), "{before}");
    smoke.relaunch();
    smoke.wait_resting_strip();
    assert!(no_picker(&smoke.tmux.capture()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_color_draws_no_colour_sequences() {
    let cfg = SmokeConfig {
        env: vec![("NO_COLOR", "1"), ("COLORTERM", "truecolor")],
        ..SmokeConfig::default()
    };
    let Some((smoke, _serial)) = launch(cfg, Script::default()).await else {
        return;
    };
    let pane = smoke.tmux.capture_with_escapes();
    assert!(
        pane.contains("\x1b["),
        "the capture carries escapes: {pane:?}"
    );
    let mode = if cfg!(feature = "security-enforced") {
        " ask "
    } else {
        " bypass "
    };
    assert!(pane.contains(mode), "{pane:?}");
    assert!(
        !pane.contains("38;"),
        "a foreground colour was drawn: {pane:?}"
    );
    assert!(
        !pane.contains("48;"),
        "a background colour was drawn: {pane:?}"
    );
}

fn ask_mode() -> SmokeConfig {
    SmokeConfig {
        mode: "ask",
        ..SmokeConfig::default()
    }
}

fn composer_rows(rows: &[String]) -> Vec<String> {
    let top = rows.iter().rposition(|r| r.starts_with("  ┌"));
    let bottom = rows.iter().rposition(|r| r.starts_with("  └"));
    match (top, bottom) {
        (Some(t), Some(b)) if t < b => rows[t + 1..b].to_vec(),
        _ => Vec::new(),
    }
}

fn composer_has(rows: &[String], needle: &str) -> bool {
    composer_rows(rows).iter().any(|r| r.contains(needle))
}

#[allow(clippy::disallowed_methods)]
fn wait_requests(smoke: &Smoke, n: usize, within: Duration) {
    let deadline = std::time::Instant::now() + within;
    while smoke.fake.request_count() < n {
        assert!(
            std::time::Instant::now() < deadline,
            "waited for {n} requests, saw {}:\n{}",
            smoke.fake.request_count(),
            smoke.tmux.capture().join("\n")
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::disallowed_methods)]
async fn typing_through_an_ask_does_not_approve_it() {
    let Some((smoke, _serial)) = launch(
        ask_mode(),
        Script::queue(vec![
            fake::tool_use(
                "t1",
                "bash",
                serde_json::json!({"command": "echo typed-$((40+2))"}),
            )
            .after(s(1))
            .into(),
            fake::text("ran it after the pause").into(),
        ]),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("go");
    wait_requests(&smoke, 1, s(10));
    let stop = std::sync::atomic::AtomicBool::new(false);
    let rows = std::thread::scope(|scope| {
        let typer = scope.spawn(|| {
            for ch in "try the other way ".chars().cycle() {
                if stop.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                smoke.tmux.type_text(&ch.to_string());
                std::thread::sleep(Duration::from_millis(120));
            }
        });
        let deadline = std::time::Instant::now() + s(10);
        let seen = loop {
            let rows = smoke.tmux.capture();
            if rows.iter().any(|r| r.contains("run this shell command?"))
                && rows.iter().any(|r| r.contains("hold on"))
                && rows[STRIP].contains("waiting on you")
            {
                break Ok(rows);
            }
            if std::time::Instant::now() >= deadline {
                break Err(rows);
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        if seen.is_ok() {
            std::thread::sleep(Duration::from_millis(120 * 17));
        }
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        typer.join().expect("the typing thread");
        seen
    })
    .unwrap_or_else(|rows| {
        panic!(
            "the held card never showed while keys were being typed:\n{}",
            rows.join("\n")
        )
    });
    assert!(rows[STRIP].contains("waiting on you"), "{rows:#?}");
    assert_eq!(smoke.fake.request_count(), 1, "the tool must not have run");
    smoke.wait_any_row("the armed key line", "y allow once", s(5));
    assert_eq!(smoke.fake.request_count(), 1, "the tool must not have run");
    smoke.tmux.send_keys(&["y"]);
    smoke.wait_any_row("the answer", "ran it after the pause", s(15));
    let bodies = smoke.fake.bodies();
    assert_eq!(bodies.len(), 2, "{bodies:#?}");
    assert!(bodies[1].contains("typed-42"), "{}", bodies[1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_bash_command_is_readable_in_the_ask() {
    let command = format!(
        "echo {}\necho {}\necho last-line-of-three {}",
        "a".repeat(95),
        "b".repeat(95),
        "c".repeat(76)
    );
    assert!(command.len() >= 300, "{}", command.len());
    let Some((smoke, _serial)) = launch(
        ask_mode(),
        Script::queue(vec![
            fake::tool_use("t1", "bash", serde_json::json!({"command": command})).into(),
            fake::text("left it alone").into(),
        ]),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("go");
    let rows = smoke.tmux.wait_for(
        "the shell card with its last line and keys",
        |rows| {
            rows.iter().any(|r| r.contains("run this shell command?"))
                && rows.iter().any(|r| r.contains("echo last-line-of-three"))
                && rows.iter().any(|r| r.contains("y allow once"))
        },
        s(15),
    );
    assert!(
        rows.iter().any(|r| r.contains("echo aaaa")),
        "the first line too: {rows:#?}"
    );
    smoke.tmux.send_keys(&["n"]);
    smoke.wait_any_row("the deny-reason field", "deny reason", s(5));
    smoke.tmux.send_keys(&["Enter"]);
    smoke.wait_any_row("the answer", "left it alone", s(15));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tall_diff_keeps_the_keys_on_screen() {
    let content: String = (1..=120)
        .map(|i| format!("row {i} of the tall file\n"))
        .collect();
    let Some((smoke, _serial)) = launch(
        ask_mode(),
        Script::queue(vec![
            fake::tool_use(
                "t1",
                "write",
                serde_json::json!({"path": "tall.txt", "content": content}),
            )
            .into(),
            fake::text("wrote the tall file").into(),
        ]),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("go");
    let rows = smoke.tmux.wait_for(
        "the write card with its keys",
        |rows| {
            rows.iter().any(|r| r.contains("row 1 of the tall file"))
                && rows.iter().any(|r| r.contains("y allow once"))
        },
        s(15),
    );
    assert!(rows.iter().any(|r| r.contains("d whole diff")), "{rows:#?}");
    assert!(rows[STRIP].contains("waiting on you"), "{rows:#?}");
    smoke.tmux.send_keys(&["d"]);
    smoke.tmux.send_keys(&["NPage", "NPage", "NPage"]);
    let rows = smoke.tmux.wait_for(
        "the diff paged with the keys still there",
        |rows| {
            !rows.iter().any(|r| r.contains("row 1 of the tall file"))
                && rows.iter().any(|r| r.contains("of the tall file"))
                && rows.iter().any(|r| r.contains("y allow once"))
        },
        s(5),
    );
    assert!(rows.iter().any(|r| r.contains("d whole diff")), "{rows:#?}");
    smoke.tmux.send_keys(&["y"]);
    smoke.wait_any_row("the answer", "wrote the tall file", s(15));
    let written = std::fs::read_to_string(smoke.file("tall.txt")).expect("tall.txt");
    assert_eq!(written.lines().count(), 120);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allow_for_this_session_stops_the_second_ask() {
    let run = |id: &str| -> fake::Reply {
        fake::tool_use(
            id,
            "write",
            serde_json::json!({"path": "notes.txt", "content": format!("written by {id}\n")}),
        )
        .into()
    };
    let Some((smoke, _serial)) = launch(
        ask_mode(),
        Script::queue(vec![
            run("t1"),
            run("t2"),
            fake::text("first round done").into(),
            run("t3"),
            fake::text("second round done").into(),
        ]),
    )
    .await
    else {
        return;
    };
    let session_key = "allow for this session · n deny";
    smoke.tmux.type_line("go");
    smoke.wait_any_row("the first ask, armed", session_key, s(15));
    smoke.tmux.send_keys(&["a"]);
    smoke.wait_any_row(
        "the first round, with no second card",
        "first round done",
        s(15),
    );
    smoke.wait_at_rest(s(10));
    assert_eq!(smoke.fake.request_count(), 3);
    smoke.tmux.type_line("/permissions");
    let rows = smoke.tmux.wait_for(
        "the session pass listed",
        |rows| rows.iter().any(|r| r.contains("1  write")),
        s(5),
    );
    assert!(rows.iter().any(|r| r.contains("this session")), "{rows:#?}");
    smoke.tmux.type_line("/permissions forget 1");
    smoke.wait_any_row("the forget notice", "forgot session pass 1", s(5));
    smoke.tmux.type_line("again");
    smoke.wait_any_row("the third run asks again", session_key, s(15));
    assert_eq!(smoke.fake.request_count(), 4);
    smoke.tmux.send_keys(&["y"]);
    smoke.wait_any_row("the second round", "second round done", s(15));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::disallowed_methods)]
async fn a_shell_command_without_the_sandbox_offers_no_session_pass() {
    let Some((smoke, _serial)) = launch(
        ask_mode(),
        Script::queue(vec![
            fake::tool_use(
                "t1",
                "bash",
                serde_json::json!({"command": "echo pass-$((1+1))"}),
            )
            .into(),
            fake::text("ran it once").into(),
        ]),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("go");
    let rows = smoke.wait_any_row("the armed shell ask", "y allow once", s(15));
    assert!(rows.iter().any(|r| r.contains("NO SANDBOX")), "{rows:#?}");
    assert!(
        !rows
            .iter()
            .any(|r| r.contains("allow for this session") || r.contains("a allows")),
        "{rows:#?}"
    );
    smoke.tmux.send_keys(&["a"]);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(smoke.fake.request_count(), 1, "a must not answer the ask");
    smoke.tmux.send_keys(&["y"]);
    smoke.wait_any_row("the answer", "ran it once", s(15));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plan_reply_starting_with_a_is_typed_not_approved() {
    let Some((smoke, _serial)) = launch(
        SmokeConfig {
            mode: "plan",
            ..SmokeConfig::default()
        },
        Script::queue(vec![
            fake::tool_use(
                "t1",
                "present_plan",
                serde_json::json!({"summary": "swap the parser", "todos": [{"content": "swap it", "status": "completed"}]}),
            )
            .into(),
            fake::text("the plan is up").into(),
            fake::text("revised as asked").into(),
        ]),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("make a plan");
    smoke.wait_any_row("the plan card", "tab to answer", s(15));
    smoke.wait_at_rest(s(10));
    smoke.tmux.type_text("add tests too");
    smoke.tmux.wait_for(
        "the reply typed into the composer",
        |rows| composer_has(rows, "add tests too"),
        s(5),
    );
    smoke.tmux.send_keys(&["Enter"]);
    let rows = smoke.wait_any_row("the reply's answer", "revised as asked", s(15));
    assert!(
        !rows.iter().any(|r| r.contains("plan approved")),
        "{rows:#?}"
    );
    let bodies = smoke.fake.bodies();
    assert_eq!(bodies.len(), 3, "{bodies:#?}");
    assert!(bodies[2].contains("add tests too"), "{}", bodies[2]);
    assert!(
        !bodies
            .iter()
            .any(|b| b.contains("Approved. Implement the plan")),
        "{bodies:#?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_with_a_draft_clears_it_first() {
    let Some((smoke, _serial)) = launch(SmokeConfig::default(), Script::default()).await else {
        return;
    };
    smoke.tmux.type_text("half a thought");
    smoke.tmux.wait_for(
        "the draft",
        |rows| composer_has(rows, "half a thought"),
        s(5),
    );
    smoke.tmux.send_keys(&["C-c"]);
    let rows = smoke.wait_any_row("the cleared hint", "draft cleared", s(5));
    assert!(!composer_has(&rows, "half a thought"), "{rows:#?}");
    assert!(TmuxSession::server_alive(smoke.tmux.socket()));
    smoke.tmux.send_keys(&["Up"]);
    smoke.tmux.wait_for(
        "the draft brought back",
        |rows| composer_has(rows, "half a thought"),
        s(5),
    );
    smoke.tmux.send_keys(&["C-c"]);
    smoke.wait_any_row("the cleared hint again", "ctrl-c again to quit", s(5));
    assert!(TmuxSession::server_alive(smoke.tmux.socket()));
    smoke.tmux.send_keys(&["C-c"]);
    smoke.wait_exit();
    assert_eq!(smoke.fake.request_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn esc_with_a_draft_interrupts_and_keeps_the_draft() {
    let Some((smoke, _serial)) = launch(
        SmokeConfig::default(),
        Script::queue(vec![fake::text("far too slow").after(s(30)).into()]),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("go");
    wait_requests(&smoke, 1, s(10));
    smoke.wait_any_row("the busy hint", "esc interrupt", s(10));
    smoke.tmux.type_text("keep this draft");
    smoke.tmux.wait_for(
        "the draft",
        |rows| composer_has(rows, "keep this draft"),
        s(5),
    );
    smoke.tmux.send_keys(&["Escape"]);
    let rows = smoke.wait_at_rest(s(5));
    assert!(composer_has(&rows, "keep this draft"), "{rows:#?}");
    assert!(
        !rows.iter().any(|r| r.contains("far too slow")),
        "{rows:#?}"
    );
    assert_eq!(smoke.fake.request_count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_j_and_alt_enter_make_a_newline_under_tmux() {
    let Some((smoke, _serial)) = launch(
        SmokeConfig::default(),
        Script::queue(vec![fake::text("got three lines").into()]),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_text("one");
    smoke.tmux.send_keys(&["C-j"]);
    smoke.tmux.type_text("two");
    smoke.tmux.send_keys(&["M-Enter"]);
    smoke.tmux.type_text("three");
    smoke.tmux.wait_for(
        "three rows in the composer",
        |rows| {
            let inside = composer_rows(rows);
            ["one", "two", "three"].iter().all(|w| {
                inside
                    .iter()
                    .any(|r| r.trim_end().trim_end_matches('│').trim_end().ends_with(w))
            })
        },
        s(5),
    );
    assert_eq!(smoke.fake.request_count(), 0, "a newline sends nothing");
    smoke.tmux.send_keys(&["Enter"]);
    smoke.wait_any_row("the answer", "got three lines", s(15));
    let bodies = smoke.fake.bodies();
    assert_eq!(bodies.len(), 1, "{bodies:#?}");
    assert!(bodies[0].contains("one\\ntwo\\nthree"), "{}", bodies[0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_path_prompt_is_sent_not_rejected() {
    let Some((smoke, _serial)) = launch(
        SmokeConfig::default(),
        Script::queue(vec![fake::text("looked at the hosts file").into()]),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("/etc/hosts has a duplicate");
    smoke.wait_any_row("the answer", "looked at the hosts file", s(15));
    let bodies = smoke.fake.bodies();
    assert_eq!(bodies.len(), 1, "{bodies:#?}");
    assert!(
        bodies[0].contains("/etc/hosts has a duplicate"),
        "{}",
        bodies[0]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panicking_tool_keeps_the_console_drawn_with_three_workers() {
    let Some((smoke, _serial)) = launch(
        SmokeConfig {
            keep_shell: true,
            env: vec![
                ("HOTL_CONCURRENCY_WORKER_THREADS", "3"),
                ("HOTL_TEST_PANIC_TOOL", "1"),
                ("HOTL_LOG", "1"),
            ],
            ..SmokeConfig::default()
        },
        Script::queue(vec![
            fake::tool_use("t1", "boom", serde_json::json!({})).into()
        ]),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("trip the panic");
    let rows = smoke.wait_any_row("the notice", "an internal task failed", s(20));
    assert!(
        rows.iter()
            .any(|r| r.contains("an internal task failed: tool panicked on purpose")),
        "{}",
        rows.join("\n")
    );
    assert!(
        rows.iter().any(|r| r.starts_with("  ┌")),
        "the composer is still drawn:\n{}",
        rows.join("\n")
    );
    smoke.wait_at_rest(s(10));
    smoke.tmux.type_line("/quit");
    let shell = smoke.wait_any_row("the shell after hotl", SHELL_BACK, s(10));
    let at_rest = smoke.masks.at_rest.clone();
    for row in &shell {
        assert!(
            !["┌", "│", "└", "an internal task failed", "trip the panic"]
                .iter()
                .any(|piece| row.contains(piece))
                && !row.contains(&at_rest),
            "a piece of the console was left on the shell's screen:\n{}",
            shell.join("\n")
        );
    }
    let logs = smoke.marker.with_file_name("logs");
    let log: String = std::fs::read_dir(&logs)
        .unwrap_or_else(|e| panic!("{}: {e}", logs.display()))
        .filter_map(|entry| std::fs::read_to_string(entry.ok()?.path()).ok())
        .collect();
    assert!(
        log.lines().any(|line| line.contains(r#""kind":"note""#)
            && line.contains(r#""name":"panic""#)
            && line.contains("tool panicked on purpose")),
        "the worker's panic is a note in the debug log, not a restored screen:\n{log}"
    );
}

const WORKER_SETTINGS: [&str; 2] = ["3", "0"];

#[allow(clippy::disallowed_methods)]
fn wait_gone(smoke: &Smoke, within: Duration) -> Duration {
    let started = std::time::Instant::now();
    while TmuxSession::server_alive(smoke.tmux.socket()) {
        assert!(
            started.elapsed() < within,
            "hotl did not exit within {within:?}:\n{}",
            smoke.tmux.capture().join("\n")
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    started.elapsed()
}

fn process_alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

#[allow(clippy::disallowed_methods)]
async fn quit_with_a_sleeper_running(
    workers: &'static str,
    call: serde_json::Value,
    reply: Option<&str>,
) {
    let mut script = vec![fake::tool_use("b1", "bash", call).into()];
    if let Some(text) = reply {
        script.push(fake::text(text).into());
    }
    let Some((smoke, _serial)) = launch(
        SmokeConfig {
            env: vec![("HOTL_CONCURRENCY_WORKER_THREADS", workers)],
            ..SmokeConfig::default()
        },
        Script::queue(script),
    )
    .await
    else {
        return;
    };
    smoke.tmux.type_line("start the sleeper");
    smoke.wait_any_row("the ask, armed", "y allow once", s(20));
    smoke.tmux.send_keys(&["y"]);
    let pid_file = smoke.file("child.pid");
    let deadline = std::time::Instant::now() + s(20);
    let pid = loop {
        if let Some(pid) = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|t| t.trim().parse::<i32>().ok())
        {
            break pid;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "workers {workers}: the bash call never wrote its child's id:\n{}",
            smoke.tmux.capture().join("\n")
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    if let Some(text) = reply {
        smoke.wait_any_row("the reply", text, s(20));
    }
    assert!(
        process_alive(pid),
        "workers {workers}: sleep {pid} is running"
    );
    smoke.tmux.type_line("/quit");
    let took = wait_gone(&smoke, s(10));
    assert!(took < s(1), "workers {workers}: quitting took {took:?}");
    let ended = std::time::Instant::now();
    while process_alive(pid) {
        if ended.elapsed() > s(2) {
            unsafe { libc::kill(pid, libc::SIGKILL) };
            panic!("workers {workers}: sleep {pid} was still running 2 s after hotl ended");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quitting_mid_turn_leaves_no_child_running() {
    for workers in WORKER_SETTINGS {
        quit_with_a_sleeper_running(
            workers,
            serde_json::json!({"command": "sleep 30 & echo $! > child.pid; wait"}),
            None,
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quitting_with_a_background_job_leaves_no_child_running() {
    for workers in WORKER_SETTINGS {
        quit_with_a_sleeper_running(
            workers,
            serde_json::json!({"command": "sleep 30 & echo $! > child.pid; wait", "background": true}),
            Some("the job is running"),
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quitting_takes_under_a_second() {
    for workers in WORKER_SETTINGS {
        for round in 0..20 {
            let Some((smoke, _serial)) = launch(
                SmokeConfig {
                    env: vec![("HOTL_CONCURRENCY_WORKER_THREADS", workers)],
                    ..SmokeConfig::default()
                },
                Script::default(),
            )
            .await
            else {
                return;
            };
            smoke.tmux.type_line("/quit");
            let took = wait_gone(&smoke, s(10));
            assert!(
                took < s(1),
                "workers {workers}, round {round}: quitting took {took:?}"
            );
        }
    }
}

#[allow(clippy::disallowed_methods)]
fn slow_git(dir: &std::path::Path, when: &str) -> (String, PathBuf) {
    let real = std::process::Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .expect("sh");
    let real = String::from_utf8_lossy(&real.stdout).trim().to_string();
    assert!(!real.is_empty(), "git is on PATH");
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let pids = dir.join("git.pids");
    let script = format!(
        "#!/bin/sh\ncase \" $* \" in\n  {when}) echo $$ >> '{}'; exec sleep 30;;\nesac\nexec '{real}' \"$@\"\n",
        pids.display()
    );
    let git = bin.join("git");
    std::fs::write(&git, script).unwrap();
    let mut perms = std::fs::metadata(&git).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&git, perms).unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    (path, pids)
}

#[allow(clippy::disallowed_methods)]
fn first_held_git(smoke: &Smoke, pids: &std::path::Path, workers: &str) -> i32 {
    let deadline = std::time::Instant::now() + s(20);
    loop {
        if let Some(pid) = std::fs::read_to_string(pids)
            .ok()
            .and_then(|t| t.lines().next().and_then(|l| l.trim().parse::<i32>().ok()))
        {
            return pid;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "workers {workers}: the slow git was never called:\n{}",
            smoke.tmux.capture().join("\n")
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[allow(clippy::disallowed_methods)]
fn all_gone(pids: &std::path::Path, workers: &str) {
    let held: Vec<i32> = std::fs::read_to_string(pids)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect();
    let ended = std::time::Instant::now();
    while let Some(pid) = held.iter().copied().find(|p| process_alive(*p)) {
        if ended.elapsed() > s(2) {
            for p in &held {
                unsafe { libc::kill(*p, libc::SIGKILL) };
            }
            panic!("workers {workers}: git {pid} was still running 2 s after hotl ended");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quitting_while_a_sub_agent_waits_for_its_worktree_leaves_no_git_running() {
    for workers in WORKER_SETTINGS {
        let bin_dir = tempfile::tempdir().unwrap();
        let (path, pids) = slow_git(bin_dir.path(), "*\" worktree add \"*");
        let path: &'static str = Box::leak(path.into_boxed_str());
        let Some((smoke, _serial)) = launch(
            SmokeConfig {
                mode: "ask",
                extra_toml: "\n[agents]\nisolation = \"worktree\"\n",
                env: vec![("HOTL_CONCURRENCY_WORKER_THREADS", workers), ("PATH", path)],
                ..SmokeConfig::default()
            },
            Script::queue(vec![fake::tool_use(
                "s1",
                "spawn",
                serde_json::json!({"agent_type": "general-purpose", "task": "edit a file"}),
            )
            .into()]),
        )
        .await
        else {
            return;
        };
        smoke.tmux.type_line("start a sub-agent");
        smoke.wait_any_row("the spawn ask", "y allow once", s(20));
        smoke.tmux.send_keys(&["y"]);
        let pid = first_held_git(&smoke, &pids, workers);
        assert!(
            process_alive(pid),
            "workers {workers}: git {pid} is running"
        );
        smoke.tmux.type_line("/quit");
        let took = wait_gone(&smoke, s(10));
        assert!(took < s(1), "workers {workers}: quitting took {took:?}");
        all_gone(&pids, workers);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quitting_while_the_engine_is_still_being_built_leaves_no_git_running() {
    for workers in WORKER_SETTINGS {
        let bin_dir = tempfile::tempdir().unwrap();
        let (path, pids) = slow_git(bin_dir.path(), "*");
        let path: &'static str = Box::leak(path.into_boxed_str());
        let Some((smoke, _serial)) = launch(
            SmokeConfig {
                env: vec![("HOTL_CONCURRENCY_WORKER_THREADS", workers), ("PATH", path)],
                ..first_run()
            },
            Script::default(),
        )
        .await
        else {
            return;
        };
        let pid = first_held_git(&smoke, &pids, workers);
        assert!(
            process_alive(pid),
            "workers {workers}: git {pid} is running"
        );
        smoke.tmux.send_keys(&["C-c"]);
        let took = wait_gone(&smoke, s(10));
        assert!(took < s(1), "workers {workers}: quitting took {took:?}");
        all_gone(&pids, workers);
    }
}

type RuntimeCase = (
    &'static str,
    &'static str,
    Vec<(&'static str, &'static str)>,
    &'static str,
);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_console_runs_on_three_workers_unless_told_one_thread() {
    let cases: [RuntimeCase; 3] = [
        (
            "nothing set",
            "",
            vec![("HOTL_CONCURRENCY_WORKER_THREADS", "")],
            "main thread and 3 worker threads",
        ),
        (
            "worker_threads = 0",
            "\n[concurrency]\nworker_threads = 0\n",
            vec![("HOTL_CONCURRENCY_WORKER_THREADS", "")],
            "one thread",
        ),
        (
            "HOTL_CONCURRENCY_WORKER_THREADS=0",
            "",
            vec![("HOTL_CONCURRENCY_WORKER_THREADS", "0")],
            "one thread",
        ),
    ];
    for (case, extra_toml, mut env, want) in cases {
        env.push(("HOTL_LOG", "1"));
        let Some((smoke, _serial)) = launch(
            SmokeConfig {
                extra_toml,
                env,
                ..SmokeConfig::default()
            },
            Script::default(),
        )
        .await
        else {
            return;
        };
        let logs = smoke.marker.with_file_name("logs");
        let notes: Vec<serde_json::Value> = std::fs::read_dir(&logs)
            .unwrap_or_else(|e| panic!("{case}: {}: {e}", logs.display()))
            .filter_map(|entry| std::fs::read_to_string(entry.ok()?.path()).ok())
            .flat_map(|text| {
                text.lines()
                    .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                    .collect::<Vec<_>>()
            })
            .filter(|v| v["kind"] == "note" && v["name"] == "runtime")
            .collect();
        assert_eq!(notes.len(), 1, "{case}: {notes:?}");
        assert_eq!(notes[0]["detail"], want, "{case}");
        smoke.tmux.type_line("/quit");
        wait_gone(&smoke, s(10));
    }
}
