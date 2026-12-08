use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const ALLOWED: &[(&str, usize)] = &[
    ("crates/hotl-engine/src/actor/mod.rs", 1),
    ("crates/hotl-engine/src/plan_state.rs", 5),
    ("crates/hotl-mcp/src/client.rs", 1),
    ("crates/hotl-mcp/src/config.rs", 1),
    ("crates/hotl-mcp/src/trust.rs", 5),
    ("crates/hotl-retrieval/src/session_log.rs", 2),
    ("crates/hotl-tools/src/agents.rs", 2),
    ("crates/hotl-tools/src/builtins.rs", 26),
    ("crates/hotl-tools/src/formatters.rs", 2),
    ("crates/hotl-tools/src/fsguard.rs", 1),
    ("crates/hotl-tools/src/jobs.rs", 3),
    ("crates/hotl-tools/src/minified.rs", 1),
    ("crates/hotl-tools/src/plugins.rs", 5),
    ("crates/hotl-tools/src/report_tool.rs", 1),
    ("crates/hotl-tools/src/sandbox.rs", 23),
    ("crates/hotl-tools/src/skills.rs", 5),
    ("crates/hotl-tools/src/user_shell.rs", 1),
    ("crates/hotl/src/agent/headless/mod.rs", 1),
    ("crates/hotl/src/agent/headless/surface.rs", 1),
    ("crates/hotl/src/agent/rules_load.rs", 3),
    ("crates/hotl/src/agent/scaffold.rs", 4),
    ("crates/hotl/src/agent/session/context.rs", 1),
    ("crates/hotl/src/agent/session/lineage.rs", 1),
    ("crates/hotl/src/tui.rs", 7),
    ("crates/hotl/src/workflow.rs", 4),
];

const CRATES: &[&str] = &[
    "crates/hotl-engine/src",
    "crates/hotl-tools/src",
    "crates/hotl-mcp/src",
    "crates/hotl-retrieval/src",
    "crates/hotl/src/agent",
];

const FILES: &[&str] = &[
    "crates/hotl/src/tui.rs",
    "crates/hotl/src/spawn.rs",
    "crates/hotl/src/workflow.rs",
    "crates/hotl/src/acp/mod.rs",
];

const PATTERNS: &[&str] = &["std::fs::", "Command::new", "atomic_write("];

fn workspace_root() -> PathBuf {
    PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets it")).join("../..")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .map(|e| e.expect("a directory entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn blank_strings_and_comments(src: &str) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let blank = |c: char| if c == '\n' { '\n' } else { ' ' };
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                out.push(' ');
                i += 1;
            }
            continue;
        }
        if c == '/' && next == Some('*') {
            let mut depth = 0;
            while i < chars.len() {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    out.push(' ');
                    out.push(' ');
                    i += 2;
                    continue;
                }
                if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    out.push(' ');
                    out.push(' ');
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                    continue;
                }
                out.push(blank(chars[i]));
                i += 1;
            }
            continue;
        }
        let prev_ident = i > 0 && ident(chars[i - 1]);
        let raw_start = if !prev_ident && c == 'r' {
            Some(i + 1)
        } else if !prev_ident && c == 'b' && next == Some('r') {
            Some(i + 2)
        } else {
            None
        };
        if let Some(mut j) = raw_start {
            let mut hashes = 0;
            while chars.get(j) == Some(&'#') {
                hashes += 1;
                j += 1;
            }
            if chars.get(j) == Some(&'"') {
                while i <= j {
                    out.push(' ');
                    i += 1;
                }
                loop {
                    if i >= chars.len() {
                        break;
                    }
                    if chars[i] == '"' && (1..=hashes).all(|k| chars.get(i + k) == Some(&'#')) {
                        out.extend(std::iter::repeat_n(' ', hashes + 1));
                        i += hashes + 1;
                        break;
                    }
                    out.push(blank(chars[i]));
                    i += 1;
                }
                continue;
            }
        }
        if c == '"' {
            out.push(' ');
            i += 1;
            while i < chars.len() && chars[i] != '"' {
                if chars[i] == '\\' {
                    out.push(' ');
                    i += 1;
                    if i < chars.len() {
                        out.push(blank(chars[i]));
                        i += 1;
                    }
                    continue;
                }
                out.push(blank(chars[i]));
                i += 1;
            }
            out.push(' ');
            i += 1;
            continue;
        }
        if c == '\'' {
            if next == Some('\\') {
                out.push(' ');
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    if chars[i] == '\\' {
                        out.push(' ');
                        i += 1;
                    }
                    out.push(' ');
                    i += 1;
                }
                out.push(' ');
                i += 1;
                continue;
            }
            if chars.get(i + 2) == Some(&'\'') {
                out.extend([' ', ' ', ' ']);
                i += 3;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out.into_iter().collect()
}

fn test_only_cfg(attr: &str) -> bool {
    let attr: String = attr.chars().filter(|c| !c.is_whitespace()).collect();
    if attr == "cfg(test)" {
        return true;
    }
    attr.strip_prefix("cfg(all(")
        .is_some_and(|args| args.split([',', ')', '(']).any(|token| token == "test"))
}

fn bracket_end(code: &[u8], open: usize) -> usize {
    let mut depth = 0;
    for (k, b) in code.iter().enumerate().skip(open) {
        match b {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return k + 1;
                }
            }
            _ => {}
        }
    }
    code.len()
}

fn item_end(code: &[u8], mut at: usize) -> usize {
    loop {
        while at < code.len() && code[at].is_ascii_whitespace() {
            at += 1;
        }
        if code[at..].starts_with(b"#[") {
            at = bracket_end(code, at + 1);
        } else {
            break;
        }
    }
    let mut parens = 0i32;
    while at < code.len() {
        match code[at] {
            b'(' | b'[' => parens += 1,
            b')' | b']' => parens -= 1,
            b';' | b',' if parens == 0 => return at + 1,
            b'{' if parens == 0 => {
                let mut braces = 0;
                while at < code.len() {
                    match code[at] {
                        b'{' => braces += 1,
                        b'}' => {
                            braces -= 1;
                            if braces == 0 {
                                return at + 1;
                            }
                        }
                        _ => {}
                    }
                    at += 1;
                }
                return code.len();
            }
            _ => {}
        }
        at += 1;
    }
    code.len()
}

fn test_only_module(item: &str) -> Option<String> {
    let item = item.trim().strip_suffix(';')?;
    let words: Vec<&str> = item.split_whitespace().collect();
    match words.as_slice() {
        [.., "mod", name] => Some((*name).to_string()),
        _ => None,
    }
}

fn non_test_code(src: &str) -> (String, Vec<String>) {
    let mut code = blank_strings_and_comments(src).into_bytes();
    let mut modules = Vec::new();
    let mut at = 0;
    while let Some(found) = find(&code[at..], b"#[cfg(") {
        let start = at + found;
        let attr_end = bracket_end(&code, start + 1);
        let attr = String::from_utf8_lossy(&code[start + 2..attr_end - 1]).into_owned();
        if !test_only_cfg(&attr) {
            at = attr_end;
            continue;
        }
        let end = item_end(&code, attr_end);
        let item = String::from_utf8_lossy(&code[attr_end..end]).into_owned();
        if let Some(name) = test_only_module(&item) {
            modules.push(name);
        }
        for b in &mut code[start..end] {
            if *b != b'\n' {
                *b = b' ';
            }
        }
        at = end;
    }
    (String::from_utf8_lossy(&code).into_owned(), modules)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn count(code: &str) -> usize {
    PATTERNS.iter().map(|p| code.matches(p).count()).sum()
}

fn child_dir(file: &Path) -> PathBuf {
    let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let dir = file.parent().expect("a file has a folder");
    if matches!(stem, "lib" | "main" | "mod") {
        dir.to_path_buf()
    } else {
        dir.join(stem)
    }
}

fn measured(root: &Path) -> BTreeMap<String, usize> {
    let mut files = Vec::new();
    for dir in CRATES {
        rust_files(&root.join(dir), &mut files);
    }
    files.extend(FILES.iter().map(|f| root.join(f)));
    let mut test_only = Vec::new();
    let mut counts = BTreeMap::new();
    let mut scanned = Vec::new();
    for file in &files {
        let src = std::fs::read_to_string(file)
            .unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
        let (code, modules) = non_test_code(&src);
        let dir = child_dir(file);
        test_only.extend(modules.into_iter().map(|m| dir.join(format!("{m}.rs"))));
        scanned.push((file.clone(), count(&code)));
    }
    for (file, n) in scanned {
        if n == 0 || test_only.contains(&file) {
            continue;
        }
        let name = file
            .strip_prefix(root)
            .expect("scanned files sit under the root")
            .to_string_lossy()
            .replace('\\', "/");
        counts.insert(name, n);
    }
    counts
}

#[test]
fn counts_match_the_list() {
    let root = workspace_root();
    let found = measured(&root);
    let allowed: BTreeMap<String, usize> = ALLOWED
        .iter()
        .map(|(f, n)| ((*f).to_string(), *n))
        .collect();
    let mut problems = Vec::new();
    for file in found
        .keys()
        .chain(allowed.keys())
        .collect::<std::collections::BTreeSet<_>>()
    {
        let n = found.get(file).copied().unwrap_or(0);
        let m = allowed.get(file).copied().unwrap_or(0);
        if n > m {
            problems.push(format!(
                "{file}: {n} blocking calls, the list allows {m}. Move the new one to \
                 spawn_blocking, or raise the number in blocking_guard.rs and say why in the commit."
            ));
        } else if n < m {
            problems.push(format!(
                "{file}: {n} blocking calls, the list allows {m}. Lower the number in \
                 blocking_guard.rs to {n} so the room cannot be used again."
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn test_code_and_text_are_not_counted() {
    let src = r##"
fn real() { std::fs::read("a"); let s = "std::fs::write"; }
// std::fs::remove_file
/* Command::new */
const RAW: &str = r#"Command::new("x")"#;
const C: char = '{';
#[cfg(test)]
mod tests { fn t() { std::fs::read("b"); Command::new("git"); } }
#[cfg(all(test, unix))]
fn helper() { std::fs::read("c"); }
#[cfg(any(unix, test))]
fn shared() { Command::new("git"); }
#[cfg(test)]
mod support;
"##;
    let (code, modules) = non_test_code(src);
    assert_eq!(count(&code), 2);
    assert_eq!(modules, vec!["support".to_string()]);
}
