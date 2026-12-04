use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use hotl_engine::{EngineConfig, Outcome};
use serde_json::Value;

use crate::{cli_tables, doctor_rows, exit_codes, wire};

const REGENERATE: &str = "UPDATE_DOCS=1 cargo nextest run -p hotl --test it docs_facts";

const OTHER_TOOLS_FLAGS: &[(&str, &[&str])] = &[
    (
        "cargo",
        &[
            "--features",
            "--locked",
            "--no-default-features",
            "--release",
            "--workspace",
        ],
    ),
    ("gemini", &["--acp"]),
    ("scripts/release.sh", &["--tag-only"]),
    ("the grep tool's path argument", &["--path"]),
    ("every hotl command", &["--help"]),
    ("a mistyped flag shown on purpose", &["--dryrun"]),
];

const RETIRED_CLAIMS: &[(&str, &str, &str)] = &[
    ("M5", "quickstart.md", "roll back to its checkpoint"),
    ("M6", "quickstart.md", "keys present"),
    ("M7", "quickstart.md", "a banner"),
    ("M8", "quickstart.md", "[y/N]"),
    ("M9", "configuration.md", "max 25 turns"),
    ("M9", "configuration.md", "32000"),
    ("M13", "tui.md", "--fork-from [id]"),
];

type Generator = fn() -> String;

fn repo() -> PathBuf {
    PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets it")).join("../..")
}

fn docs_dir() -> PathBuf {
    repo().join("site/src/content/docs")
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .replace("\r\n", "\n")
}

fn updating() -> bool {
    std::env::var("UPDATE_DOCS").as_deref() == Ok("1")
}

fn pages() -> Vec<PathBuf> {
    let mut pages: Vec<PathBuf> = std::fs::read_dir(docs_dir())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "md" || x == "mdx"))
        .collect();
    pages.sort();
    pages.push(repo().join("README.md"));
    pages
}

fn page_name(path: &Path) -> String {
    path.strip_prefix(repo())
        .unwrap_or(path)
        .display()
        .to_string()
}

fn block_span(text: &str, name: &str) -> Option<(usize, usize)> {
    let begin = format!("<!-- gen:{name}:begin -->\n");
    let end = format!("<!-- gen:{name}:end -->");
    let i = text.find(&begin)? + begin.len();
    let j = i + text[i..].find(&end)?;
    Some((i, j))
}

fn cell(text: &str) -> String {
    text.replace('\n', " ").replace('|', "\\|")
}

fn engine_defaults() -> String {
    let c = EngineConfig::default();
    let on = |b: bool| if b { "on" } else { "off" };
    format!(
        "| Setting | Default |\n|---|---|\n\
         | Model steps per prompt | {} |\n\
         | Output tokens per reply | {} |\n\
         | Tool failures in a row before the turn stops | {} |\n\
         | Adaptive thinking | {} |\n\
         | Static prompt caching | {} |\n",
        c.max_turns,
        c.max_tokens,
        c.tool_failure_budget,
        on(c.thinking),
        on(c.cache_static),
    )
}

fn json_stream_schema() -> Value {
    let path = repo().join("site/public/schema/json-stream-v2.schema.json");
    serde_json::from_str(&read(&path)).unwrap()
}

fn json_frame_types() -> String {
    let schema = json_stream_schema();
    let mut out = String::from("| `type` | What it says |\n|---|---|\n");
    for frame in schema["oneOf"].as_array().unwrap() {
        let name = frame["properties"]["type"]["const"].as_str().unwrap();
        let about = frame["description"].as_str().unwrap_or("");
        out.push_str(&format!("| `{name}` | {} |\n", cell(about)));
    }
    out
}

fn outcome_kinds_in_schema() -> Vec<(String, Vec<String>)> {
    let schema = json_stream_schema();
    schema["$defs"]["OutcomeFrame"]["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|kind| {
            let props = kind["properties"].as_object().unwrap();
            let name = props["kind"]["const"].as_str().unwrap().to_string();
            let mut fields: Vec<String> = props.keys().filter(|k| *k != "kind").cloned().collect();
            fields.sort();
            (name, fields)
        })
        .collect()
}

fn outcome_kinds() -> String {
    let mut out = String::from("| `outcome.kind` | Other fields |\n|---|---|\n");
    for (name, fields) in outcome_kinds_in_schema() {
        let fields = if fields.is_empty() {
            "—".to_string()
        } else {
            fields
                .iter()
                .map(|f| format!("`{f}`"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        out.push_str(&format!("| `{name}` | {fields} |\n"));
    }
    out
}

fn one_of_each_outcome() -> Vec<Outcome> {
    vec![
        Outcome::Done { text: "t".into() },
        Outcome::Cancelled,
        Outcome::TurnLimit,
        Outcome::Refused,
        Outcome::DoomLoop {
            pattern: "p".into(),
        },
        Outcome::ToolFailureBudget { tool: "t".into() },
        Outcome::DenialSpiral {
            consecutive: 3,
            total: 3,
        },
        Outcome::Budget {
            kind: "tool_calls".into(),
            used: 1.0,
            cap: 1.0,
        },
        Outcome::Error {
            message: "m".into(),
        },
    ]
}

fn exit_code_table() -> String {
    let kinds: Vec<(i32, String)> = one_of_each_outcome()
        .iter()
        .map(|o| {
            let kind = wire::outcome_frame(o)["kind"].as_str().unwrap().to_string();
            (exit_codes::exit_code(o), kind)
        })
        .collect();
    let mut covered: Vec<&str> = kinds.iter().map(|(_, k)| k.as_str()).collect();
    covered.sort_unstable();
    let mut in_schema: Vec<String> = outcome_kinds_in_schema()
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    in_schema.sort();
    assert_eq!(
        covered, in_schema,
        "one_of_each_outcome in crates/hotl/tests/it/docs_facts.rs needs one outcome of each kind"
    );
    let mut out = String::from("| Code | Meaning | `outcome.kind` |\n|---|---|---|\n");
    for (code, kind) in &kinds {
        assert!(
            exit_codes::EXIT_CODES.iter().any(|(listed, _)| listed == code),
            "`{kind}` exits {code}, which is missing from EXIT_CODES in crates/hotl/src/exit_codes.rs"
        );
    }
    for (code, meaning) in exit_codes::EXIT_CODES {
        let mine: Vec<String> = kinds
            .iter()
            .filter(|(c, _)| c == code)
            .map(|(_, k)| format!("`{k}`"))
            .collect();
        let mine = if mine.is_empty() {
            "—".to_string()
        } else {
            mine.join(", ")
        };
        let mut meaning = meaning.to_string();
        meaning[..1].make_ascii_uppercase();
        out.push_str(&format!("| `{code}` | {meaning}. | {mine} |\n"));
    }
    out
}

fn is_version_line(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("hotl ") else {
        return false;
    };
    let Some(version) = rest.strip_suffix(" \u{2014} doctor") else {
        return false;
    };
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn doctor_sample_problem(block: &str) -> Option<String> {
    let lines: Vec<&str> = block
        .lines()
        .filter(|l| !l.trim_start().starts_with("```"))
        .collect();
    let first = lines.first().copied().unwrap_or("");
    if !is_version_line(first) {
        return Some(format!(
            "its first line is `{first}`, not `hotl X.Y.Z \u{2014} doctor`"
        ));
    }
    let mut labels: Vec<&str> = lines[1..]
        .iter()
        .filter_map(|l| {
            ["  ok    ", "  warn  ", "  FAIL  "]
                .iter()
                .find_map(|tag| l.strip_prefix(tag))
        })
        .map(doctor_rows::label_of)
        .collect();
    labels.dedup();
    (labels != doctor_rows::ROW_LABELS).then(|| {
        format!(
            "its row labels are {labels:?}, but hotl doctor prints {:?} \
             (ROW_LABELS in crates/hotl/src/doctor_rows.rs)",
            doctor_rows::ROW_LABELS
        )
    })
}

#[allow(clippy::disallowed_methods)]
fn doctor_sample() -> String {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    for sub in ["home", "xdg-config", "xdg-data", "xdg-runtime", "work"] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    let out = Command::new(env!("CARGO_BIN_EXE_hotl"))
        .arg("doctor")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("xdg-config"))
        .env("XDG_DATA_HOME", root.join("xdg-data"))
        .env("XDG_RUNTIME_DIR", root.join("xdg-runtime"))
        .env("HOTL_MODEL", "openai/gpt-5")
        .env("OPENAI_API_KEY", "sk-your-key-here")
        .env("HOTL_PERMISSIONS", "ask")
        .current_dir(root.join("work"))
        .stdin(Stdio::null())
        .output()
        .expect("hotl doctor runs");
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    let canonical = dunce::canonicalize(&root).unwrap_or(root.clone());
    for base in [canonical, root] {
        for (sub, shown) in [
            ("xdg-config", "~/.config"),
            ("xdg-data", "~/.local/share"),
            ("work", "~/project"),
            ("home", "~"),
        ] {
            text = text.replace(&base.join(sub).display().to_string(), shown);
        }
    }
    format!("```\n{text}```\n")
}

#[test]
fn generated_blocks_match_the_code() {
    let generated: [(&str, &str, Generator); 4] = [
        ("configuration.md", "engine-defaults", engine_defaults),
        ("configuration.md", "json-frame-types", json_frame_types),
        ("configuration.md", "outcome-kinds", outcome_kinds),
        ("configuration.md", "exit-codes", exit_code_table),
    ];
    let mut problems = Vec::new();
    for (page, name, make) in generated {
        let path = docs_dir().join(page);
        let text = read(&path);
        let Some((i, j)) = block_span(&text, name) else {
            problems.push(format!(
                "{page} has no `<!-- gen:{name}:begin -->` … `<!-- gen:{name}:end -->` block; \
                 add the two marker lines, then run {REGENERATE}"
            ));
            continue;
        };
        let want = make();
        if text[i..j] == want {
            continue;
        }
        if updating() {
            std::fs::write(&path, format!("{}{want}{}", &text[..i], &text[j..])).unwrap();
            continue;
        }
        problems.push(format!(
            "{page}: the `{name}` block is out of date with the code. Regenerate: {REGENERATE}"
        ));
    }
    let page = "quickstart.md";
    let path = docs_dir().join(page);
    let text = read(&path);
    match block_span(&text, "doctor-rows") {
        None => problems.push(format!(
            "{page} has no `<!-- gen:doctor-rows:begin -->` … `<!-- gen:doctor-rows:end -->` \
             block; add the two marker lines, then run {REGENERATE}"
        )),
        Some((i, j)) => {
            if let Some(why) = doctor_sample_problem(&text[i..j]) {
                if updating() {
                    let want = doctor_sample();
                    std::fs::write(&path, format!("{}{want}{}", &text[..i], &text[j..])).unwrap();
                    if let Some(still) = doctor_sample_problem(&want) {
                        problems.push(format!(
                            "{page}: a fresh `hotl doctor` run does not match ROW_LABELS: {still}"
                        ));
                    }
                } else {
                    problems.push(format!(
                        "{page}: the `doctor-rows` sample is out of date: {why}. \
                         Regenerate: {REGENERATE}"
                    ));
                }
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

fn backtick_spans(line: &str) -> Vec<&str> {
    line.split('`').skip(1).step_by(2).collect()
}

fn long_flags(span: &str) -> Vec<&str> {
    let bytes = span.as_bytes();
    let mut found = Vec::new();
    let mut i = 0;
    while let Some(at) = span[i..].find("--") {
        let start = i + at;
        let before_ok =
            start == 0 || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'-');
        let mut end = start + 2;
        while end < bytes.len()
            && (bytes[end].is_ascii_lowercase()
                || bytes[end].is_ascii_digit()
                || bytes[end] == b'-')
        {
            end += 1;
        }
        if before_ok && end > start + 2 && bytes[start + 2].is_ascii_lowercase() {
            found.push(&span[start..end]);
        }
        i = end.max(start + 2);
    }
    found
}

#[test]
fn every_documented_command_and_flag_exists() {
    let commands: Vec<&str> = cli_tables::SUBCOMMANDS.iter().map(|(n, _)| *n).collect();
    let known_flag = |flag: &str| {
        cli_tables::FLAGS.iter().any(|(_, f, _)| *f == flag)
            || OTHER_TOOLS_FLAGS
                .iter()
                .any(|(_, flags)| flags.contains(&flag))
    };
    let mut problems = Vec::new();
    for path in pages() {
        let page = page_name(&path);
        let mut fenced = false;
        for (n, line) in read(&path).lines().enumerate() {
            let at = format!("{page}:{}", n + 1);
            if line.trim_start().starts_with("```") {
                fenced = !fenced;
                continue;
            }
            if fenced {
                let rest = line.trim_start();
                let rest = rest.strip_prefix("$ ").unwrap_or(rest);
                if let Some(word) = rest.strip_prefix("hotl ") {
                    let word: String = word
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                        .collect();
                    let is_word = word.chars().next().is_some_and(|c| c.is_ascii_lowercase())
                        && word
                            .chars()
                            .all(|c| c.is_ascii_lowercase() || c == '-' || c == '_');
                    if is_word && !commands.contains(&word.as_str()) {
                        problems.push(format!(
                            "{at}: `hotl {word}` is not a hotl command (SUBCOMMANDS in \
                             crates/hotl/src/cli_tables.rs)"
                        ));
                    }
                }
                continue;
            }
            for span in backtick_spans(line) {
                for flag in long_flags(span) {
                    if !known_flag(flag) {
                        problems.push(format!(
                            "{at}: `{flag}` is not a hotl flag (FLAGS in \
                             crates/hotl/src/cli_tables.rs) or another tool's flag \
                             (OTHER_TOOLS_FLAGS in crates/hotl/tests/it/docs_facts.rs); \
                             fix the page or add the flag where it belongs"
                        ));
                    }
                }
            }
        }
    }
    let slash: Vec<String> = hotl_tui::complete::builtins()
        .into_iter()
        .map(|c| c.name)
        .collect();
    let tui = docs_dir().join("tui.md");
    for (n, line) in read(&tui).lines().enumerate() {
        let Some(rest) = line.strip_prefix("| `/") else {
            continue;
        };
        let name: String = rest
            .chars()
            .take_while(|c| c.is_ascii_lowercase() || *c == '-')
            .collect();
        if !name.is_empty() && !slash.contains(&name) {
            problems.push(format!(
                "site/src/content/docs/tui.md:{}: `/{name}` is not a console command \
                 (BUILTINS in crates/hotl-tui/src/complete.rs)",
                n + 1
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn the_help_docs_row_points_at_the_site() {
    let config = std::fs::read_dir(repo().join("site"))
        .expect("site folder")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("astro.config."))
        })
        .map(|p| read(&p))
        .unwrap_or_default();
    let value = |name: &str| {
        config.lines().find_map(|line| {
            let rest = line.trim().strip_prefix(&format!("const {name} = "))?;
            let quote = rest.chars().next()?;
            let inner = rest.strip_prefix(quote)?;
            Some(inner[..inner.find(quote)?].to_string())
        })
    };
    let expected = value("site").map(|site| {
        let base = value("base").unwrap_or_default();
        let base = base.trim_matches('/');
        let site = site.trim_end_matches('/');
        if base.is_empty() {
            format!("{site}/")
        } else {
            format!("{site}/{base}/")
        }
    });
    assert_eq!(
        hotl_tui::view::DOCS_URL.map(str::to_string),
        expected,
        "DOCS_URL in crates/hotl-tui/src/view.rs must match site and base in site/astro.config.*"
    );
}

#[test]
fn retired_claims_stay_out() {
    let mut problems = Vec::new();
    for (finding, page, phrase) in RETIRED_CLAIMS {
        let text = read(&docs_dir().join(page));
        for (n, line) in text.lines().enumerate() {
            if line.contains(phrase) {
                problems.push(format!(
                    "site/src/content/docs/{page}:{}: `{phrase}` was found wrong ({finding} \
                     in plan 0100) and must not come back; say what the code does instead",
                    n + 1
                ));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
