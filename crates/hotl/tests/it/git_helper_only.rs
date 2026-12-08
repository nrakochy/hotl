use std::path::{Path, PathBuf};

const PATTERN: &str = "Command::new(\"git\")";

fn crates_root() -> PathBuf {
    PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets it")).join("..")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|x| x == "rs") {
            out.push(path);
        }
    }
}

fn is_test_attribute(attr: &str) -> bool {
    attr.starts_with("#[cfg(") && attr.contains("test") && !attr.contains("not(test")
}

fn skip_literal(chars: &[char], i: usize) -> usize {
    match chars[i] {
        '"' => {
            let mut j = i + 1;
            while j < chars.len() && chars[j] != '"' {
                if chars[j] == '\\' {
                    j += 1;
                }
                j += 1;
            }
            j + 1
        }
        'r' if chars.get(i + 1).is_some_and(|c| *c == '"' || *c == '#') => {
            let mut j = i + 1;
            let mut hashes = 0;
            while chars.get(j) == Some(&'#') {
                hashes += 1;
                j += 1;
            }
            if chars.get(j) != Some(&'"') {
                return i + 1;
            }
            j += 1;
            while j < chars.len() {
                if chars[j] == '"' && (1..=hashes).all(|k| chars.get(j + k) == Some(&'#')) {
                    return j + 1 + hashes;
                }
                j += 1;
            }
            j
        }
        '\'' if chars.get(i + 1) == Some(&'\\') => {
            let mut j = i + 2;
            while j < chars.len() && chars[j] != '\'' {
                j += 1;
            }
            j + 1
        }
        '\'' if chars.get(i + 2) == Some(&'\'') => i + 3,
        _ => i + 1,
    }
}

fn end_of_item(chars: &[char], from: usize) -> usize {
    let mut i = from;
    while i < chars.len() {
        match chars[i] {
            ';' => return i + 1,
            '{' => break,
            '"' | '\'' | 'r' => i = skip_literal(chars, i),
            _ => i += 1,
        }
    }
    let mut depth = 0usize;
    while i < chars.len() {
        match chars[i] {
            '{' => {
                depth += 1;
                i += 1;
            }
            '}' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return i;
                }
            }
            '"' | '\'' | 'r' => i = skip_literal(chars, i),
            _ => i += 1,
        }
    }
    i
}

fn without_test_items(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut kept = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '#' && chars.get(i + 1) == Some(&'[') {
            let close = (i..chars.len())
                .find(|&j| chars[j] == ']')
                .unwrap_or(chars.len());
            let attr: String = chars[i..=close.min(chars.len() - 1)].iter().collect();
            if is_test_attribute(&attr) {
                i = end_of_item(&chars, close + 1);
                continue;
            }
        }
        kept.push(chars[i]);
        i += 1;
    }
    kept
}

#[test]
fn the_scan_drops_test_items_and_keeps_the_rest() {
    let text = "fn a() { std::process::Command::new(\"git\"); }\n\
                #[cfg(test)]\nmod tests { fn b() { let s = \"}\"; let c = '{'; Command::new(\"git\"); } }\n\
                #[cfg(all(test, unix))]\nfn c() { Command::new(\"git\"); }\n\
                fn d() { Command::new(\"git\"); }\n";
    let kept = without_test_items(text);
    assert_eq!(kept.matches(PATTERN).count(), 2, "{kept}");
    assert!(kept.contains("fn d()"));
    assert!(!kept.contains("fn b()"));
}

fn test_only_modules(file: &Path) -> Vec<PathBuf> {
    let text = std::fs::read_to_string(file).unwrap();
    let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let folder = file.parent().expect("a file has a folder");
    let dir = if matches!(stem, "lib" | "main" | "mod") {
        folder.to_path_buf()
    } else {
        folder.join(stem)
    };
    text.split("#[cfg(test)]")
        .skip(1)
        .filter_map(|rest| {
            let name = rest.trim_start().strip_prefix("mod ")?.split(';').next()?;
            let name = name.trim();
            name.chars()
                .all(|c| c.is_alphanumeric() || c == '_')
                .then(|| dir.join(format!("{name}.rs")))
        })
        .collect()
}

#[test]
fn a_test_only_module_file_is_not_scanned() {
    let dir = std::env::temp_dir().join(format!("git-helper-only-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("mod.rs");
    std::fs::write(&file, "#[cfg(test)]\nmod tests;\nmod real;\n").unwrap();
    let found = test_only_modules(&file);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(found, vec![dir.join("tests.rs")]);
}

#[test]
fn no_crate_starts_git_except_through_the_helper() {
    let root = crates_root();
    let helper = root.join("hotl-platform").join("src").join("git.rs");
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&root).unwrap().flatten() {
        let src = entry.path().join("src");
        if src.is_dir() {
            rust_files(&src, &mut files);
        }
    }
    assert!(
        files.contains(&helper),
        "the helper was not found under {root:?}"
    );
    let helper_text = std::fs::read_to_string(&helper).unwrap();
    assert!(without_test_items(&helper_text).contains(PATTERN));
    let test_only: Vec<PathBuf> = files.iter().flat_map(|f| test_only_modules(f)).collect();
    let offenders: Vec<String> = files
        .iter()
        .filter(|f| **f != helper && !test_only.contains(f))
        .filter(|f| without_test_items(&std::fs::read_to_string(f).unwrap()).contains(PATTERN))
        .map(|f| f.display().to_string())
        .collect();
    assert!(
        offenders.is_empty(),
        "these files start git without hotl_platform::git::command or local_command: {offenders:?}"
    );
}
