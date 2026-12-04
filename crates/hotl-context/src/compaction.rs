//! Compaction planning + assembly (M2).
//!
//! Pure functions: the engine owns the trigger and the summarize call; this
//! module decides *what* folds and assembles the new projection. The shape is
//! always `preserved prefix + typed digest + verbatim tail`, and the tail
//! snaps to a clean boundary so tool_use/tool_result pairing survives
//! (split-turn handling): a tail may start at a User or an Assistant item,
//! never at ToolResults (results must follow their assistant message).

use hotl_types::{Item, SyntheticReason};

use crate::tokens::estimate_item;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    /// Leading items preserved verbatim (system/instructions/memory).
    pub prefix_end: usize,
    /// Index where the verbatim tail starts; `[prefix_end..kept_from)` folds.
    pub kept_from: usize,
}

/// Choose what to fold. Picks the earliest clean boundary whose tail fits
/// BOTH `tail_budget` tokens and `image_budget` base64 image bytes (keeping
/// the most verbatim history that fits); if no tail fits, keeps the minimal
/// clean tail and folds everything else. `None` means nothing can fold — the
/// caller must surface context exhaustion rather than loop.
pub fn plan<I: std::borrow::Borrow<Item>>(
    items: &[I],
    tail_budget: u64,
    image_budget: usize,
) -> Option<Plan> {
    let prefix_end = preserved_prefix_len(items);
    let mut tokens = 0u64;
    let mut image_bytes = 0usize;
    let mut results_follow = false;
    let mut latest = None;
    let mut chosen = 0;
    for i in (prefix_end + 1..items.len()).rev() {
        let item = items[i].borrow();
        let boundary = match item {
            Item::Assistant { .. } => true,
            Item::User { .. } => !results_follow,
            _ => false,
        };
        if !matches!(item, Item::User { .. }) {
            results_follow = matches!(item, Item::ToolResults { .. });
        }
        tokens += estimate_item(item);
        image_bytes += crate::tokens::image_b64_bytes(std::slice::from_ref(item));
        if !boundary {
            continue;
        }
        if latest.is_none() {
            latest = Some(i);
            chosen = i;
        }
        if tokens <= tail_budget && image_bytes <= image_budget {
            chosen = i;
        } else if latest != Some(i) {
            break;
        }
    }
    latest?;
    Some(Plan {
        prefix_end,
        kept_from: chosen,
    })
}

/// The new projection: preserved prefix + digest + pinned results + verbatim
/// tail. `Arc` elements in and out (0033 Task 5): the kept ranges move as
/// pointer clones, only the digest items are newly allocated.
///
/// `pins` are `tool_use` ids a `PreCompact` hook asked to keep (0057 T3).
/// Each pinned result is re-appended as a **standalone** `ToolResults` item
/// right after the digest — never in place, which would strand it behind the
/// assistant turn that called it. Pairing survives because the digest is a
/// user item: the pinned block sits in the folded region's stead, with no
/// `tool_use` in front of it, so it reads as evidence rather than as a reply.
pub fn apply(
    items: &[std::sync::Arc<Item>],
    plan: &Plan,
    digest: &[Item],
    pins: &[String],
) -> Vec<std::sync::Arc<Item>> {
    let pinned = hotl_types::pinned_items(&items[plan.prefix_end..plan.kept_from], pins);
    let mut out = Vec::with_capacity(
        plan.prefix_end + digest.len() + pinned.len() + items.len() - plan.kept_from,
    );
    out.extend_from_slice(&items[..plan.prefix_end]);
    out.extend(digest.iter().cloned().map(std::sync::Arc::new));
    out.extend(pinned.into_iter().map(std::sync::Arc::new));
    out.extend_from_slice(&items[plan.kept_from..]);
    out
}

/// A tail may only start where tool results still sit behind the assistant
/// turn that called them. Starting at a user item that is answered by results
/// would leave those results with no calls in front of them — the request is
/// then rejected for having more tool_result blocks than the preceding turn
/// has tool_use blocks, and the fold makes it permanent.
#[cfg(test)]
fn is_clean_boundary<I: std::borrow::Borrow<Item>>(items: &[I], i: usize) -> bool {
    if matches!(items[i].borrow(), Item::Assistant { .. }) {
        return true;
    }
    !matches!(
        items[i + 1..]
            .iter()
            .map(std::borrow::Borrow::borrow)
            .find(|item| !matches!(item, Item::User { .. })),
        Some(Item::ToolResults { .. })
    )
}

fn preserved_prefix_len<I: std::borrow::Borrow<Item>>(items: &[I]) -> usize {
    items
        .iter()
        .position(|i| {
            !matches!(
                i.borrow(),
                Item::System { .. }
                    | Item::User {
                        synthetic: Some(
                            SyntheticReason::Environment
                                | SyntheticReason::Memory
                                | SyntheticReason::ProjectInstructions
                        ),
                        ..
                    }
            )
        })
        .unwrap_or(items.len())
}

pub const SUMMARIZE_SYSTEM: &str = "\
You compress an agent-session transcript into a working digest that replaces \
it. Two rules decide what happens to each thing you find.\n\
\n\
COPY VERBATIM — reproduce the original words, in quotes where they are the \
user's:\n\
- every correction or constraint the user stated, especially anything spelled \
MUST, MUST NOT, never, always, or only\n\
- every line of the plan's DECISIONS, if a plan is included below\n\
- every validation result that is still open (a failing test, an unfixed \
error, an unanswered question)\n\
- every path that was created, modified or deleted\n\
\n\
SUMMARIZE — keep the finding, drop the bulk:\n\
- tool output and file contents\n\
- approaches that were tried and abandoned, and why\n\
\n\
Output only the digest, structured exactly as:\n\
GOAL: what the user is trying to accomplish\n\
CONSTRAINTS: the user's own words, quoted, one per line\n\
STATE: what has been done and what is true now\n\
DECISIONS: choices made and their reasons\n\
FILES: the harness's list, every path, verbatim; add what was done to each if known\n\
NEXT: what remains\n\
Be specific (paths, names, values). Omit pleasantries and tool mechanics. \
A section with nothing in it gets the word none, never an invention.";

/// Bytes of a tool result the summarizer reads for the newest
/// [`RECENT_RESULTS`] results — the ones whose detail is still load-bearing.
pub const RESULT_CLIP_RECENT: usize = 2048;
/// Bytes for every older result: enough for the gist, and no more.
pub const RESULT_CLIP: usize = 600;
/// How many trailing results count as recent.
pub const RECENT_RESULTS: usize = 8;

/// Render the folded items as a plain transcript for the summarize call,
/// with the plan artifact (0056) appended when the session has one — its
/// DECISIONS are on the COPY VERBATIM list, and the model cannot copy what
/// it was not shown.
///
/// Tool results are clipped per-item — the digest needs their gist, and the
/// summarize call must stay far smaller than the window being compacted —
/// but the newest [`RECENT_RESULTS`] get [`RESULT_CLIP_RECENT`]: the fold
/// happens *now*, so the work in flight is the work whose detail still
/// matters.
pub fn summarize_prompt<I: std::borrow::Borrow<Item>>(
    folded: &[I],
    plan_md: Option<&str>,
    focus: Option<&str>,
) -> String {
    let mut out = format!(
        "Transcript to compress:\n\n{}",
        render_transcript_clipped(folded, RECENT_RESULTS)
    );
    // The harness knows every path the span touched (0075 D1/D4); the model
    // copies the list instead of recalling it, and `enforce_files` holds it to
    // that after the answer.
    if let Some(block) = files_block(folded) {
        out.push_str(&format!("\n\n{FILES_BLOCK_INTRO}\n{block}\n"));
    }
    if let Some(plan) = plan_md.map(str::trim).filter(|p| !p.is_empty()) {
        out.push_str(&format!("\n\nThe session's plan:\n\n{plan}\n"));
    }
    // A human fold's focus (0066): one paragraph after the plan, steering
    // what the digest keeps in full. It never becomes a user item.
    if let Some(focus) = focus.map(str::trim).filter(|f| !f.is_empty()) {
        out.push_str(&format!(
            "\n\nThe user asked this fold to keep one thing in focus:\n\n{focus}\n\n\
             Carry everything that bears on it through STATE, DECISIONS, FILES and NEXT in \
             full detail. The COPY VERBATIM rules above still apply to everything else.\n"
        ));
    }
    out
}

/// The fold-focus validator lives beside `normalize_session_name` so the
/// console (which does not depend on this crate) calls the same one.
pub use hotl_types::{normalize_focus, FOCUS_MAX};

/// Paths the FILES block lists before it says `… and N more`.
pub const FILES_BLOCK_MAX: usize = 64;
/// The sentence that introduces the computed block in the summarize prompt.
pub const FILES_BLOCK_INTRO: &str = "Files touched in this span — computed by the harness and \
authoritative: copy every path into FILES, add what was done if you know it, never add a path \
that is not listed:";

/// What a tool call did to a path, ranked: a write outranks an edit outranks
/// a read when one path saw several.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Touch {
    Read,
    Edited,
    Written,
}

/// Tool **names** and the string property `path` — this crate cannot see tool
/// schemas, so an MCP tool named `read` is a known false positive (0075 D2).
/// `bash`, `glob`, `grep` and everything else are ignored: redirects are never
/// parsed in the engine and a search is not a touch.
const TOUCH_TOOLS: [(&str, Touch); 3] = [
    ("write", Touch::Written),
    ("edit", Touch::Edited),
    ("read", Touch::Read),
];

/// The files the folded span touched, one line per path in first-touch
/// order, last op wins by rank, edits counted (0075 D3). Only calls whose
/// paired result is not an error count: a failed edit touched nothing.
/// `None` when the span touched no file. Byte-stable for the same input.
pub fn files_block<I: std::borrow::Borrow<Item>>(folded: &[I]) -> Option<String> {
    // Pass one: which call ids have a non-error result.
    let mut ok = std::collections::HashSet::new();
    for item in folded {
        if let Item::ToolResults { results } = item.borrow() {
            for r in results {
                if !r.is_error {
                    ok.insert(r.tool_use_id.clone());
                }
            }
        }
    }
    // Pass two: the touches, folded per path.
    let mut rows: Vec<(String, Touch, u32)> = Vec::new();
    for item in folded {
        let Item::Assistant { blocks, .. } = item.borrow() else {
            continue;
        };
        for tu in hotl_types::assistant_tool_uses(blocks) {
            let Some((_, touch)) = TOUCH_TOOLS.iter().find(|(n, _)| *n == tu.name) else {
                continue;
            };
            if !ok.contains(&tu.id) {
                continue;
            }
            let Some(path) = tu.input.get("path").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let edits = u32::from(*touch == Touch::Edited);
            match rows.iter_mut().find(|(p, _, _)| p == path) {
                Some((_, t, n)) => {
                    *t = (*t).max(*touch);
                    *n += edits;
                }
                None => rows.push((path.to_string(), *touch, edits)),
            }
        }
    }
    if rows.is_empty() {
        return None;
    }
    let mut out = String::new();
    for (path, touch, edits) in rows.iter().take(FILES_BLOCK_MAX) {
        let what = match touch {
            Touch::Written => "written".to_string(),
            Touch::Edited => format!("edited ({edits}×)"),
            Touch::Read => "read".to_string(),
        };
        out.push_str(&format!("- {path} — {what}\n"));
    }
    if rows.len() > FILES_BLOCK_MAX {
        out.push_str(&format!(
            "- … and {} more (see recall)\n",
            rows.len() - FILES_BLOCK_MAX
        ));
    }
    Some(out.trim_end().to_string())
}

const DIGEST_HEADERS: [&str; 6] = [
    "GOAL:",
    "CONSTRAINTS:",
    "STATE:",
    "DECISIONS:",
    "FILES:",
    "NEXT:",
];

fn is_header(line: &str) -> bool {
    let t = line.trim_start().to_ascii_uppercase();
    DIGEST_HEADERS.iter().any(|h| t.starts_with(h))
}

/// Every path the block lists (the text between `- ` and ` — `).
fn block_paths(block: &str) -> Vec<&str> {
    block
        .lines()
        .filter_map(|l| l.strip_prefix("- "))
        .filter(|l| !l.starts_with('…'))
        .map(|l| l.split(" — ").next().unwrap_or(l).trim())
        .collect()
}

/// Hold the digest to the computed block (0075 D4, owner: replace, not
/// append): when the model's `FILES:` section is missing any listed path, or
/// is absent, it becomes `FILES:` plus the block. A complete section is left
/// as the model wrote it; `None` leaves the digest alone. Header match is
/// case-insensitive; a digest with two `FILES:` lines keeps the first.
pub fn enforce_files(digest: &str, block: Option<&str>) -> String {
    let Some(block) = block else {
        return digest.to_string();
    };
    let lines: Vec<&str> = digest.lines().collect();
    let files_at = lines
        .iter()
        .position(|l| l.trim_start().to_ascii_uppercase().starts_with("FILES:"));
    let replacement = format!("FILES:\n{block}");
    match files_at {
        Some(start) => {
            let end = lines[start + 1..]
                .iter()
                .position(|l| is_header(l))
                .map_or(lines.len(), |i| start + 1 + i);
            let section = lines[start..end].join("\n");
            if block_paths(block).iter().all(|p| section.contains(p)) {
                return digest.to_string();
            }
            let mut out: Vec<&str> = lines[..start].to_vec();
            out.push(&replacement);
            out.extend_from_slice(&lines[end..]);
            out.join("\n")
        }
        None => {
            let next_at = lines
                .iter()
                .position(|l| l.trim_start().to_ascii_uppercase().starts_with("NEXT:"));
            let mut out: Vec<&str> = Vec::with_capacity(lines.len() + 1);
            match next_at {
                Some(i) => {
                    out.extend_from_slice(&lines[..i]);
                    out.push(&replacement);
                    out.extend_from_slice(&lines[i..]);
                }
                None => {
                    out.extend_from_slice(&lines);
                    out.push(&replacement);
                }
            }
            out.join("\n")
        }
    }
}

/// The plain-text transcript both small-model calls read (the compaction
/// summarizer and the goal evaluator): tool results clipped per-item, images
/// text-only — the call must stay far smaller than the window it reads.
///
/// The goal evaluator judges one condition against recent history and never
/// needs the roomier recent clip, so it takes the flat version.
pub(crate) fn render_transcript<I: std::borrow::Borrow<Item>>(items: &[I]) -> String {
    render_transcript_clipped(items, 0)
}

/// `recent` names how many *trailing* tool results get [`RESULT_CLIP_RECENT`]
/// instead of [`RESULT_CLIP`]; `0` clips every result the same.
fn render_transcript_clipped<I: std::borrow::Borrow<Item>>(items: &[I], recent: usize) -> String {
    let total: usize = items
        .iter()
        .map(|i| match i.borrow() {
            Item::ToolResults { results } => results.len(),
            _ => 0,
        })
        .sum();
    let recent_from = total.saturating_sub(recent);
    let recent_calls: std::collections::HashSet<&str> = items
        .iter()
        .filter_map(|i| match i.borrow() {
            Item::ToolResults { results } => Some(results),
            _ => None,
        })
        .flatten()
        .skip(recent_from)
        .map(|r| r.tool_use_id.as_str())
        .collect();
    let mut seen = 0usize;
    let mut out = String::new();
    for item in items {
        match item.borrow() {
            Item::System { .. } | Item::Unknown => {}
            Item::User {
                text,
                synthetic: None,
                ..
            } => {
                out.push_str(&format!("[user] {text}\n"));
            }
            Item::User {
                text,
                synthetic:
                    Some(
                        SyntheticReason::Steer
                        | SyntheticReason::CompactionSummary
                        | SyntheticReason::ProjectInstructions
                        | SyntheticReason::Memory
                        | SyntheticReason::SubdirInstructions,
                    ),
                ..
            } => {
                out.push_str(&format!("[user (injected)] {text}\n"));
            }
            Item::User { text, .. } => {
                out.push_str(&format!(
                    "[user (injected)] {}\n",
                    clip_marked(text, RESULT_CLIP_RECENT)
                ));
            }
            Item::Assistant { blocks, .. } => {
                let text = hotl_types::assistant_text(blocks);
                if !text.is_empty() {
                    out.push_str(&format!("[assistant] {text}\n"));
                }
                for tu in hotl_types::assistant_tool_uses(blocks) {
                    let max = if recent_calls.contains(tu.id.as_str()) {
                        RESULT_CLIP_RECENT
                    } else {
                        RESULT_CLIP
                    };
                    out.push_str(&format!(
                        "[tool call] {}({})\n",
                        tu.name,
                        clip_marked(&tu.input.to_string(), max)
                    ));
                }
            }
            Item::ToolResults { results } => {
                for r in results {
                    let max = if seen >= recent_from {
                        RESULT_CLIP_RECENT
                    } else {
                        RESULT_CLIP
                    };
                    seen += 1;
                    let clipped = clip(&r.content, max);
                    out.push_str(&format!("[tool result] {clipped}\n"));
                }
            }
        }
    }
    out
}

fn clip(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn clip_marked(s: &str, max: usize) -> std::borrow::Cow<'_, str> {
    let kept = clip(s, max);
    if kept.len() == s.len() {
        return std::borrow::Cow::Borrowed(s);
    }
    std::borrow::Cow::Owned(format!("{kept}… [{} more bytes]", s.len() - kept.len()))
}

/// The digest as a provenance-tagged user item.
pub fn digest_item(summary: &str) -> Item {
    Item::User {
        text: format!(
            "<compaction-summary>\n{summary}\n</compaction-summary>\n\
             Earlier conversation was compacted into the summary above; \
             the messages that follow it are verbatim; the folded span is \
             retrievable with recall (backend session-log)."
        ),
        synthetic: Some(SyntheticReason::CompactionSummary),
        images: Vec::new(),
    }
}

/// The degradation floor: every summarize attempt failed, so the
/// session continues with an honest placeholder instead of bricking.
pub fn floor_digest() -> Item {
    Item::User {
        text: "<compaction-summary degraded=\"true\">\n\
               Earlier conversation was dropped to stay within the context \
               window; a summary could not be generated. Ask the user to \
               restate anything essential from before this point.\n\
               </compaction-summary>"
            .into(),
        synthetic: Some(SyntheticReason::CompactionSummary),
        images: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hotl_types::ToolResultItem;
    use serde_json::json;

    fn call(id: &str, name: &str, path: &str) -> Item {
        Item::Assistant {
            blocks: vec![
                json!({"type": "tool_use", "id": id, "name": name, "input": {"path": path}}),
            ],
            model: None,
        }
    }

    fn result_of(id: &str, is_error: bool) -> Item {
        Item::ToolResults {
            results: vec![ToolResultItem {
                tool_use_id: id.into(),
                content: "ok".into(),
                is_error,
            }],
        }
    }

    /// Six calls on three paths: `a.rs` read then edited twice, `b.rs`
    /// written after a read, `c.rs` read; the fixed golden for `files_block`.
    fn six_call_span() -> Vec<Item> {
        vec![
            call("t1", "read", "src/a.rs"),
            result_of("t1", false),
            call("t2", "edit", "src/a.rs"),
            result_of("t2", false),
            call("t3", "read", "src/b.rs"),
            result_of("t3", false),
            call("t4", "edit", "src/a.rs"),
            result_of("t4", false),
            call("t5", "write", "src/b.rs"),
            result_of("t5", false),
            call("t6", "read", "src/c.rs"),
            result_of("t6", false),
        ]
    }

    #[test]
    fn files_block_ranks_written_over_edited_over_read() {
        let block = files_block(&six_call_span()).unwrap();
        assert!(block.contains("- src/a.rs — edited (2×)"), "{block}");
        assert!(block.contains("- src/b.rs — written"), "{block}");
        assert!(block.contains("- src/c.rs — read"), "{block}");
    }

    #[test]
    fn files_block_drops_calls_whose_result_errored() {
        let span = vec![
            call("t1", "edit", "src/a.rs"),
            result_of("t1", true),
            call("t2", "read", "src/b.rs"),
            result_of("t2", false),
            // No result at all (the fold caught it in flight): not a touch.
            call("t3", "write", "src/c.rs"),
        ];
        assert_eq!(files_block(&span).unwrap(), "- src/b.rs — read");
    }

    #[test]
    fn files_block_keeps_first_touch_order() {
        let block = files_block(&six_call_span()).unwrap();
        let a = block.find("src/a.rs").unwrap();
        let b = block.find("src/b.rs").unwrap();
        let c = block.find("src/c.rs").unwrap();
        assert!(a < b && b < c, "{block}");
    }

    #[test]
    fn files_block_caps_at_sixty_four_and_counts_the_rest() {
        let mut span = Vec::new();
        for i in 0..70 {
            span.push(call(&format!("t{i}"), "read", &format!("f{i:03}.rs")));
            span.push(result_of(&format!("t{i}"), false));
        }
        let block = files_block(&span).unwrap();
        assert_eq!(block.lines().count(), FILES_BLOCK_MAX + 1);
        assert!(block.ends_with("- … and 6 more (see recall)"), "{block}");
        assert!(block.contains("f063.rs") && !block.contains("f064.rs"));
    }

    #[test]
    fn files_block_ignores_bash_glob_grep_and_unknown_tools() {
        let span = vec![
            Item::Assistant {
                blocks: vec![
                    json!({"type": "tool_use", "id": "t1", "name": "bash", "input": {"command": "echo x > out.txt"}}),
                    json!({"type": "tool_use", "id": "t2", "name": "glob", "input": {"pattern": "*.rs", "path": "src"}}),
                    json!({"type": "tool_use", "id": "t3", "name": "grep", "input": {"pattern": "fn", "path": "src"}}),
                    json!({"type": "tool_use", "id": "t4", "name": "mcp_reader", "input": {"path": "x"}}),
                ],
                model: None,
            },
            Item::ToolResults {
                results: ["t1", "t2", "t3", "t4"]
                    .iter()
                    .map(|id| ToolResultItem {
                        tool_use_id: (*id).into(),
                        content: "ok".into(),
                        is_error: false,
                    })
                    .collect(),
            },
        ];
        assert_eq!(files_block(&span), None);
    }

    #[test]
    fn files_block_is_none_for_a_span_with_no_touches() {
        let span = vec![Item::User {
            text: "hi".into(),
            synthetic: None,
            images: Vec::new(),
        }];
        assert_eq!(files_block(&span), None);
        assert_eq!(files_block::<Item>(&[]), None);
    }

    #[test]
    fn files_block_is_byte_stable() {
        let golden = "- src/a.rs — edited (2×)\n- src/b.rs — written\n- src/c.rs — read";
        assert_eq!(files_block(&six_call_span()).unwrap(), golden);
        assert_eq!(files_block(&six_call_span()), files_block(&six_call_span()));
    }

    #[test]
    fn summarize_prompt_carries_the_files_block_after_the_transcript() {
        let prompt = summarize_prompt(&six_call_span(), Some("- step one"), None);
        let transcript = prompt.find("Transcript to compress").unwrap();
        let files = prompt.find(FILES_BLOCK_INTRO).unwrap();
        let plan = prompt.find("The session's plan").unwrap();
        assert!(transcript < files && files < plan, "{prompt}");
        assert!(prompt.contains("- src/b.rs — written"));
        // No touches, no block.
        let none = summarize_prompt(
            &[Item::User {
                text: "hi".into(),
                synthetic: None,
                images: Vec::new(),
            }],
            None,
            None,
        );
        assert!(!none.contains(FILES_BLOCK_INTRO));
    }

    const BLOCK: &str = "- src/a.rs — edited (2×)\n- src/b.rs — written";

    #[test]
    fn enforce_files_replaces_a_files_section_missing_a_path() {
        let digest = "GOAL: g\nSTATE: s\nFILES: src/a.rs edited\n- and prose\nNEXT: n";
        let out = enforce_files(digest, Some(BLOCK));
        assert_eq!(
            out,
            "GOAL: g\nSTATE: s\nFILES:\n- src/a.rs — edited (2×)\n- src/b.rs — written\nNEXT: n"
        );
        // Case-insensitive header, FILES last: the section runs to the end.
        let out = enforce_files("GOAL: g\nfiles: nothing", Some(BLOCK));
        assert_eq!(
            out,
            "GOAL: g\nFILES:\n- src/a.rs — edited (2×)\n- src/b.rs — written"
        );
    }

    #[test]
    fn enforce_files_leaves_a_complete_section_alone() {
        let digest = "GOAL: g\nFILES: touched src/a.rs (two edits) and wrote src/b.rs\nNEXT: n";
        assert_eq!(enforce_files(digest, Some(BLOCK)), digest);
        assert_eq!(enforce_files(digest, None), digest, "no block, no change");
        // Two FILES lines: the first is the section; the second is prose to us.
        let twice = "FILES: src/a.rs src/b.rs\nFILES: again\nNEXT: n";
        assert_eq!(enforce_files(twice, Some(BLOCK)), twice);
    }

    #[test]
    fn enforce_files_adds_the_section_when_absent() {
        let out = enforce_files("GOAL: g\nNEXT: n", Some(BLOCK));
        assert_eq!(
            out,
            "GOAL: g\nFILES:\n- src/a.rs — edited (2×)\n- src/b.rs — written\nNEXT: n"
        );
        let out = enforce_files("GOAL: g\nSTATE: s", Some(BLOCK));
        assert_eq!(
            out,
            "GOAL: g\nSTATE: s\nFILES:\n- src/a.rs — edited (2×)\n- src/b.rs — written"
        );
    }

    fn user(text: &str) -> Item {
        Item::User {
            text: text.into(),
            synthetic: None,
            images: Vec::new(),
        }
    }

    /// A folded image-bearing item digests as text only: the inline
    /// `[Image #N]` marker survives, the base64 never reaches the summarize
    /// call (which must stay far smaller than the window being compacted).
    #[test]
    fn summarize_prompt_renders_image_items_text_only() {
        let items = vec![Item::User {
            text: "look at [Image #1] please".into(),
            synthetic: None,
            images: vec![hotl_types::UserImage {
                media_type: "image/png".into(),
                data: "QkFTRTY0UEFZTE9BRA==".repeat(100).into(),
            }],
        }];
        let prompt = summarize_prompt(&items, None, None);
        assert!(prompt.contains("[user] look at [Image #1] please"));
        assert!(
            !prompt.contains("QkFTRTY0"),
            "base64 leaked into the digest"
        );
    }
    fn assistant(text: &str) -> Item {
        Item::Assistant {
            blocks: vec![json!({"type":"text","text":text})],
            model: None,
        }
    }
    fn results(content: &str) -> Item {
        Item::ToolResults {
            results: vec![ToolResultItem {
                tool_use_id: "t".into(),
                content: content.into(),
                is_error: false,
            }],
        }
    }

    /// History written before steers were held can hold a user item between an
    /// assistant turn and its results. Cutting there would strand the results
    /// permanently, so that boundary is not offered.
    #[test]
    fn tail_never_starts_where_it_would_strand_results() {
        let items = vec![
            user("start"),
            assistant("calling"),
            user("a steer that landed in the gap"),
            results(&"x".repeat(3000)),
            assistant("done"),
        ];
        let plan = plan(&items, 10, usize::MAX).expect("plan");
        assert_ne!(plan.kept_from, 2, "that cut orphans the results");
        let tail = &items[plan.kept_from..];
        assert!(
            !matches!(tail.first(), Some(Item::ToolResults { .. })),
            "and the tail itself never opens on results"
        );
    }

    #[test]
    fn tail_never_starts_at_tool_results() {
        let items = vec![
            user("start"),
            assistant("calling"),
            results(&"x".repeat(3000)),
            assistant("calling again"),
            results(&"y".repeat(3000)),
        ];
        // Tiny budget: even the minimal tail exceeds it — the plan must still
        // pick a clean boundary (the last assistant), never the results item.
        let plan = plan(&items, 10, usize::MAX).expect("plan");
        assert_eq!(plan.kept_from, 3);
        assert!(matches!(items[plan.kept_from], Item::Assistant { .. }));
    }

    #[test]
    fn generous_budget_keeps_more_history() {
        let items = vec![user("a"), assistant("b"), user("c"), assistant("d")];
        let plan = plan(&items, 10_000, usize::MAX).expect("plan");
        // Everything after the first foldable position fits: keep from index 1.
        assert_eq!(plan.kept_from, 1);
    }

    #[test]
    fn prefix_is_preserved_and_nothing_to_fold_is_none() {
        let items = vec![
            Item::User {
                text: "<project-instructions>…</project-instructions>".into(),
                synthetic: Some(SyntheticReason::ProjectInstructions),
                images: Vec::new(),
            },
            user("only prompt"),
        ];
        // Only boundary candidates strictly after the prompt exist — none do.
        assert_eq!(plan(&items, 10, usize::MAX), None);

        let with_history = {
            let mut v = items.clone();
            v.push(assistant("did things"));
            v.push(user("more"));
            v.push(assistant("done"));
            v
        };
        let p = plan(&with_history, 10, usize::MAX).expect("plan");
        assert_eq!(p.prefix_end, 1, "instructions stay out of the fold");
        let digest = [digest_item("GOAL: test")];
        let with_history: Vec<std::sync::Arc<Item>> =
            with_history.into_iter().map(std::sync::Arc::new).collect();
        let applied = apply(&with_history, &p, &digest, &[]);
        assert!(matches!(
            *applied[0],
            Item::User {
                synthetic: Some(SyntheticReason::ProjectInstructions),
                ..
            }
        ));
        assert!(matches!(
            *applied[1],
            Item::User {
                synthetic: Some(SyntheticReason::CompactionSummary),
                ..
            }
        ));
    }

    #[test]
    fn a_seed_that_starts_with_environment_is_kept_whole() {
        let env = crate::environment(std::path::Path::new("/w"), "m", "2026-12-02");
        let orientation =
            crate::workspace_orientation(Some("main"), Some(&[]), &[], &["src/".into()])
                .expect("item");
        let memory = Item::User {
            text: "<memory>prefer small commits</memory>".into(),
            synthetic: Some(SyntheticReason::Memory),
            images: Vec::new(),
        };
        let instructions = Item::User {
            text: "<project-instructions>never push</project-instructions>".into(),
            synthetic: Some(SyntheticReason::ProjectInstructions),
            images: Vec::new(),
        };
        let items: Vec<std::sync::Arc<Item>> = vec![
            env,
            orientation,
            memory,
            instructions,
            user("one"),
            assistant("did one"),
            user("two"),
            assistant("did two"),
        ]
        .into_iter()
        .map(std::sync::Arc::new)
        .collect();
        let p = plan(&items, 10, usize::MAX).expect("plan");
        assert_eq!(p.prefix_end, 4);
        let applied = apply(&items, &p, &[digest_item("GOAL: test")], &[]);
        for (kept, seed) in applied.iter().zip(&items).take(4) {
            assert_eq!(
                serde_json::to_string(&**kept).unwrap(),
                serde_json::to_string(&**seed).unwrap()
            );
        }
    }

    #[test]
    fn the_plan_folds_past_an_over_budget_image_tail_even_when_tokens_fit() {
        // Three user turns, each carrying an image; tokens are trivial, so only
        // the byte budget can move `kept_from`.
        let img = |n: &str| hotl_types::UserImage {
            media_type: "image/png".into(),
            data: n.repeat(4).into(),
        };
        let items = vec![
            Item::System { text: "sys".into() },
            Item::User {
                text: "a".into(),
                synthetic: None,
                images: vec![img("A")],
            },
            Item::User {
                text: "b".into(),
                synthetic: None,
                images: vec![img("B")],
            },
            Item::User {
                text: "c".into(),
                synthetic: None,
                images: vec![img("C")],
            },
        ];
        // A budget that admits one image but not two.
        let p = plan(&items, u64::MAX, 4).expect("a boundary exists");
        assert_eq!(p.kept_from, 3, "the tail must shrink to the last image");
        // With room for everything, the tail stays as wide as the tokens allow.
        let p = plan(&items, u64::MAX, usize::MAX).expect("a boundary exists");
        assert_eq!(p.kept_from, 2);
    }

    #[test]
    fn a_minimal_tail_can_still_exceed_the_image_budget() {
        let img = |n: &str| hotl_types::UserImage {
            media_type: "image/png".into(),
            data: n.repeat(4).into(),
        };
        let items = vec![
            assistant("calling"),
            results("tool output"),
            Item::User {
                text: "two pictures".into(),
                synthetic: None,
                images: vec![img("A"), img("B")],
            },
        ];
        let p = plan(&items, u64::MAX, 4).expect("the fallback still returns a plan");
        assert_eq!(p.kept_from, 2);
        assert!(
            crate::tokens::image_b64_bytes(&items[p.kept_from..]) > 4,
            "the returned tail is still over budget"
        );
        let stranding = vec![
            assistant("calling"),
            Item::User {
                text: "s1".into(),
                synthetic: None,
                images: vec![img("A")],
            },
            Item::User {
                text: "s2".into(),
                synthetic: None,
                images: vec![img("B")],
            },
            results("tool output"),
        ];
        assert_eq!(plan(&stranding, u64::MAX, 4), None);
    }

    #[test]
    fn summarize_prompt_clips_results() {
        // Ten results: the oldest are clipped hard, so the whole prompt stays
        // far under what an unclipped pair of 5KB results would cost.
        let mut folded = vec![user("goal")];
        folded.extend((0..10).map(|_| results(&"z".repeat(5_000))));
        let prompt = summarize_prompt(&folded, None, None);
        assert!(prompt.len() < 20_000, "{}", prompt.len());
        assert!(prompt.contains("[user] goal"));
    }

    /// 0066: the focus paragraph lands after the plan; blank is nothing.
    #[test]
    fn summarize_prompt_appends_the_focus_after_the_plan() {
        let folded = vec![user("goal")];
        let prompt = summarize_prompt(&folded, Some("- step one"), Some("the auth refactor"));
        let plan_at = prompt.find("The session's plan:").unwrap();
        let focus_at = prompt
            .find("The user asked this fold to keep one thing in focus:")
            .unwrap();
        assert!(plan_at < focus_at);
        assert!(prompt.contains("\n\nthe auth refactor\n\n"));
        assert!(prompt
            .trim_end()
            .ends_with("still apply to everything else."));
    }

    #[test]
    fn an_empty_or_blank_focus_adds_nothing() {
        let folded = vec![user("goal")];
        let none = summarize_prompt(&folded, None, None);
        assert_eq!(summarize_prompt(&folded, None, Some("  ")), none);
        assert_eq!(summarize_prompt(&folded, None, Some("")), none);
        assert!(!none.contains("keep one thing in focus"));
    }

    #[test]
    fn normalize_focus_trims_and_bounds() {
        assert_eq!(normalize_focus("  x "), Ok(Some("x".into())));
        assert_eq!(normalize_focus(""), Ok(None));
        assert_eq!(normalize_focus("   "), Ok(None));
        assert!(normalize_focus(&"y".repeat(FOCUS_MAX)).is_ok());
        assert!(normalize_focus(&"y".repeat(FOCUS_MAX + 1)).is_err());
    }

    #[test]
    fn summarize_prompt_clips_recent_results_at_2048_and_older_at_600() {
        // Twelve results, each distinct and oversized: the last 8 keep 2048
        // bytes, the first 4 keep 600.
        let mut folded = vec![user("goal")];
        for n in 0..12 {
            folded.push(results(&format!("R{n}:{}", "z".repeat(5_000))));
        }
        let prompt = summarize_prompt(&folded, None, None);
        let lines: Vec<&str> = prompt
            .lines()
            .filter(|l| l.starts_with("[tool result] "))
            .collect();
        assert_eq!(lines.len(), 12);
        let body = |l: &str| l.trim_start_matches("[tool result] ").len();
        for (n, line) in lines.iter().enumerate() {
            let expected = if n < 4 {
                RESULT_CLIP
            } else {
                RESULT_CLIP_RECENT
            };
            assert_eq!(body(line), expected, "result {n}: {}", &line[..40]);
        }
    }

    fn write_call(id: &str, content: &str) -> Item {
        Item::Assistant {
            blocks: vec![json!({
                "type": "tool_use",
                "id": id,
                "name": "write",
                "input": {"path": "big.txt", "content": content}
            })],
            model: None,
        }
    }

    fn tool_call_line<'a>(prompt: &'a str, id_marker: &str) -> &'a str {
        prompt
            .lines()
            .find(|l| l.starts_with("[tool call] write(") && l.contains(id_marker))
            .expect("the call is rendered")
    }

    #[test]
    fn a_large_write_input_is_clipped_in_the_summarize_transcript() {
        let mut folded = vec![
            user("goal"),
            write_call("old", &format!("OLD{}", "w".repeat(200_000))),
            result_of("old", false),
        ];
        for n in 0..RECENT_RESULTS {
            folded.push(call(&format!("r{n}"), "read", "src/a.rs"));
            folded.push(result_of(&format!("r{n}"), false));
        }
        folded.push(write_call("new", &format!("NEW{}", "n".repeat(200_000))));
        folded.push(result_of("new", false));
        let prompt = summarize_prompt(&folded, None, None);
        let old = tool_call_line(&prompt, "OLD");
        assert!(old.len() < 1024, "{}", old.len());
        assert!(old.ends_with(" more bytes])"), "{old}");
        let new = tool_call_line(&prompt, "NEW");
        assert!(new.len() > RESULT_CLIP_RECENT, "{}", new.len());
        assert!(new.len() < RESULT_CLIP_RECENT + 100, "{}", new.len());
        assert!(new.ends_with(" more bytes])"), "{new}");
        assert!(prompt.len() < 40_000, "{}", prompt.len());
    }

    #[test]
    fn a_tool_input_at_the_clip_size_or_with_wide_characters_clips_cleanly() {
        let rendered = |text: &str| {
            let items = vec![Item::Assistant {
                blocks: vec![json!({"type": "tool_use", "id": "x", "name": "bash", "input": text})],
                model: None,
            }];
            render_transcript(&items)
        };
        let exact = "a".repeat(RESULT_CLIP - 2);
        assert_eq!(rendered(&exact), format!("[tool call] bash(\"{exact}\")\n"));
        let wide = rendered(&"é".repeat(RESULT_CLIP));
        assert!(wide.contains("… ["), "{wide}");
        let over = "a".repeat(RESULT_CLIP);
        assert!(rendered(&over).ends_with("… [2 more bytes])\n"));
    }

    fn injected(reason: SyntheticReason, text: &str) -> Item {
        Item::User {
            text: text.into(),
            synthetic: Some(reason),
            images: Vec::new(),
        }
    }

    #[test]
    fn an_earlier_summary_longer_than_2kb_reaches_the_summarizer_whole() {
        let summary = format!(
            "GOAL: g\nFILES:\n{}\nNEXT: n",
            (0..64)
                .map(|n| format!("- src/module_{n:02}/a_long_file_name.rs — edited"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let digest = digest_item(&summary);
        let Item::User { text, .. } = &digest else {
            unreachable!()
        };
        assert!(text.len() > RESULT_CLIP_RECENT);
        let folded = vec![digest.clone(), user("go on"), assistant("ok")];
        let prompt = summarize_prompt(&folded, None, None);
        assert!(prompt.contains(&format!("[user (injected)] {text}\n")));
        assert!(!prompt.contains("more bytes]"));
    }

    #[test]
    fn a_steer_longer_than_2kb_reaches_the_summarizer_whole() {
        let steer = format!("STEER{}", "s".repeat(5_000));
        let folded = vec![
            user("go"),
            injected(SyntheticReason::Steer, &steer),
            assistant("ok"),
        ];
        let prompt = summarize_prompt(&folded, None, None);
        assert!(prompt.contains(&format!("[user (injected)] {steer}\n")));
    }

    #[test]
    fn an_injected_reminder_longer_than_2kb_is_still_clipped() {
        let reminder = format!("REM{}", "r".repeat(5_000));
        let folded = vec![
            user("go"),
            injected(SyntheticReason::SystemReminder, &reminder),
        ];
        let prompt = summarize_prompt(&folded, None, None);
        let line = prompt
            .lines()
            .find(|l| l.starts_with("[user (injected)] REM"))
            .expect("rendered");
        let cut = reminder.len() - RESULT_CLIP_RECENT;
        assert!(line.ends_with(&format!("… [{cut} more bytes]")), "{line}");
    }

    #[test]
    fn each_kind_of_injected_item_is_clipped_or_kept_whole_on_purpose() {
        use SyntheticReason as R;
        let long = "q".repeat(5_000);
        let kept_whole = [
            R::Steer,
            R::CompactionSummary,
            R::ProjectInstructions,
            R::Memory,
            R::SubdirInstructions,
        ];
        let clipped = [
            R::SystemReminder,
            R::SubagentResult,
            R::DoomLoopNudge,
            R::RetryFeedback,
            R::Moim,
            R::Todos,
            R::Environment,
            R::GoalGuidance,
            R::Misprediction,
            R::SkillHint,
            R::BackgroundJob,
            R::ShellCommand,
            R::Unknown,
        ];
        for reason in kept_whole {
            let prompt = render_transcript(&[injected(reason, &long)]);
            assert!(!prompt.contains("more bytes]"), "{reason:?} was cut");
        }
        for reason in clipped {
            let prompt = render_transcript(&[injected(reason, &long)]);
            assert!(prompt.contains("more bytes]"), "{reason:?} was not cut");
        }
    }

    #[test]
    fn real_user_text_is_never_clipped() {
        let long = "u".repeat(50_000);
        let injected = Item::User {
            text: format!("INJ{}", "i".repeat(50_000)),
            synthetic: Some(SyntheticReason::SystemReminder),
            images: Vec::new(),
        };
        let folded = vec![user(&long), assistant(&"a".repeat(50_000)), injected];
        let prompt = summarize_prompt(&folded, None, None);
        assert!(prompt.contains(&format!("[user] {long}\n")));
        assert!(prompt.contains(&format!("[assistant] {}\n", "a".repeat(50_000))));
        let line = prompt
            .lines()
            .find(|l| l.starts_with("[user (injected)] INJ"))
            .expect("the injected item is rendered");
        assert!(line.len() < RESULT_CLIP_RECENT + 100, "{}", line.len());
        assert!(line.ends_with(" more bytes]"), "{line}");
    }

    #[test]
    fn a_tail_cannot_start_at_a_user_item_that_sits_before_tool_results() {
        let items = vec![
            user("start"),
            assistant("calling"),
            user("first steer in the gap"),
            user("second steer in the gap"),
            results(&"x".repeat(3000)),
            assistant("done"),
        ];
        assert!(!is_clean_boundary(&items, 2));
        assert!(!is_clean_boundary(&items, 3));
        assert!(is_clean_boundary(&items, 1));
        let plan = plan(&items, 10, usize::MAX).expect("plan");
        assert!(
            plan.kept_from != 2 && plan.kept_from != 3,
            "kept_from {}",
            plan.kept_from
        );
        let generous = super::plan(&items, 100_000, usize::MAX).expect("plan");
        assert_ne!(generous.kept_from, 2);
        assert_ne!(generous.kept_from, 3);
    }

    #[test]
    fn prompt_carries_the_plan_artifact() {
        let folded = vec![user("goal")];
        let plan = "# Plan\n\nDECISIONS\n- keep the ULID, not a hash\n";
        let prompt = summarize_prompt(&folded, Some(plan), None);
        assert!(prompt.contains("keep the ULID, not a hash"), "{prompt}");
        assert!(prompt.contains("The session's plan:"), "{prompt}");
        // No plan, and an empty one, both leave the prompt alone.
        assert!(!summarize_prompt(&folded, None, None).contains("The session's plan"));
        assert!(!summarize_prompt(&folded, Some("  \n"), None).contains("The session's plan"));
    }

    fn reference_plan(items: &[Item], tail_budget: u64, image_budget: usize) -> Option<Plan> {
        let fits = |b: usize| {
            crate::tokens::estimate_items(&items[b..]) <= tail_budget
                && crate::tokens::image_b64_bytes(&items[b..]) <= image_budget
        };
        let prefix_end = preserved_prefix_len(items);
        let boundaries: Vec<usize> = (prefix_end + 1..items.len())
            .filter(|&i| matches!(items[i], Item::User { .. } | Item::Assistant { .. }))
            .filter(|&i| is_clean_boundary(items, i))
            .collect();
        let latest = *boundaries.last()?;
        let mut chosen = latest;
        for &b in boundaries.iter().rev() {
            if fits(b) {
                chosen = b;
            } else if chosen != latest || b != latest {
                break;
            }
        }
        Some(Plan {
            prefix_end,
            kept_from: chosen,
        })
    }

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0 >> 33
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    fn generated_history(rng: &mut Lcg) -> Vec<Item> {
        let mut items = Vec::new();
        for _ in 0..rng.below(5) {
            items.push(match rng.below(4) {
                0 => Item::System { text: "sys".into() },
                n => Item::User {
                    text: "seed ".repeat(rng.below(40) as usize),
                    synthetic: Some(
                        [
                            SyntheticReason::Environment,
                            SyntheticReason::Memory,
                            SyntheticReason::ProjectInstructions,
                        ][n as usize - 1],
                    ),
                    images: Vec::new(),
                },
            });
        }
        for _ in 0..rng.below(40) {
            let text = "word ".repeat(rng.below(80) as usize);
            items.push(match rng.below(7) {
                0 | 1 => user(&text),
                2 => Item::User {
                    text,
                    synthetic: Some(SyntheticReason::Steer),
                    images: Vec::new(),
                },
                3 => Item::User {
                    text,
                    synthetic: None,
                    images: (0..1 + rng.below(2))
                        .map(|_| hotl_types::UserImage {
                            media_type: "image/png".into(),
                            data: "QUJD".repeat(rng.below(16) as usize).into(),
                        })
                        .collect(),
                },
                4 => assistant(&text),
                5 => call("t", "read", &text),
                _ => results(&text),
            });
        }
        items
    }

    const TAIL_BUDGETS: [u64; 7] = [0, 10, 50, 200, 1_000, 5_000, u64::MAX];
    const IMAGE_BUDGETS: [usize; 5] = [0, 4, 32, 100, usize::MAX];

    #[test]
    fn the_single_pass_planner_picks_the_same_boundary() {
        let mut rng = Lcg(0x0090_0017);
        let mut digest: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |v: u64| {
            for b in v.to_le_bytes() {
                digest ^= u64::from(b);
                digest = digest.wrapping_mul(0x0100_0000_01b3);
            }
        };
        let mut planned = 0;
        let mut widened = 0;
        let mut over_budget = 0;
        for case in 0..4_000u64 {
            let items = generated_history(&mut rng);
            let tail_budget = TAIL_BUDGETS[rng.below(TAIL_BUDGETS.len() as u64) as usize];
            let image_budget = IMAGE_BUDGETS[rng.below(IMAGE_BUDGETS.len() as u64) as usize];
            let got = plan(&items, tail_budget, image_budget);
            assert_eq!(
                got,
                reference_plan(&items, tail_budget, image_budget),
                "case {case}: {items:?} tail {tail_budget} image {image_budget}"
            );
            mix(case);
            match got {
                Some(p) => {
                    let minimal = reference_plan(&items, 0, 0).expect("same boundaries");
                    if p.kept_from < minimal.kept_from {
                        widened += 1;
                    }
                    let tail = &items[p.kept_from..];
                    if crate::tokens::estimate_items(tail) > tail_budget
                        || crate::tokens::image_b64_bytes(tail) > image_budget
                    {
                        over_budget += 1;
                    }
                    planned += 1;
                    mix(p.prefix_end as u64);
                    mix(p.kept_from as u64);
                }
                None => mix(u64::MAX),
            }
        }
        assert!(
            widened > 100 && over_budget > 100,
            "{widened} {over_budget}"
        );
        assert_eq!((planned, digest), (RECORDED_PLANNED, RECORDED_DIGEST));
    }

    const RECORDED_PLANNED: u32 = 3718;
    const RECORDED_DIGEST: u64 = 16_427_869_821_590_541_841;

    #[test]
    fn planning_a_long_history_estimates_each_item_once() {
        let mut items = Vec::new();
        for i in 0..10_000 {
            items.push(user(&format!("prompt {i}")));
            items.push(assistant(&format!("answer {i}")));
        }
        let started = std::time::Instant::now();
        let p = plan(&items, u64::MAX, usize::MAX).expect("plan");
        let took = started.elapsed();
        assert_eq!(p.kept_from, 1);
        assert!(took < std::time::Duration::from_secs(2), "{took:?}");
    }
}
