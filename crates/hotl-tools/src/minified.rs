//! The guarded-IO glue for `read --minified` / `edit --minified`.
//!
//! `hotl-minify` is pure text-in/text-out and cannot open a file (D-B2). This
//! module opens through `fsguard`, hands the bytes over, and writes back through
//! the same plumbing the plain `edit` uses.
//!
//! The config lives here rather than in `hotl-minify` because it survives the
//! `minify` feature being off: the flag governs the *parsing stack*, not whether
//! the harness can read a `[minify]` section.

#[derive(Debug, Clone, serde::Deserialize)]
pub struct MinifyConfig {
    #[serde(default)]
    pub enable: bool,
    /// Comments are meaning; stripping them is the lossy mode, so keeping is the
    /// default. This inverts vix's choice deliberately (D-B6).
    #[serde(default = "yes")]
    pub keep_comments: bool,
    #[serde(default)]
    pub prompt: bool,
    #[serde(skip)]
    pub line_numbers: crate::LineNumbers,
}

fn yes() -> bool {
    true
}

const PROMPT_LINE: &str = "When you need the whole of a source file longer than about 100 lines \
(.rs, .go, .py, .js, .ts, .tsx), read it with `minified: true` and edit it with \
`minified: true` using text copied from that view. For part of a file, use a plain read with \
`offset`/`limit`.";

pub fn minify_prompt_line(cfg: &MinifyConfig) -> Option<&'static str> {
    (available() && cfg.enable && cfg.prompt).then_some(PROMPT_LINE)
}

impl Default for MinifyConfig {
    fn default() -> Self {
        toml::from_str("").expect("an empty table is all-defaults")
    }
}

/// The whole feature, when the parsing stack is compiled out (Decision D1).
/// Kept as a module rather than scattered `cfg`s so the on and off shapes of the
/// API sit side by side.
#[cfg(not(feature = "minify"))]
mod disabled {
    use super::MinifyConfig;
    use crate::ToolOutcome;
    use serde_json::Value;
    use std::path::Path;

    fn refuse(verb: &str) -> ToolOutcome {
        ToolOutcome::err(format!(
            "this build has no minify support, so `minified: true` cannot be honored. \
             Re-issue the {verb} without `minified`."
        ))
    }

    pub(crate) async fn read_minified_in(
        _root: &Path,
        _input: &Value,
        _cfg: &MinifyConfig,
        _cancel: &tokio_util::sync::CancellationToken,
    ) -> crate::builtins::ToolResult {
        Err(refuse("read"))
    }

    pub(crate) async fn edit_minified_with(
        _root: &Path,
        _extras: crate::builtins::GrantedExtras,
        _input: &Value,
        _cfg: &MinifyConfig,
        _cancel: &tokio_util::sync::CancellationToken,
    ) -> crate::builtins::EditResult {
        Err(refuse("edit"))
    }

    /// Whether the schema advertises the `minified` arg. Never advertise what
    /// the build cannot do.
    pub(crate) fn available() -> bool {
        false
    }
}

#[cfg(not(feature = "minify"))]
pub(crate) use disabled::{available, edit_minified_with, read_minified_in};

#[cfg(feature = "minify")]
mod enabled {
    use super::MinifyConfig;
    use crate::builtins::{self, EditResult, Edited, GrantedExtras, ToolResult};
    use crate::ToolOutcome;
    use hotl_minify::{language_for_path, minify, Lang};
    use serde_json::Value;
    use std::io::Read;
    use std::path::Path;
    use tokio_util::sync::CancellationToken;

    pub(crate) fn available() -> bool {
        true
    }

    pub(crate) const MINIFY_MAX_SOURCE_BYTES: usize = 1024 * 1024;

    /// A minified read serves the whole file or none of it.
    ///
    /// Whole-file-only is a correctness decision, not a simplification (D-B4):
    /// `offset`/`limit` are *raw-file line numbers*, and the minified view has no
    /// lines the model can count, so paging in that coordinate system would be
    /// asking the model to name positions it cannot see.
    pub(crate) async fn read_minified_in(
        root: &Path,
        input: &Value,
        cfg: &MinifyConfig,
        cancel: &CancellationToken,
    ) -> ToolResult {
        let path = builtins::str_arg(input, "path")?;
        if input.get("offset").is_some() || input.get("limit").is_some() {
            return Err(ToolOutcome::err(
                "minified reads return the whole file, so `offset`/`limit` do not apply \
                 (the view has no line numbers to page by). For paged access use a plain read \
                 (omit `minified`) with offset/limit.",
            ));
        }
        let lang = match gate(path, cfg) {
            Ok(lang) => lang,
            Err(reason) => return plain_with_note(root, path, input, &reason, cfg, cancel).await,
        };
        let loaded = {
            let (root, path, cfg) = (root.to_path_buf(), path.to_string(), cfg.clone());
            builtins::disk_job(
                "read",
                &path.clone(),
                cancel,
                builtins::DISK_WAIT,
                move || load_view(&root, &path, lang, &cfg),
            )
            .await?
        };
        match loaded {
            Loaded::View(body) => Ok(ToolOutcome::ok(body)),
            Loaded::Binary => builtins::read_in(root, input, cfg.line_numbers, cancel).await,
            Loaded::Plain(reason) => plain_with_note(root, path, input, &reason, cfg, cancel).await,
        }
    }

    enum Loaded {
        View(String),
        Binary,
        Plain(String),
    }

    fn load_view(
        root: &Path,
        path: &str,
        lang: Lang,
        cfg: &MinifyConfig,
    ) -> Result<Loaded, ToolOutcome> {
        let mut file = builtins::open_for_read(root, path)?;
        if let Some(reason) = over_the_size_limit(&file) {
            return Ok(Loaded::Plain(reason));
        }
        let source = read_capped(&mut file).map_err(|e| {
            ToolOutcome::err(format!(
                "Could not read `{path}` as text: {e}. Use a plain read, or `bash` for binary \
                 files."
            ))
        })?;
        let Some(source) = source else {
            return Ok(Loaded::Plain(ran_past_the_limit()));
        };
        if source.as_bytes()[..source.len().min(builtins::READ_BINARY_SNIFF)].contains(&0) {
            return Ok(Loaded::Binary);
        }
        Ok(match minified_view(path, lang, &source, cfg) {
            Ok(body) => Loaded::View(body),
            // Every failure degrades to the plain view rather than to nothing:
            // an imperfect minifier costs savings, never access.
            Err(reason) => Loaded::Plain(reason),
        })
    }

    fn read_capped(reader: impl Read) -> std::io::Result<Option<String>> {
        let mut bytes = Vec::new();
        reader
            .take(MINIFY_MAX_SOURCE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MINIFY_MAX_SOURCE_BYTES {
            return Ok(None);
        }
        String::from_utf8(bytes).map(Some).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "stream did not contain valid UTF-8",
            )
        })
    }

    fn ran_past_the_limit() -> String {
        format!("the file is over the {MINIFY_MAX_SOURCE_BYTES} byte limit for a minified read")
    }

    fn over_the_size_limit(file: &std::fs::File) -> Option<String> {
        let size = file.metadata().ok()?.len();
        (size > MINIFY_MAX_SOURCE_BYTES as u64).then(|| {
            format!(
                "the file is {size} bytes, over the {MINIFY_MAX_SOURCE_BYTES} byte limit for a \
                 minified read"
            )
        })
    }

    fn minified_view(
        path: &str,
        lang: Lang,
        source: &str,
        cfg: &MinifyConfig,
    ) -> Result<String, String> {
        let m = minify(lang, source, cfg.keep_comments).map_err(|e| e.to_string())?;
        if m.text.len() > builtins::READ_MAX_BYTES {
            return Err(format!(
                "the minified view is {} bytes, over the {} byte cap; minified reads are \
                 whole-file only",
                m.text.len(),
                builtins::READ_MAX_BYTES
            ));
        }
        let comments = if cfg.keep_comments {
            "kept"
        } else {
            "stripped"
        };
        Ok(format!(
            "[minified view of {path}: formatting whitespace removed, comments {comments}; no \
             line numbers — edit with minified:true, or use a plain read for offset/limit]\n{}",
            m.text
        ))
    }

    /// Why this file cannot be minified, phrased for the trailer.
    fn gate(path: &str, cfg: &MinifyConfig) -> Result<Lang, String> {
        if !cfg.enable {
            return Err("minified reads are disabled by config ([minify] enable = false)".into());
        }
        language_for_path(path).ok_or_else(|| {
            "no grammar for this file type (supported: .rs, .go, .py, .js/.mjs/.cjs/.jsx, \
             .ts/.mts/.cts, .tsx)"
                .into()
        })
    }

    /// The raw fallback: the plain view plus a note naming the reason, so a
    /// silent degradation is still a visible one.
    async fn plain_with_note(
        root: &Path,
        path: &str,
        input: &Value,
        reason: &str,
        cfg: &MinifyConfig,
        cancel: &CancellationToken,
    ) -> ToolResult {
        let mut out = builtins::read_in(root, input, cfg.line_numbers, cancel).await?;
        out.content.push_str(&format!(
            "\n[minified unavailable for `{path}`: {reason}; served the plain view]"
        ));
        Ok(out)
    }

    /// Edit through the minified view: match in the minified domain, project the
    /// match back to source bytes, splice into the **raw** file.
    ///
    /// The disk file keeps its comments, indentation and formatting — it is never
    /// written in minified form. What makes that safe is the position map's
    /// invariant: a segment's minified bytes are a verbatim copy of its source
    /// bytes, so the projection is arithmetic rather than a guess.
    ///
    /// Matching is exact-only (D-B5). The domain is already whitespace-normalized,
    /// so the plain matcher's tolerant levels have nothing left to tolerate and
    /// would only blur uniqueness — a tolerant match across two near-identical
    /// functions is precisely the false positive the exact rule prevents.
    #[cfg(test)]
    pub(crate) async fn edit_minified_in(
        root: &Path,
        extras: GrantedExtras,
        input: &Value,
        cfg: &MinifyConfig,
    ) -> EditResult {
        edit_minified_with(root, extras, input, cfg, &CancellationToken::new()).await
    }

    pub(crate) async fn edit_minified_with(
        root: &Path,
        extras: GrantedExtras,
        input: &Value,
        cfg: &MinifyConfig,
        cancel: &CancellationToken,
    ) -> EditResult {
        let path = builtins::str_arg(input, "path")?.to_string();
        let (root, input, cfg) = (root.to_path_buf(), input.clone(), cfg.clone());
        builtins::disk_job("write", &path, cancel, builtins::DISK_WAIT, move || {
            edit_minified_now(&root, extras, &input, &cfg)
        })
        .await
    }

    fn edit_minified_now(
        root: &Path,
        extras: GrantedExtras,
        input: &Value,
        cfg: &MinifyConfig,
    ) -> EditResult {
        let path = builtins::str_arg(input, "path")?;
        let old = builtins::str_arg(input, "old_string")?;
        let new = builtins::str_arg(input, "new_string")?;
        if old.is_empty() {
            return Err(ToolOutcome::err(
                "`old_string` is empty. Use `write` to create a file, or provide the exact text \
                 to replace.",
            ));
        }
        let lang = gate(path, cfg).map_err(|reason| {
            ToolOutcome::err(format!(
                "minified edits are not available for `{path}` ({reason}). Use a plain edit \
                 (omit `minified`)."
            ))
        })?;
        // Guard 1, cheapest first — before any IO. In a language whose
        // indentation *is* syntax, a multi-line replacement lands with the
        // model's own indentation at a source column it never saw, and the
        // corruption surfaces on the next read rather than here. vix splices
        // these verbatim and never tests the case.
        if lang == Lang::Python && new.contains('\n') {
            return Err(ToolOutcome::err(format!(
                "multi-line replacements can corrupt python indentation through the minified \
                 view, because `new_string` lands at a source column the minified view does not \
                 show. Use a plain edit (omit `minified`) for this change to `{path}`."
            )));
        }
        let target = builtins::write_target(root, extras, path);
        let mut file = target.open(root, path)?;
        if let Some(reason) = over_the_size_limit(&file) {
            return Err(ToolOutcome::err(format!(
                "minified edits are not available for `{path}` ({reason}). Use a plain edit \
                 (omit `minified`)."
            )));
        }
        let Some(content) = read_capped(&mut file).map_err(|e| builtins::not_read(path, e))? else {
            return Err(ToolOutcome::err(format!(
                "minified edits are not available for `{path}` ({}). Use a plain edit \
                 (omit `minified`).",
                ran_past_the_limit()
            )));
        };
        drop(file);
        let m = minify(lang, &content, cfg.keep_comments).map_err(|e| {
            ToolOutcome::err(format!(
                "`{path}` cannot be served as a minified view ({e}), so a minified edit has \
                 nothing to match against. Use a plain edit (omit `minified`)."
            ))
        })?;
        let (start, end) = locate(&m.text, old, path)?;
        let (src_start, src_end) = m.project_span(start, end).map_err(|_| {
            ToolOutcome::err(format!(
                "the matched text in `{path}` is only formatting the minifier inserted, which \
                 exists nowhere in the file. Include a real token in `old_string`."
            ))
        })?;
        if let Some((c_start, c_end)) = m.hidden_in(src_start, src_end) {
            let shown: String = content[c_start..c_end].chars().take(60).collect();
            return Err(ToolOutcome::err(format!(
                "this edit would also delete a comment the minified view does not show \
                 (`{shown}`). Match fewer tokens so the comment is not between them, or use a \
                 plain edit (omit `minified`)."
            )));
        }
        let given = new;
        let new = drop_invented_edges(&m, start, end, old, new);
        if lang == Lang::Python
            && new.starts_with([' ', '\t'])
            && content[..src_start]
                .rsplit('\n')
                .next()
                .is_some_and(|before| before.trim().is_empty())
        {
            return Err(ToolOutcome::err(format!(
                "`new_string` would change the indentation of a python line, which the minified \
                 view cannot place. Use a plain edit (omit `minified`) for this change to \
                 `{path}`."
            )));
        }
        let crlf;
        let new = if new.contains('\n') && uses_crlf_at(&content, src_start) {
            crlf = new.replace("\r\n", "\n").replace('\n', "\r\n");
            crlf.as_str()
        } else {
            new
        };
        let updated = format!("{}{new}{}", &content[..src_start], &content[src_end..]);
        // Guard 2: prove the result before writing it. `minify` refused a file
        // that did not parse upstream, so "was clean, is not" is the only
        // reachable regression — but the pre-check is kept anyway, so the guard
        // states its own precondition instead of assuming it. vix has no
        // post-splice re-parse at all, which is how a corrupted splice becomes
        // visible only on the *next* read.
        if hotl_minify::parses_clean(lang, &content) && !hotl_minify::parses_clean(lang, &updated) {
            return Err(ToolOutcome::err(format!(
                "this edit would leave `{path}` no longer parsing, so nothing was written. \
                 Re-check `old_string`/`new_string` against a fresh minified read."
            )));
        }
        let view_after = |sep: &str| format!("{}{given}{sep}{}", &m.text[..start], &m.text[end..]);
        let ends_in_line_comment = given
            .rsplit('\n')
            .next()
            .is_some_and(|last| last.contains("//") || last.contains('#'));
        let same = hotl_minify::same_shape(lang, &view_after(""), &updated)
            || (ends_in_line_comment && hotl_minify::same_shape(lang, &view_after("\n"), &updated));
        if !same {
            return Err(ToolOutcome::err(format!(
                "this edit would change the code differently in `{path}` than in the minified \
                 view, because the view shows a `;` or indentation the file does not have at \
                 that spot. Nothing was written. Include the text before and after the change \
                 in `old_string` and `new_string`, or use a plain edit (omit `minified`)."
            )));
        }
        // Same re-read-and-compare-then-write sequence as the plain edit, so
        // both routes inherit one concurrency posture rather than two (D-B10).
        let now = target.read_text(root, path)?;
        if now != content {
            return Err(ToolOutcome::err(format!(
                "`{path}` changed on disk between the match and the write, so the edit was not \
                 applied (nothing was lost). Re-read the file and re-issue the edit against the \
                 current text."
            )));
        }
        target.replace(root, path, updated.as_bytes())?;
        // Same evidence as the plain edit (0032): the source-form splice, so
        // verifying an edit made through the minified view costs no re-read.
        Ok(Edited {
            head: ToolOutcome::ok(format!(
                "Edited {path} (matched in the minified view; `new_string` was written as given)."
            )),
            result_lines: builtins::result_snippet(
                &updated,
                src_start,
                src_start + new.len(),
                cfg.line_numbers,
            ),
        })
    }

    fn uses_crlf_at(content: &str, at: usize) -> bool {
        content[at..]
            .find('\n')
            .map(|i| at + i)
            .or_else(|| content[..at].rfind('\n'))
            .is_some_and(|nl| content[..nl].ends_with('\r'))
    }

    fn drop_invented_edges<'a>(
        m: &hotl_minify::Minified,
        start: usize,
        end: usize,
        old: &str,
        new: &'a str,
    ) -> &'a str {
        let (lead, trail) = m.invented_edges(start, end);
        let blank = |s: &str| s.chars().all(char::is_whitespace);
        let mut new = new;
        if let Some(prefix) = old.get(..lead).filter(|p| blank(p)) {
            new = new.strip_prefix(prefix).unwrap_or(new);
        }
        if let Some(suffix) = old
            .get(old.len().saturating_sub(trail)..)
            .filter(|s| blank(s))
        {
            new = new.strip_suffix(suffix).unwrap_or(new);
        }
        new
    }

    /// The one match level: exact, exactly once. Error wordings mirror the plain
    /// edit's so the model learns one vocabulary.
    fn locate(text: &str, old: &str, path: &str) -> Result<(usize, usize), ToolOutcome> {
        let mut hits = text.match_indices(old);
        let first = hits.next().ok_or_else(|| {
            ToolOutcome::err(format!(
                "`old_string` was not found in the minified view of `{path}`. Minified matching \
                 is exact — read the file with minified:true and copy the text from that view, \
                 not from a plain read."
            ))
        })?;
        if hits.next().is_some() {
            let n = text.matches(old).count();
            return Err(ToolOutcome::err(format!(
                "`old_string` matches {n} places in `{path}`. Add surrounding tokens so it \
                 matches exactly once."
            )));
        }
        Ok((first.0, first.0 + old.len()))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::fsguard;
        use crate::minified::tests::on;
        use crate::testsupport::symlink_or_skip;
        use serde_json::json;

        fn write(root: &Path, rel: &str, body: &str) {
            std::fs::write(root.join(rel), body).unwrap();
        }

        #[hotl_test_macros::test]
        async fn a_minified_read_is_one_header_line_then_the_view_with_no_savings_figure() {
            let (_o, root, _home) = fsguard::tests::fixture();
            let source = "fn add(a: u32, b: u32) -> u32 {\n    a + b\n}\n";
            write(&root, "src/big.rs", source);
            let out = read_minified_in(
                &root,
                &json!({"path": "src/big.rs", "minified": true}),
                &on(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            let view = minify(Lang::Rust, source, true).unwrap().text;
            assert_eq!(
                out.content,
                format!(
                    "[minified view of src/big.rs: formatting whitespace removed, comments kept; \
                     no line numbers — edit with minified:true, or use a plain read for \
                     offset/limit]\n{view}"
                )
            );
            assert!(out.content.starts_with("[minified view of src/"));
            assert!(out.content.ends_with(view.as_str()));
            assert!(!out.content.contains("tokens saved"), "{}", out.content);
            assert!(!out.content.contains("bytes"), "{}", out.content);
            assert!(out.content.contains("fn add"));
            assert!(!out.content.contains("\n    "), "indentation must be gone");
            assert!(
                !out.content.contains("     1\t"),
                "no line-number prefixes: {}",
                out.content
            );
        }

        #[hotl_test_macros::test]
        async fn an_unsupported_extension_falls_back_to_the_plain_read_with_a_note() {
            let (_o, root, _home) = fsguard::tests::fixture();
            write(&root, "notes.md", "# hi\n");
            let out = read_minified_in(
                &root,
                &json!({"path": "notes.md", "minified": true}),
                &on(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            assert!(out.content.contains("     1\t# hi"), "plain cat -n output");
            assert!(
                out.content.contains("[minified unavailable"),
                "the model learns why: {}",
                out.content
            );
        }

        #[hotl_test_macros::test]
        async fn a_file_with_syntax_errors_falls_back_to_the_plain_read() {
            let (_o, root, _home) = fsguard::tests::fixture();
            write(&root, "src/broken.rs", "fn broken( {\n");
            let out = read_minified_in(
                &root,
                &json!({"path": "src/broken.rs", "minified": true}),
                &on(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            assert!(out.content.contains("[minified unavailable"));
            assert!(out.content.contains("does not parse"), "{}", out.content);
        }

        #[hotl_test_macros::test]
        async fn offset_and_limit_are_refused_in_minified_mode_with_advice() {
            let (_o, root, _home) = fsguard::tests::fixture();
            for extra in [json!({"offset": 5}), json!({"limit": 5})] {
                let mut input = json!({"path": "src/lib.rs", "minified": true});
                let (k, v) = extra.as_object().unwrap().iter().next().unwrap();
                input[k] = v.clone();
                let err = read_minified_in(&root, &input, &on(), &CancellationToken::new())
                    .await
                    .unwrap_err();
                assert!(
                    err.content.contains("plain read"),
                    "error tells the model the way out: {}",
                    err.content
                );
            }
        }

        #[hotl_test_macros::test]
        async fn disabling_the_feature_by_config_serves_the_plain_view() {
            let (_o, root, _home) = fsguard::tests::fixture();
            let cfg = MinifyConfig {
                enable: false,
                keep_comments: true,
                ..MinifyConfig::default()
            };
            let out = read_minified_in(
                &root,
                &json!({"path": "src/lib.rs"}),
                &cfg,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            assert!(out.content.contains("     1\tfn a() {}"), "{}", out.content);
            assert!(
                out.content.contains("disabled by config"),
                "{}",
                out.content
            );
        }

        #[hotl_test_macros::test]
        async fn stripping_comments_saves_more_than_keeping_them() {
            let (_o, root, _home) = fsguard::tests::fixture();
            write(
                &root,
                "src/c.rs",
                "/// doc\nfn f() -> u32 {\n    // inner\n    1\n}\n",
            );
            let input = json!({"path": "src/c.rs", "minified": true});
            let kept = read_minified_in(&root, &input, &on(), &CancellationToken::new())
                .await
                .unwrap();
            let stripped = read_minified_in(
                &root,
                &input,
                &MinifyConfig {
                    enable: true,
                    keep_comments: false,
                    ..MinifyConfig::default()
                },
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            assert!(kept.content.contains("/// doc"), "{}", kept.content);
            assert!(
                !stripped.content.contains("/// doc"),
                "{}",
                stripped.content
            );
            assert!(stripped.content.len() < kept.content.len());
        }

        #[hotl_test_macros::test]
        async fn a_minified_read_refuses_to_leave_the_workspace_through_a_symlink() {
            // The guard is shared with the plain read, and this pins that it is
            // actually on the minified path too.
            let (_o, root, home) = fsguard::tests::fixture();
            symlink_or_skip!(home.join("id_rsa"), root.join("src/link.rs"));
            let err = read_minified_in(
                &root,
                &json!({"path": "src/link.rs", "minified": true}),
                &on(),
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
            assert!(!err.content.contains("PRIVATE KEY"), "{}", err.content);
        }

        #[hotl_test_macros::test]
        async fn a_minified_edit_splices_exact_bytes_and_preserves_all_formatting() {
            let (_o, root, _home) = fsguard::tests::fixture();
            let src = "fn add(a: u32, b: u32) -> u32 {\n    // sum\n    a + b\n}\n";
            write(&root, "src/m.rs", src);
            let out = edit_minified_in(
                &root,
                GrantedExtras::default(),
                &json!({
                    "path": "src/m.rs", "minified": true,
                    "old_string": "a+b", "new_string": "a.wrapping_add(b)"
                }),
                &on(),
            )
            .await
            .unwrap();
            assert!(out.head.content.starts_with("Edited"));
            assert!(out.result_lines.starts_with("\n→ result:\n"));
            let after = std::fs::read_to_string(root.join("src/m.rs")).unwrap();
            assert_eq!(
                after, "fn add(a: u32, b: u32) -> u32 {\n    // sum\n    a.wrapping_add(b)\n}\n",
                "comment and indentation untouched; only the matched bytes changed"
            );
        }

        #[hotl_test_macros::test]
        async fn an_ambiguous_minified_match_is_refused_with_the_count() {
            let (_o, root, _home) = fsguard::tests::fixture();
            write(
                &root,
                "src/m.rs",
                "fn f() -> u32 { 1 }\nfn g() -> u32 { 1 }\n",
            );
            let err = edit_minified_in(
                &root,
                GrantedExtras::default(),
                &json!({
                    "path": "src/m.rs", "minified": true,
                    "old_string": "->u32{1}", "new_string": "->u64{1}"
                }),
                &on(),
            )
            .await
            .unwrap_err();
            assert!(err.content.contains("matches 2 places"), "{}", err.content);
        }

        #[hotl_test_macros::test]
        async fn a_miss_tells_the_model_to_take_a_minified_read_first() {
            let (_o, root, _home) = fsguard::tests::fixture();
            let err = edit_minified_in(
                &root,
                GrantedExtras::default(),
                &json!({
                    "path": "src/lib.rs", "minified": true,
                    "old_string": "nope", "new_string": "x"
                }),
                &on(),
            )
            .await
            .unwrap_err();
            assert!(
                err.content.contains("minified:true"),
                "the way out is named: {}",
                err.content
            );
        }

        #[hotl_test_macros::test]
        async fn a_match_covering_only_invented_formatting_is_refused() {
            let (_o, root, _home) = fsguard::tests::fixture();
            // The newline after a kept line comment is synthesized — the source
            // has one there, but not one the position map points at. Rust, not
            // Python, so the multi-line guard cannot claim this case first.
            write(&root, "src/m.rs", "fn f() -> u32 {\n    // sum\n    1\n}\n");
            let err = edit_minified_in(
                &root,
                GrantedExtras::default(),
                &json!({
                    "path": "src/m.rs", "minified": true,
                    "old_string": "\n", "new_string": " "
                }),
                &on(),
            )
            .await
            .unwrap_err();
            assert!(
                err.content
                    .contains("only formatting the minifier inserted"),
                "{}",
                err.content
            );
        }

        #[hotl_test_macros::test]
        async fn a_span_over_several_tokens_replaces_the_source_region_between_them() {
            // The projected range is a superset in source space: the newline and
            // indentation *between* the matched tokens go too. That is what makes
            // the replacement one contiguous splice.
            let (_o, root, _home) = fsguard::tests::fixture();
            write(
                &root,
                "src/m.rs",
                "fn f() -> u32 {\n    let x = 1;\n    x\n}\n",
            );
            edit_minified_in(
                &root,
                GrantedExtras::default(),
                &json!({
                    "path": "src/m.rs", "minified": true,
                    "old_string": "let x=1;x", "new_string": "1"
                }),
                &on(),
            )
            .await
            .unwrap();
            let after = std::fs::read_to_string(root.join("src/m.rs")).unwrap();
            assert_eq!(after, "fn f() -> u32 {\n    1\n}\n");
        }

        #[hotl_test_macros::test]
        async fn an_edit_quoted_from_a_comment_stripped_view_still_lands_correctly() {
            // The view the model quoted from had no comments; the file does. The
            // segments are the same source bytes either way.
            let (_o, root, _home) = fsguard::tests::fixture();
            write(
                &root,
                "src/m.rs",
                "/// doc\nfn f() -> u32 {\n    // why\n    41\n}\n",
            );
            let cfg = MinifyConfig {
                enable: true,
                keep_comments: false,
                ..MinifyConfig::default()
            };
            edit_minified_in(
                &root,
                GrantedExtras::default(),
                &json!({
                    "path": "src/m.rs", "minified": true,
                    "old_string": "41", "new_string": "42"
                }),
                &cfg,
            )
            .await
            .unwrap();
            let after = std::fs::read_to_string(root.join("src/m.rs")).unwrap();
            assert_eq!(after, "/// doc\nfn f() -> u32 {\n    // why\n    42\n}\n");
        }

        #[hotl_test_macros::test]
        async fn a_utf8_splice_lands_on_character_boundaries() {
            let (_o, root, _home) = fsguard::tests::fixture();
            write(
                &root,
                "src/m.rs",
                "fn f() -> &'static str {\n    \"héllo wörld\"\n}\n",
            );
            edit_minified_in(
                &root,
                GrantedExtras::default(),
                &json!({
                    "path": "src/m.rs", "minified": true,
                    "old_string": "\"héllo wörld\"", "new_string": "\"日本語\""
                }),
                &on(),
            )
            .await
            .unwrap();
            let after = std::fs::read_to_string(root.join("src/m.rs")).unwrap();
            assert_eq!(after, "fn f() -> &'static str {\n    \"日本語\"\n}\n");
        }

        #[hotl_test_macros::test]
        async fn an_edit_quoting_a_string_with_escapes_writes_no_extra_space() {
            let (_o, root, _home) = fsguard::tests::fixture();
            write(
                &root,
                "src/a.rs",
                "fn msg() -> &'static str {\n    \"VERDICT: maybe\\nREASON: unsure\"\n}\n",
            );
            let spaced = edit_minified_in(
                &root,
                GrantedExtras::default(),
                &json!({
                    "path": "src/a.rs", "minified": true,
                    "old_string": "\"VERDICT: maybe\\n REASON: unsure\"",
                    "new_string": "\"VERDICT: yes\\n REASON: unsure\""
                }),
                &on(),
            )
            .await
            .unwrap_err();
            assert!(
                spaced.content.contains("was not found"),
                "{}",
                spaced.content
            );
            edit_minified_in(
                &root,
                GrantedExtras::default(),
                &json!({
                    "path": "src/a.rs", "minified": true,
                    "old_string": "\"VERDICT: maybe\\nREASON: unsure\"",
                    "new_string": "\"VERDICT: yes\\nREASON: unsure\""
                }),
                &on(),
            )
            .await
            .unwrap();
            let after = std::fs::read_to_string(root.join("src/a.rs")).unwrap();
            assert_eq!(
                after,
                "fn msg() -> &'static str {\n    \"VERDICT: yes\\nREASON: unsure\"\n}\n"
            );
        }

        #[hotl_test_macros::test]
        async fn a_b_a_round_trips_to_a_byte_identical_file() {
            let (_o, root, _home) = fsguard::tests::fixture();
            let src = "fn add(a: u32, b: u32) -> u32 {\n    // sum\n    a + b\n}\n";
            write(&root, "src/m.rs", src);
            let edit = |old: &'static str, new: &'static str| {
                let root = root.clone();
                async move {
                    edit_minified_in(
                        &root,
                        GrantedExtras::default(),
                        &json!({
                            "path": "src/m.rs", "minified": true,
                            "old_string": old, "new_string": new
                        }),
                        &on(),
                    )
                    .await
                    .unwrap();
                }
            };
            edit("a+b", "b+a").await;
            edit("b+a", "a + b").await;
            assert_eq!(
                std::fs::read_to_string(root.join("src/m.rs")).unwrap(),
                src,
                "A -> B -> A is byte-identical"
            );
        }

        #[hotl_test_macros::test]
        async fn an_unsupported_extension_refuses_the_edit_rather_than_guessing() {
            let (_o, root, _home) = fsguard::tests::fixture();
            write(&root, "notes.md", "# hi\n");
            let err = edit_minified_in(
                &root,
                GrantedExtras::default(),
                &json!({
                    "path": "notes.md", "minified": true,
                    "old_string": "hi", "new_string": "bye"
                }),
                &on(),
            )
            .await
            .unwrap_err();
            assert!(err.content.contains("plain edit"), "{}", err.content);
            assert_eq!(
                std::fs::read_to_string(root.join("notes.md")).unwrap(),
                "# hi\n",
                "a refused edit writes nothing"
            );
        }

        #[hotl_test_macros::test]
        async fn a_splice_that_breaks_the_parse_is_refused_and_the_file_is_untouched() {
            let (_o, root, _home) = fsguard::tests::fixture();
            let src = "fn f() -> u32 { 1 }\n";
            write(&root, "src/m.rs", src);
            let err = edit_minified_in(
                &root,
                GrantedExtras::default(),
                &json!({
                    "path": "src/m.rs", "minified": true,
                    "old_string": "{1}", "new_string": "{ 1"
                }),
                &on(),
            )
            .await
            .unwrap_err();
            assert!(err.content.contains("no longer parsing"), "{}", err.content);
            assert_eq!(
                std::fs::read_to_string(root.join("src/m.rs")).unwrap(),
                src,
                "nothing was written"
            );
        }

        #[hotl_test_macros::test]
        async fn a_multiline_replacement_in_python_is_refused_with_advice() {
            let (_o, root, _home) = fsguard::tests::fixture();
            write(&root, "src/m.py", "def f(a):\n    return a\n");
            let err = edit_minified_in(
                &root,
                GrantedExtras::default(),
                &json!({
                    "path": "src/m.py", "minified": true,
                    "old_string": "return a", "new_string": "x = a\n return x"
                }),
                &on(),
            )
            .await
            .unwrap_err();
            assert!(
                err.content.contains("plain edit"),
                "the way out is named: {}",
                err.content
            );
            assert_eq!(
                std::fs::read_to_string(root.join("src/m.py")).unwrap(),
                "def f(a):\n    return a\n",
                "refused before any IO"
            );
        }

        const K_PY: &str = "def f(a):\n    if a:\n        x = 1\n    y = 2\n    return y\n";

        async fn edit_one(root: &Path, rel: &str, old: &str, new: &str) -> EditResult {
            edit_minified_in(
                root,
                GrantedExtras::default(),
                &json!({
                    "path": rel, "minified": true,
                    "old_string": old, "new_string": new
                }),
                &on(),
            )
            .await
        }

        #[hotl_test_macros::test]
        async fn a_python_line_replaced_with_its_view_indent_keeps_the_file_s_indent() {
            let (_o, root, _home) = fsguard::tests::fixture();
            write(&root, "src/k.py", K_PY);
            edit_one(&root, "src/k.py", " y=2", " y=3").await.unwrap();
            assert_eq!(
                std::fs::read_to_string(root.join("src/k.py")).unwrap(),
                K_PY.replace("    y = 2\n", "    y=3\n")
            );
        }

        #[hotl_test_macros::test]
        async fn a_python_line_two_levels_deep_stays_in_its_block() {
            let (_o, root, _home) = fsguard::tests::fixture();
            let src = "def f(a, b):\n  z = 0\n  if a:\n    x = 1\n    if b:\n      y = 1\n    z = 2\n  return z\n";
            write(&root, "src/l.py", src);
            edit_one(&root, "src/l.py", "  z=2", "  z=3").await.unwrap();
            assert_eq!(
                std::fs::read_to_string(root.join("src/l.py")).unwrap(),
                src.replace("    z = 2\n", "    z=3\n")
            );
        }

        #[hotl_test_macros::test]
        async fn a_python_edit_that_adds_indentation_is_refused_and_the_file_is_untouched() {
            let (_o, root, _home) = fsguard::tests::fixture();
            write(&root, "src/k.py", K_PY);
            let err = edit_one(&root, "src/k.py", "y=2", " y=3")
                .await
                .unwrap_err();
            assert_eq!(
                err.content,
                "`new_string` would change the indentation of a python line, which the minified \
                 view cannot place. Use a plain edit (omit `minified`) for this change to \
                 `src/k.py`."
            );
            assert_eq!(
                std::fs::read_to_string(root.join("src/k.py")).unwrap(),
                K_PY
            );
        }

        #[hotl_test_macros::test]
        async fn replacing_text_after_a_made_up_semicolon_that_would_join_two_statements_is_refused(
        ) {
            let (_o, root, _home) = fsguard::tests::fixture();
            let src = "const x = foo\nbar()\n";
            write(&root, "src/a.js", src);
            let err = edit_one(&root, "src/a.js", "bar()", "(baz||bar)()")
                .await
                .unwrap_err();
            assert!(
                err.content.contains("would change the code differently"),
                "{}",
                err.content
            );
            assert_eq!(std::fs::read_to_string(root.join("src/a.js")).unwrap(), src);
        }

        #[hotl_test_macros::test]
        async fn a_line_comment_added_at_the_end_of_a_rust_statement_lands() {
            let (_o, root, _home) = fsguard::tests::fixture();
            let src = "fn f() {\n    let a = 1;\n    let b = 2;\n}\n";
            write(&root, "src/c.rs", src);
            edit_one(&root, "src/c.rs", "let a=1;", "let a=1; // why")
                .await
                .unwrap();
            assert_eq!(
                std::fs::read_to_string(root.join("src/c.rs")).unwrap(),
                "fn f() {\n    let a=1; // why\n    let b = 2;\n}\n"
            );
        }

        #[hotl_test_macros::test]
        async fn a_line_comment_added_at_the_end_of_a_javascript_call_lands() {
            let (_o, root, _home) = fsguard::tests::fixture();
            let src = "const x = foo\nbar()\nbaz()\n";
            write(&root, "src/c.js", src);
            edit_one(&root, "src/c.js", "bar()", "bar() // note")
                .await
                .unwrap();
            assert_eq!(
                std::fs::read_to_string(root.join("src/c.js")).unwrap(),
                "const x = foo\nbar() // note\nbaz()\n"
            );
        }

        #[hotl_test_macros::test]
        async fn a_python_edit_that_drops_the_view_indent_is_refused_and_the_file_is_untouched() {
            let (_o, root, _home) = fsguard::tests::fixture();
            write(&root, "src/k.py", K_PY);
            let err = edit_one(&root, "src/k.py", "  x=1", "x=1")
                .await
                .unwrap_err();
            assert!(err.content.contains("indentation"), "{}", err.content);
            assert_eq!(
                std::fs::read_to_string(root.join("src/k.py")).unwrap(),
                K_PY
            );
        }

        #[hotl_test_macros::test]
        async fn a_python_line_start_edit_with_no_leading_space_lands() {
            let (_o, root, _home) = fsguard::tests::fixture();
            write(&root, "src/k.py", K_PY);
            edit_one(&root, "src/k.py", "y=2", "y=3").await.unwrap();
            assert_eq!(
                std::fs::read_to_string(root.join("src/k.py")).unwrap(),
                K_PY.replace("    y = 2\n", "    y=3\n")
            );
        }

        const SAFETY_RS: &str = "fn f() -> u32 {\n    let a = 1;\n    // SAFETY: a is nonzero, checked by caller\n    let b = 2;\n    a + b\n}\n";

        fn strip() -> MinifyConfig {
            MinifyConfig {
                enable: true,
                keep_comments: false,
                ..MinifyConfig::default()
            }
        }

        #[hotl_test_macros::test]
        async fn a_strip_mode_edit_that_spans_a_hidden_comment_is_refused_and_names_it() {
            let (_o, root, _home) = fsguard::tests::fixture();
            write(&root, "src/b.rs", SAFETY_RS);
            let err = edit_minified_in(
                &root,
                GrantedExtras::default(),
                &json!({
                    "path": "src/b.rs", "minified": true,
                    "old_string": "let a=1;let b=2;", "new_string": "let a=1;let b=3;"
                }),
                &strip(),
            )
            .await
            .unwrap_err();
            assert!(err.content.contains("SAFETY"), "{}", err.content);
            assert_eq!(
                err.content,
                "this edit would also delete a comment the minified view does not show \
                 (`// SAFETY: a is nonzero, checked by caller`). Match fewer tokens so the \
                 comment is not between them, or use a plain edit (omit `minified`)."
            );
            assert_eq!(
                std::fs::read_to_string(root.join("src/b.rs")).unwrap(),
                SAFETY_RS
            );
        }

        #[hotl_test_macros::test]
        async fn a_strip_mode_edit_beside_a_hidden_comment_still_lands() {
            let (_o, root, _home) = fsguard::tests::fixture();
            write(&root, "src/b.rs", SAFETY_RS);
            edit_minified_in(
                &root,
                GrantedExtras::default(),
                &json!({
                    "path": "src/b.rs", "minified": true,
                    "old_string": "let b=2", "new_string": "let b=3"
                }),
                &strip(),
            )
            .await
            .unwrap();
            let after = std::fs::read_to_string(root.join("src/b.rs")).unwrap();
            assert!(
                after.contains("// SAFETY: a is nonzero, checked by caller"),
                "{after}"
            );
            assert_eq!(after, SAFETY_RS.replace("let b = 2", "let b=3"));
        }

        #[hotl_test_macros::test]
        async fn a_strip_mode_edit_across_a_block_comment_inside_a_call_is_refused_and_beside_it_lands(
        ) {
            let (_o, root, _home) = fsguard::tests::fixture();
            let src = "fn f(a: u32, b: u32) -> u32 {\n    g(a, /* why */ b)\n}\n";
            write(&root, "src/g.rs", src);
            let edit = |old: &'static str, new: &'static str| {
                let root = root.clone();
                async move {
                    edit_minified_in(
                        &root,
                        GrantedExtras::default(),
                        &json!({
                            "path": "src/g.rs", "minified": true,
                            "old_string": old, "new_string": new
                        }),
                        &strip(),
                    )
                    .await
                }
            };
            let err = edit("a,b", "b,a").await.unwrap_err();
            assert!(
                err.content.contains("would also delete a comment")
                    && err.content.contains("/* why */"),
                "{}",
                err.content
            );
            assert_eq!(std::fs::read_to_string(root.join("src/g.rs")).unwrap(), src);
            edit("g(a", "h(a").await.unwrap();
            assert_eq!(
                std::fs::read_to_string(root.join("src/g.rs")).unwrap(),
                src.replace("g(a", "h(a")
            );
        }

        #[hotl_test_macros::test]
        async fn a_hidden_comment_longer_than_sixty_characters_is_cut_in_the_message() {
            let (_o, root, _home) = fsguard::tests::fixture();
            let long = "// é".to_string() + &"x".repeat(80);
            let src = format!("fn f() -> u32 {{\n    let a = 1;\n    {long}\n    a\n}}\n");
            write(&root, "src/c.rs", &src);
            let err = edit_minified_in(
                &root,
                GrantedExtras::default(),
                &json!({
                    "path": "src/c.rs", "minified": true,
                    "old_string": "let a=1;a", "new_string": "let a=2;a"
                }),
                &strip(),
            )
            .await
            .unwrap_err();
            let shown: String = long.chars().take(60).collect();
            assert!(
                err.content.contains(&format!("(`{shown}`)")),
                "{}",
                err.content
            );
            assert_eq!(std::fs::read_to_string(root.join("src/c.rs")).unwrap(), src);
        }

        #[hotl_test_macros::test]
        async fn a_rust_edit_that_starts_on_an_invented_space_adds_no_space() {
            let (_o, root, _home) = fsguard::tests::fixture();
            write(&root, "src/r.rs", "fn f() -> u32 { let a = 1; a }\n");
            edit_one(&root, "src/r.rs", " a=1", " a=2").await.unwrap();
            assert_eq!(
                std::fs::read_to_string(root.join("src/r.rs")).unwrap(),
                "fn f() -> u32 { let a=2; a }\n"
            );
        }

        #[hotl_test_macros::test]
        async fn a_made_up_semicolon_at_the_front_of_both_strings_is_written_so_two_statements_stay_two(
        ) {
            let (_o, root, _home) = fsguard::tests::fixture();
            write(&root, "src/a.js", "const x = foo\nbar()\n");
            edit_one(&root, "src/a.js", ";bar()", ";(baz||bar)()")
                .await
                .unwrap();
            assert_eq!(
                std::fs::read_to_string(root.join("src/a.js")).unwrap(),
                "const x = foo\n;(baz||bar)()\n"
            );
        }

        #[hotl_test_macros::test]
        async fn a_made_up_semicolon_at_the_back_of_both_strings_is_written_so_two_statements_stay_two(
        ) {
            let (_o, root, _home) = fsguard::tests::fixture();
            write(&root, "src/b.js", "let x = a\n++b\n");
            edit_one(&root, "src/b.js", "x=a;", "x=c;").await.unwrap();
            assert_eq!(
                std::fs::read_to_string(root.join("src/b.js")).unwrap(),
                "let x=c;\n++b\n"
            );
        }

        #[hotl_test_macros::test]
        async fn a_multiline_replacement_is_allowed_where_indentation_is_not_syntax() {
            // The refusal is Python-specific, not a blanket ban: Rust's
            // indentation carries no meaning, so a multi-line splice is fine.
            let (_o, root, _home) = fsguard::tests::fixture();
            write(&root, "src/m.rs", "fn f() -> u32 {\n    1\n}\n");
            edit_minified_in(
                &root,
                GrantedExtras::default(),
                &json!({
                    "path": "src/m.rs", "minified": true,
                    "old_string": "1", "new_string": "{\n        let x = 1;\n        x\n    }"
                }),
                &on(),
            )
            .await
            .unwrap();
            let after = std::fs::read_to_string(root.join("src/m.rs")).unwrap();
            assert!(after.contains("let x = 1;"), "{after}");
        }

        #[hotl_test_macros::test]
        async fn a_minified_edit_refuses_to_follow_a_symlink_out_of_the_workspace() {
            let (_o, root, home) = fsguard::tests::fixture();
            let secret = home.join("secret.rs");
            std::fs::write(&secret, "fn s() -> u32 { 1 }\n").unwrap();
            symlink_or_skip!(&secret, root.join("src/link.rs"));
            let _ = edit_minified_in(
                &root,
                GrantedExtras::default(),
                &json!({
                    "path": "src/link.rs", "minified": true,
                    "old_string": "1", "new_string": "2"
                }),
                &on(),
            )
            .await;
            assert_eq!(
                std::fs::read_to_string(&secret).unwrap(),
                "fn s() -> u32 { 1 }\n",
                "the link's target was not touched"
            );
        }

        #[hotl_test_macros::test]
        async fn a_view_over_the_byte_cap_falls_back_to_the_paged_plain_read() {
            let (_o, root, _home) = fsguard::tests::fixture();
            let body: String = (0..9000)
                .map(|i| format!("fn f{i}(a: u32) -> u32 {{\n    a + {i}\n}}\n"))
                .collect();
            write(&root, "src/huge.rs", &body);
            let out = read_minified_in(
                &root,
                &json!({"path": "src/huge.rs", "minified": true}),
                &on(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            assert!(out.content.contains("over the"), "{}", &out.content[..200]);
            assert!(out.content.contains("     1\tfn f0"), "paged plain view");
        }

        fn just_over_the_size_limit() -> String {
            let head = "fn broken( {\n";
            format!(
                "{head}{}",
                "\n".repeat(MINIFY_MAX_SOURCE_BYTES + 1 - head.len())
            )
        }

        #[hotl_test_macros::test]
        async fn a_source_over_the_size_limit_is_served_plain_without_being_parsed() {
            let (_o, root, _home) = fsguard::tests::fixture();
            let body = just_over_the_size_limit();
            write(&root, "src/big.rs", &body);
            let out = read_minified_in(
                &root,
                &json!({"path": "src/big.rs", "minified": true}),
                &on(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            assert!(out.content.contains("     1\tfn broken( {"), "plain view");
            let note = format!(
                "[minified unavailable for `src/big.rs`: the file is {} bytes, over the {} byte \
                 limit for a minified read; served the plain view]",
                body.len(),
                MINIFY_MAX_SOURCE_BYTES
            );
            assert!(
                out.content.contains(&note),
                "{}",
                &out.content[out.content.len() - 300..]
            );
            assert!(!out.content.contains("does not parse"));
        }

        #[test]
        fn a_reader_that_runs_past_the_limit_is_cut_off_whatever_size_it_reported() {
            let at_limit = vec![b'a'; MINIFY_MAX_SOURCE_BYTES];
            assert_eq!(
                read_capped(&at_limit[..]).unwrap().map(|s| s.len()),
                Some(MINIFY_MAX_SOURCE_BYTES)
            );
            let endless = std::io::repeat(b'a');
            assert_eq!(read_capped(endless).unwrap(), None);
            let not_text = read_capped(&[0xff, 0xfe][..]).unwrap_err();
            assert_eq!(not_text.kind(), std::io::ErrorKind::InvalidData);
        }

        #[hotl_test_macros::test]
        async fn a_big_file_with_minify_off_or_no_grammar_gets_that_note_not_the_size_note() {
            let (_o, root, _home) = fsguard::tests::fixture();
            let body = just_over_the_size_limit();
            write(&root, "src/big.rs", &body);
            write(&root, "src/big.md", &body);
            let off = read_minified_in(
                &root,
                &json!({"path": "src/big.rs", "minified": true}),
                &MinifyConfig::default(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            let tail = &off.content[off.content.len() - 300..];
            assert!(
                tail.contains("minified reads are disabled by config"),
                "{tail}"
            );
            assert!(!tail.contains("byte limit"), "{tail}");
            let md = read_minified_in(
                &root,
                &json!({"path": "src/big.md", "minified": true}),
                &on(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            let tail = &md.content[md.content.len() - 300..];
            assert!(tail.contains("no grammar for this file type"), "{tail}");
            assert!(!tail.contains("byte limit"), "{tail}");
        }

        #[hotl_test_macros::test]
        async fn a_minified_edit_over_the_size_limit_is_refused() {
            let (_o, root, _home) = fsguard::tests::fixture();
            let body = just_over_the_size_limit();
            write(&root, "src/big.rs", &body);
            let err = edit_one(&root, "src/big.rs", "fn broken(", "fn mended(")
                .await
                .unwrap_err();
            assert_eq!(
                err.content,
                format!(
                    "minified edits are not available for `src/big.rs` (the file is {} bytes, \
                     over the {} byte limit for a minified read). Use a plain edit (omit \
                     `minified`).",
                    body.len(),
                    MINIFY_MAX_SOURCE_BYTES
                )
            );
            assert_eq!(
                std::fs::read_to_string(root.join("src/big.rs")).unwrap(),
                body
            );
        }

        #[hotl_test_macros::test]
        async fn the_minified_edit_result_does_not_claim_formatting_was_preserved() {
            let (_o, root, _home) = fsguard::tests::fixture();
            write(&root, "src/m.rs", "fn f() -> u32 {\n    1\n}\n");
            let out = edit_one(&root, "src/m.rs", "1", "2").await.unwrap();
            assert!(
                out.head.content.starts_with(
                    "Edited src/m.rs (matched in the minified view; `new_string` was written as \
                     given)."
                ),
                "{}",
                out.head.content
            );
            assert!(
                !out.head.content.contains("formatting"),
                "{}",
                out.head.content
            );
        }

        async fn plain_and_minified(root: &Path, rel: &str) -> (ToolResult, ToolResult) {
            let plain = builtins::read_in(
                root,
                &json!({"path": rel}),
                Default::default(),
                &CancellationToken::new(),
            )
            .await;
            let minified = read_minified_in(
                root,
                &json!({"path": rel, "minified": true}),
                &on(),
                &CancellationToken::new(),
            )
            .await;
            (plain, minified)
        }

        #[hotl_test_macros::test]
        async fn a_minified_read_of_a_folder_is_refused_as_the_plain_read_refuses_it() {
            let (_o, root, _home) = fsguard::tests::fixture();
            std::fs::create_dir(root.join("src/d.rs")).unwrap();
            let (plain, minified) = plain_and_minified(&root, "src/d.rs").await;
            assert_eq!(minified.unwrap_err().content, plain.unwrap_err().content);
        }

        #[hotl_test_macros::test]
        async fn a_minified_read_of_a_file_with_a_zero_byte_is_refused_as_binary() {
            let (_o, root, _home) = fsguard::tests::fixture();
            write(
                &root,
                "src/z.rs",
                "fn f() -> &'static str {\n    \"a\0b\"\n}\n",
            );
            let (plain, minified) = plain_and_minified(&root, "src/z.rs").await;
            let plain = plain.unwrap_err().content;
            assert!(plain.contains("is a binary file"), "{plain}");
            assert_eq!(minified.unwrap_err().content, plain);
        }

        #[hotl_test_macros::test]
        async fn a_minified_edit_that_adds_lines_to_a_crlf_file_writes_crlf() {
            let (_o, root, _home) = fsguard::tests::fixture();
            let src = "fn f() -> u32 {\r\n    let a = 1;\r\n    a\r\n}\r\n";
            write(&root, "src/w.rs", src);
            edit_one(&root, "src/w.rs", "let a=1;", "let a = 1;\n    let b = 2;")
                .await
                .unwrap();
            assert_eq!(
                std::fs::read_to_string(root.join("src/w.rs")).unwrap(),
                "fn f() -> u32 {\r\n    let a = 1;\r\n    let b = 2;\r\n    a\r\n}\r\n"
            );
        }

        #[hotl_test_macros::test]
        async fn a_minified_edit_on_one_line_keeps_the_file_s_crlf_line_endings() {
            let (_o, root, _home) = fsguard::tests::fixture();
            let src = "fn f() -> u32 {\r\n    let a = 1;\r\n    a\r\n}\r\n";
            write(&root, "src/w.rs", src);
            edit_one(&root, "src/w.rs", "let a=1;", "let a=2;")
                .await
                .unwrap();
            assert_eq!(
                std::fs::read_to_string(root.join("src/w.rs")).unwrap(),
                src.replace("let a = 1;", "let a=2;")
            );
        }
    }
}

#[cfg(feature = "minify")]
pub(crate) use enabled::{available, edit_minified_with, read_minified_in};

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn on() -> MinifyConfig {
        MinifyConfig {
            enable: true,
            keep_comments: true,
            ..MinifyConfig::default()
        }
    }

    #[test]
    fn the_read_schema_offers_minified_only_when_built_in_and_turned_on() {
        use crate::Tool;
        let off = crate::ReadTool::default().schema();
        assert!(off["properties"].get("minified").is_none());
        let tool = crate::ReadTool {
            minify: on(),
            ..Default::default()
        };
        let offered = tool.schema()["properties"].get("minified").is_some();
        assert_eq!(offered, available());
        assert_eq!(offered, cfg!(feature = "minify"));
    }

    #[test]
    fn the_edit_schema_offers_minified_only_when_built_in_and_turned_on() {
        use crate::Tool;
        let off = crate::EditTool::default().schema();
        assert!(off["properties"].get("minified").is_none());
        let tool = crate::EditTool {
            minify: on(),
            ..Default::default()
        };
        let offered = tool.schema()["properties"].get("minified").is_some();
        assert_eq!(offered, available());
        assert_eq!(offered, cfg!(feature = "minify"));
    }

    #[test]
    fn minify_config_defaults_to_off_with_comments_kept() {
        let cfg: MinifyConfig = toml::from_str("").unwrap();
        assert!(!cfg.enable && cfg.keep_comments);
        let cfg: MinifyConfig = toml::from_str("enable = false\nkeep_comments = false").unwrap();
        assert!(!cfg.enable && !cfg.keep_comments);
    }

    #[test]
    fn the_prompt_line_exists_only_when_enable_and_prompt_are_both_true() {
        let parse = |t: &str| toml::from_str::<MinifyConfig>(t).unwrap();
        assert!(!parse("").prompt);
        assert_eq!(crate::minify_prompt_line(&parse("")), None);
        assert_eq!(crate::minify_prompt_line(&parse("prompt = true")), None);
        assert_eq!(crate::minify_prompt_line(&parse("enable = true")), None);
        assert_eq!(
            crate::minify_prompt_line(&parse("enable = true\nprompt = false")),
            None
        );
        let both = crate::minify_prompt_line(&parse("enable = true\nprompt = true"));
        assert_eq!(both.is_some(), cfg!(feature = "minify"));
        if let Some(line) = both {
            assert_eq!(
                line,
                "When you need the whole of a source file longer than about 100 lines (.rs, .go, \
                 .py, .js, .ts, .tsx), read it with `minified: true` and edit it with \
                 `minified: true` using text copied from that view. For part of a file, use a \
                 plain read with `offset`/`limit`."
            );
        }
    }

    #[test]
    fn an_unknown_key_does_not_sink_the_section() {
        // Forward-compat: a config written by a newer hotl still parses.
        let cfg: MinifyConfig = toml::from_str("enable = false\nfuture_key = 3").unwrap();
        assert!(!cfg.enable && cfg.keep_comments);
    }

    #[test]
    fn the_default_impl_agrees_with_serde() {
        let d = MinifyConfig::default();
        let s: MinifyConfig = toml::from_str("").unwrap();
        assert_eq!((d.enable, d.keep_comments), (s.enable, s.keep_comments));
    }
}
