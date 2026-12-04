#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use hotl_minify::{literal_ranges, minify, parses_clean, Lang, Minified};

fn rust_files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.file_name().is_some_and(|n| n == "target") {
            continue;
        }
        if path.is_dir() {
            rust_files_under(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn own_sources() -> Vec<(PathBuf, String)> {
    let manifest = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"),
    );
    let crates = manifest.parent().map(Path::to_path_buf);
    let siblings_present = crates.as_ref().is_some_and(|c| {
        std::fs::read_dir(c).is_ok_and(|rd| {
            rd.flatten()
                .filter(|e| e.path().join("Cargo.toml").is_file())
                .count()
                > 1
        })
    });
    let root = match crates {
        Some(c) if siblings_present => c,
        _ => manifest.join("src"),
    };
    let mut files = Vec::new();
    rust_files_under(&root, &mut files);
    files.sort();
    assert!(!files.is_empty(), "no .rs files found under {root:?}");
    files
        .into_iter()
        .filter_map(|p| std::fs::read_to_string(&p).ok().map(|s| (p, s)))
        .collect()
}

fn for_each_source(check: impl Fn(usize, &Path, &str) + Sync) -> usize {
    let sources = own_sources();
    let count = sources.len();
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(4);
    let check = &check;
    std::thread::scope(|scope| {
        for w in 0..workers {
            let sources = &sources;
            scope.spawn(move || {
                for (i, (path, src)) in sources.iter().enumerate().skip(w).step_by(workers) {
                    check(i, path, src);
                }
            });
        }
    });
    count
}

fn assert_strings_intact(path: &Path, src: &str, m: &Minified) {
    let segments = m.segments();
    for (s, e) in literal_ranges(Lang::Rust, src) {
        let from = segments.partition_point(|seg| seg.src_start + seg.len <= s);
        let touching: Vec<_> = segments[from..]
            .iter()
            .take_while(|seg| seg.src_start < e)
            .collect();
        assert!(
            touching.len() == 1 && touching[0].src_start == s && touching[0].len == e - s,
            "{}: literal {:?} is not one whole segment",
            path.display(),
            &src[s..e]
        );
        let seg = touching[0];
        assert_eq!(&m.text[seg.out_start..seg.out_start + seg.len], &src[s..e]);
    }
}

struct Seeded(u64);

impl Seeded {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn char_floor(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

struct Span {
    view: (usize, usize),
    source: (usize, usize),
}

fn forty_disjoint_spans(seed: u64, view: &Minified) -> Vec<Span> {
    let text = &view.text;
    let mut rng = Seeded(seed);
    let mut picked: Vec<Span> = Vec::new();
    let mut tries = 0;
    while picked.len() < 40 && tries < 2000 && text.len() > 1 {
        tries += 1;
        let start = char_floor(text, rng.below(text.len()));
        let end = char_floor(text, (start + 1 + rng.below(200)).min(text.len()));
        if end <= start || picked.iter().any(|p| start < p.view.1 && p.view.0 < end) {
            continue;
        }
        let Ok(source) = view.project_span(start, end) else {
            continue;
        };
        picked.push(Span {
            view: (start, end),
            source,
        });
    }
    picked.sort_by_key(|s| s.view.0);
    picked
}

fn splice(src: &str, text: &str, spans: &[&Span]) -> String {
    let mut out = String::with_capacity(src.len());
    let mut at = 0;
    for span in spans {
        out.push_str(&src[at..span.source.0]);
        out.push_str(&text[span.view.0..span.view.1]);
        at = span.source.1;
    }
    out.push_str(&src[at..]);
    out
}

fn view_after(src: &str) -> Result<String, String> {
    minify(Lang::Rust, src, true)
        .map(|m| m.text)
        .map_err(|e| e.to_string())
}

fn self_splices_leave_the_view_unchanged(i: usize, path: &Path, src: &str, view: &Minified) {
    let spans = forty_disjoint_spans(0x9E37_79B9_7F4A_7C15 ^ (i as u64 + 1), view);
    let all: Vec<&Span> = spans.iter().collect();
    if view_after(&splice(src, &view.text, &all)).as_deref() == Ok(view.text.as_str()) {
        return;
    }
    for span in &spans {
        let after = view_after(&splice(src, &view.text, &[span]));
        assert!(
            after.as_deref() == Ok(view.text.as_str()),
            "{}: replacing {:?} with itself changed the view ({})",
            path.display(),
            &view.text[span.view.0..span.view.1],
            after.err().unwrap_or_else(|| "the view differs".into())
        );
    }
    panic!(
        "{}: the forty spans together changed the view, though none did alone",
        path.display()
    );
}

#[test]
fn own_rust_sources_keep_strings_whole_reach_a_stable_view_and_survive_self_splices() {
    let unparsed = AtomicUsize::new(0);
    let total = for_each_source(|i, path, src| {
        if !parses_clean(Lang::Rust, src) {
            unparsed.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let once =
            minify(Lang::Rust, src, true).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        assert_strings_intact(path, src, &once);
        let twice = minify(Lang::Rust, &once.text, true)
            .unwrap_or_else(|e| panic!("{}: second pass: {e}", path.display()));
        assert!(
            once.text == twice.text,
            "{}: the second pass changed the view",
            path.display()
        );
        self_splices_leave_the_view_unchanged(i, path, src, &once);
    });
    let unparsed = unparsed.into_inner();
    assert!(
        unparsed * 20 <= total,
        "{unparsed} of {total} .rs files do not parse with the pinned grammar, so this test \
         checks too few of them"
    );
}
