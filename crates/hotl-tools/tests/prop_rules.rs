#![allow(clippy::unwrap_used)]

use hotl_tools::rules::{argv, CallFacts, PermissionMode, Rules, Verdict};
use hotl_tools::ProtectedClass;
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use serde_json::json;

const DENY: &str = "[[deny]]\ntool = \"bash\"\nprefix = \"curl \"\n\n\
[[deny]]\ntool = \"bash\"\nprefix = \"git push\"\n\n\
[[deny]]\ntool = \"read\"\npath_prefix = \".env\"\n\n\
[[deny]]\ntool = \"web_fetch\"\nfield = \"url\"\nprefix = \"http://169.254.\"\n";

const ALLOW: &str = "[[allow]]\ntool = \"bash\"\nprefix = \"cargo \"\n\
args_must_not_contain = [\"--config\"]\n\n\
[[allow]]\ntool = \"read\"\npath_prefix = \"src/\"\n";

fn rules() -> Rules {
    let (rules, why) = Rules::from_sections(Some(ALLOW), Some(DENY)).unwrap();
    assert_eq!(why, None);
    rules
}

const MODES: [PermissionMode; 3] = [
    PermissionMode::Ask,
    PermissionMode::Bypass,
    PermissionMode::DontAsk,
];

const PROTECTED: [Option<ProtectedClass>; 3] = [
    None,
    Some(ProtectedClass::OutsideWrite),
    Some(ProtectedClass::TrustFirstUse),
];

fn facts(bits: u8, protected: Option<ProtectedClass>) -> CallFacts {
    CallFacts {
        sandbox_enforced: bits & 1 != 0,
        container_sandbox: bits & 2 != 0,
        protected,
        read_only: bits & 4 != 0,
        edits_files: bits & 8 != 0,
    }
}

fn any_command() -> impl Strategy<Value = String> {
    prop_oneof![
        any::<String>(),
        "[ a-zA-Z0-9'\"\\\\;&|<>(){}$`=\n\r\t./:~*?!#-]{0,60}",
        "[ cCuUrRlLgGiItTpPsShH'\";&|=-]{0,40}",
        "[ a-z'\"é漢🦀\u{202e}\u{0}\u{a0}\u{3000};|&=-]{0,40}",
        (
            "(sh|bash|env|sudo|xargs|nohup) ",
            "(-c )?",
            "['\"]{0,3}",
            "[a-z ;&|'\"$`]{0,30}"
        )
            .prop_map(|(a, b, c, d)| format!("{a}{b}{c}{d}")),
    ]
}

#[derive(Debug, Clone)]
enum Layer {
    Env {
        name: String,
        value: String,
    },
    Shell(&'static str),
    Wrapper(&'static str),
    After {
        before: &'static str,
        op: &'static str,
    },
    Redirect(&'static str),
    Around(&'static str, &'static str),
}

fn layer() -> impl Strategy<Value = Layer> {
    prop_oneof![
        ("[A-Z_][A-Z0-9_]{0,6}", "[a-z0-9./:]{0,6}")
            .prop_map(|(name, value)| Layer::Env { name, value }),
        prop::sample::select(vec![
            "sh",
            "bash",
            "zsh",
            "dash",
            "/bin/sh",
            "/usr/bin/bash"
        ])
        .prop_map(Layer::Shell),
        prop::sample::select(vec![
            "sudo",
            "nice",
            "nice -n 5",
            "nohup",
            "time",
            "exec",
            "timeout 5",
            "env",
            "builtin",
            "ionice -c 3",
        ])
        .prop_map(Layer::Wrapper),
        (
            prop::sample::select(vec!["true", "echo hi", "ls -la", "cargo test", "printf ok"]),
            prop::sample::select(vec![";", "&&", "|", " ; ", " && ", " | "]),
        )
            .prop_map(|(before, op)| Layer::After { before, op }),
        prop::sample::select(vec![
            ">/dev/null ",
            "> /dev/null ",
            "2>&1 ",
            "2>/dev/null >/dev/null ",
            "</dev/null ",
            "&>/dev/null ",
            ">>/tmp/log ",
            ">\"/tmp/a b\" ",
            ">\";\" ",
            ">'a|b' ",
            "X=\";\" ",
            "X='a&b' ",
            ": # '\n",
            "cat <<EOF\nit's\nEOF\n",
        ])
        .prop_map(Layer::Redirect),
        prop::sample::select(vec![
            (": # '\nY=a\u{a0}# ; X=\";\" ", ""),
            (": # '\nY=a\r# ; X=\";\" ", ""),
            (": # '\nY=a\u{b}# ; X=\";\" ", ""),
            (": # '\ncat <<E\u{a0}F\nE\u{a0}F\nX=\";\" ", "\nE"),
            (": # '\ncat <<<EOF\nX=\";\" ", "\nEOF"),
            ("cat <<\"E O\"\n\"\nE O\nX=';' ", "\nE"),
            ("cat <<\"A;B\"\n\"\nA;B\nX=';' ", "\nA"),
            (": # '\ncat <<E\\\nF\nEF\nX=';' ", "\nE"),
            (": # '\n((a=1<<b))\nX=\";\" ", "\nb"),
            ("cat <<EOF\n'\nE\\\nOF\nX=\";\" ", "\nEOF"),
            (": \\\n# '\nX=\";\" ", "\n: \\\n# '"),
            ("cat <<\"E\\\\F\"\n'\nE\\F\nX=\";\" ", "\nE\\\\F"),
            ("cat <<A <<\"B\\\\C\"\n'\nA\n'\nB\\C\nX=\";\" ", "\nB\\\\C"),
            ("cat <<\"E\\\"F\"\n'\nE\"F\nX=\";\" ", "\nE\\\"F"),
            ("cat <<\"E\\$F\"\n'\nE$F\nX=\";\" ", "\nE\\$F"),
            ("cat <<\"E\\`F\"\n'\nE`F\nX=\";\" ", "\nE\\`F"),
            ("cat <<\"E\\F\"\n'\nE\\F\nX=\";\" ", "\nEF"),
            ("cat <<E\\\\F\n'\nE\\F\nX=\";\" ", "\nE\\\\F"),
            ("cat <<'E\\F'\n'\nE\\F\nX=\";\" ", "\nE"),
        ])
        .prop_map(|(before, after)| Layer::Around(before, after)),
    ]
}

fn word() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9./:=_-]{1,12}"
}

fn denied_core() -> impl Strategy<Value = String> {
    let args = || prop::collection::vec(word(), 0..4);
    prop_oneof![
        (
            prop::sample::select(vec!["curl", "/usr/bin/curl", "CURL", "./curl"]),
            args()
        )
            .prop_map(|(name, args)| {
                let mut parts = vec![name.to_string()];
                parts.extend(args);
                parts.join(" ")
            }),
        (
            prop::sample::select(vec!["git", "/usr/bin/git"]),
            prop::sample::select(vec![vec![], vec!["-c", "core.pager=x"], vec!["-C", "repo"]]),
            args()
        )
            .prop_map(|(name, before, after)| {
                let mut parts = vec![name.to_string()];
                parts.extend(before.into_iter().map(str::to_string));
                parts.push("push".to_string());
                parts.extend(after);
                parts.join(" ")
            }),
    ]
}

fn wrap(core: &str, layers: &[Layer]) -> String {
    let mut cmd = core.to_string();
    let mut wrapped = false;
    for layer in layers {
        cmd = match layer {
            Layer::Env { name, value } => format!("{name}={value} {cmd}"),
            Layer::Shell(sh) if !wrapped => {
                let quote = if cmd.contains('\'') { '"' } else { '\'' };
                if cmd.contains(quote) {
                    continue;
                }
                wrapped = true;
                format!("{sh} -c {quote}{cmd}{quote}")
            }
            Layer::Shell(_) => continue,
            Layer::Wrapper(w) => format!("{w} {cmd}"),
            Layer::After { before, op } => format!("{before}{op}{cmd}"),
            Layer::Redirect(r) => format!("{r}{cmd}"),
            Layer::Around(before, after) => format!("{before}{cmd}{after}"),
        };
    }
    cmd
}

fn respell(word: &str, how: u8) -> String {
    match how % 5 {
        0 => word.to_string(),
        1 => format!("'{word}'"),
        2 => format!("\"{word}\""),
        3 => {
            let mut chars = word.chars();
            let first = chars.next().map(String::from).unwrap_or_default();
            format!("{first}\\{}", chars.as_str())
        }
        _ => {
            let at = word.len() / 2;
            format!("{}''{}", &word[..at], &word[at..])
        }
    }
}

fn respell_first(core: &str, how: u8) -> String {
    match core.split_once(' ') {
        Some((first, rest)) => format!("{} {rest}", respell(first, how)),
        None => respell(core, how),
    }
}

fn is_deny(verdict: &Verdict) -> bool {
    matches!(verdict, Verdict::Deny { .. })
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/prop_rules.txt"))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn matching_never_panics_on_any_command(cmd in any_command(), bits in 0u8..16) {
        let rules = rules();
        let _ = argv(&cmd);
        let inputs = [
            ("bash", json!({"command": cmd})),
            ("read", json!({"path": cmd})),
            ("write", json!({"path": cmd, "content": cmd})),
            ("web_fetch", json!({"url": cmd})),
            ("bash", json!({"command": [cmd]})),
            ("bash", json!({})),
        ];
        for (tool, input) in &inputs {
            let _ = rules.denied(tool, input);
            for mode in MODES {
                for plan in [false, true] {
                    for protected in PROTECTED {
                        let _ = rules.evaluate(mode, plan, tool, input, facts(bits, protected));
                    }
                }
            }
        }
    }

    #[test]
    fn a_denied_command_stays_denied_when_wrapped(
        core in denied_core(),
        layers in prop::collection::vec(layer(), 0..5),
        how in 0u8..5,
        bits in 0u8..16,
    ) {
        let rules = rules();
        let bare = json!({"command": core});
        prop_assert!(rules.denied("bash", &bare).is_some(), "the bare command `{}` is not denied", core);
        let respelled = respell_first(&core, how);
        prop_assert!(
            rules.denied("bash", &json!({"command": respelled})).is_some(),
            "`{}` is `{}` respelled, but it is not denied",
            respelled,
            core
        );
        let cmd = wrap(&respelled, &layers);
        let input = json!({"command": cmd});
        prop_assert!(
            rules.denied("bash", &input).is_some(),
            "`{}` runs `{}`, which a deny rule refuses, but the wrapped form is not denied",
            cmd,
            core
        );
        for mode in MODES {
            for plan in [false, true] {
                let verdict = rules.evaluate(mode, plan, "bash", &input, facts(bits, None));
                prop_assert!(is_deny(&verdict), "`{}` got {:?} under {:?}", cmd, verdict, mode);
            }
        }
    }
}
