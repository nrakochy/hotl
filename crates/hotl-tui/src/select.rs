//! Mouse drag-selection: geometry and the buffer scrape.
//!
//! A selection is a *screen region*, not a text range. It holds terminal cell
//! coordinates, `view` paints the highlight at those cells, and the copy reads
//! the rendered buffer back — so what is highlighted and what is copied cannot
//! disagree, even while a streaming turn moves text underneath it.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use unicode_width::UnicodeWidthStr;

use crate::wrap::Join;

/// Where the left button went down, and where the pointer is now. Both are
/// absolute terminal cells. `head` moves with every drag event; `anchor` does
/// not move until the next button press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub anchor: (u16, u16),
    pub head: (u16, u16),
}

impl Selection {
    /// A fresh selection at the button-down cell: anchor and head coincide,
    /// so it is empty until the pointer moves.
    pub fn new(col: u16, row: u16) -> Self {
        Selection {
            anchor: (col, row),
            head: (col, row),
        }
    }

    /// A click that never dragged. Copying one of these would clobber the
    /// clipboard every time the user clicked the window, so callers must not.
    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }

    /// `(start, end)` in reading order, so a backwards or upward drag reduces
    /// to the same span as the equivalent forward one. Row dominates: the cell
    /// on the earlier row starts the span whatever its column.
    pub fn ordered(&self) -> ((u16, u16), (u16, u16)) {
        let (ax, ay) = self.anchor;
        let (hx, hy) = self.head;
        if (ay, ax) <= (hy, hx) {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    /// Is this cell inside the selection? The geometry is *flowing*, like a
    /// terminal's own drag-select: the first row runs from the start column to
    /// the right edge, whole rows in between are inside, and the last row stops
    /// at the end column. It is deliberately not a rectangle.
    pub fn contains(&self, col: u16, row: u16) -> bool {
        let ((sx, sy), (ex, ey)) = self.ordered();
        if row < sy || row > ey {
            return false;
        }
        let lo = if row == sy { sx } else { 0 };
        let hi = if row == ey { ex } else { u16::MAX };
        col >= lo && col <= hi
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RowInfo {
    pub join: Join,
    pub text_col: u16,
}

/// The text under a selection, read back out of the rendered buffer.
///
/// Returns empty for an all-whitespace region: callers must not write that to
/// the clipboard.
pub fn region_text(buf: &Buffer, sel: &Selection, pane: Rect, rows: &[RowInfo]) -> String {
    let ((start_col, start_row), (end_col, end_row)) = sel.ordered();
    let area = buf.area;
    let (left, right) = (area.x, area.right().saturating_sub(1));
    let mut out: Vec<(Join, String)> = Vec::new();

    for row in area.y..area.bottom() {
        if row < start_row || row > end_row {
            continue;
        }
        // Flowing, not rectangular: only the first and last rows are bounded
        // by the drag's own columns.
        let first = if row == start_row { start_col } else { left };
        let last = if row == end_row { end_col } else { right };
        let (mut lo, hi) = (first.max(left), last.min(right));
        let info = (row >= pane.y && row < pane.bottom()).then(|| {
            rows.get(usize::from(row - pane.y))
                .copied()
                .unwrap_or_default()
        });
        if let Some(info) = info {
            if lo <= info.text_col {
                lo = info.text_col;
            }
        }
        let mut text = String::new();
        let mut skip = false;
        if lo <= hi {
            for col in lo..=hi {
                if std::mem::take(&mut skip) {
                    continue;
                }
                if let Some(cell) = buf.cell((col, row)) {
                    text.push_str(cell.symbol());
                    skip = cell.symbol().width() == 2;
                }
            }
        }
        let join = info.map_or(Join::Newline, |i| i.join);
        out.push((join, text.trim_end().to_string()));
    }

    // Trailing blank rows would copy as a trailing newline; a selection made
    // entirely of them copies as nothing at all.
    while out.last().is_some_and(|(_, t)| t.is_empty()) {
        out.pop();
    }
    let lead = out.iter().take_while(|(_, t)| t.is_empty()).count();
    let mut joined = String::new();
    for (i, (join, text)) in out.into_iter().skip(lead).enumerate() {
        if i > 0 {
            match join {
                Join::Newline => joined.push('\n'),
                Join::Space if !joined.ends_with(char::is_whitespace) => joined.push(' '),
                Join::Space | Join::None => {}
            }
        }
        joined.push_str(&text);
    }
    joined
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A rendered screen: two transcript rows behind a `gutter = 1` spine
    /// (prose starts at column 3), the input box, and a blank row.
    fn screen() -> Buffer {
        Buffer::with_lines([" | alpha beta", " | gamma", "> input text", ""])
    }

    /// The transcript pane of `screen()` — rows 0 and 1 only.
    fn transcript() -> Rect {
        Rect::new(0, 0, 13, 2)
    }

    /// Column the spine hands prose over at, for `gutter = 1`.
    const TEXT_COL: u16 = 3;

    fn copied(sel: &Selection) -> String {
        let rows = [RowInfo {
            join: Join::Newline,
            text_col: TEXT_COL,
        }; 2];
        region_text(&screen(), sel, transcript(), &rows)
    }

    fn row(join: Join, text_col: u16) -> RowInfo {
        RowInfo { join, text_col }
    }

    fn copy_pane(lines: &[&str], rows: &[RowInfo]) -> String {
        let buf = Buffer::with_lines(lines.iter().copied());
        let pane = Rect::new(0, 0, buf.area.width, rows.len() as u16);
        let sel = drag(0, 0, buf.area.width - 1, buf.area.height - 1);
        region_text(&buf, &sel, pane, rows)
    }

    /// A drag from `(ax, ay)` to `(hx, hy)`.
    fn drag(ax: u16, ay: u16, hx: u16, hy: u16) -> Selection {
        Selection {
            anchor: (ax, ay),
            head: (hx, hy),
        }
    }

    #[test]
    fn a_click_that_never_dragged_is_empty() {
        assert!(Selection::new(4, 2).is_empty());
    }

    #[test]
    fn moving_the_head_one_cell_makes_it_non_empty() {
        assert!(!drag(4, 2, 5, 2).is_empty());
    }

    #[test]
    fn a_single_row_selection_spans_only_the_dragged_columns() {
        let s = drag(3, 1, 6, 1);
        assert!(!s.contains(2, 1), "left of the start column is outside");
        assert!(s.contains(3, 1));
        assert!(s.contains(6, 1));
        assert!(!s.contains(7, 1), "right of the end column is outside");
        assert!(!s.contains(4, 0), "a different row is outside");
    }

    #[test]
    fn the_first_row_of_a_multi_row_selection_runs_to_the_right_edge() {
        let s = drag(5, 1, 2, 3);
        assert!(
            !s.contains(4, 1),
            "left of the start column is still outside"
        );
        assert!(s.contains(5, 1));
        assert!(s.contains(u16::MAX, 1), "the first row has no right bound");
    }

    #[test]
    fn middle_rows_of_a_multi_row_selection_are_entirely_inside() {
        let s = drag(5, 1, 2, 3);
        assert!(s.contains(0, 2));
        assert!(s.contains(u16::MAX, 2));
    }

    #[test]
    fn the_last_row_of_a_multi_row_selection_stops_at_the_end_column() {
        let s = drag(5, 1, 2, 3);
        assert!(s.contains(0, 3), "the last row has no left bound");
        assert!(s.contains(2, 3));
        assert!(!s.contains(3, 3));
        assert!(!s.contains(0, 4), "past the last row is outside");
    }

    #[test]
    fn a_backwards_drag_selects_the_same_span_as_the_forward_one() {
        let forward = drag(3, 1, 6, 1);
        let backward = drag(6, 1, 3, 1);
        for col in 0..9u16 {
            assert_eq!(
                forward.contains(col, 1),
                backward.contains(col, 1),
                "column {col} disagrees"
            );
        }
    }

    #[test]
    fn an_upward_drag_selects_the_same_span_as_the_downward_one() {
        let down = drag(5, 1, 2, 3);
        let up = drag(2, 3, 5, 1);
        for row in 0..5u16 {
            for col in [0u16, 3, 5, 9] {
                assert_eq!(
                    down.contains(col, row),
                    up.contains(col, row),
                    "cell ({col},{row}) disagrees"
                );
            }
        }
    }

    #[test]
    fn ordered_puts_the_earlier_cell_first() {
        assert_eq!(drag(6, 3, 2, 1).ordered(), ((2, 1), (6, 3)));
        assert_eq!(drag(2, 1, 6, 3).ordered(), ((2, 1), (6, 3)));
    }

    #[test]
    fn dragging_a_transcript_row_from_the_left_edge_trims_the_spine() {
        assert_eq!(copied(&drag(0, 0, 12, 0)), "alpha beta");
    }

    #[test]
    fn a_span_starting_right_of_the_text_column_is_not_trimmed() {
        // Column 5 is the `p` of "alpha" — the drag started mid-word and must
        // be honored exactly.
        assert_eq!(copied(&drag(5, 0, 12, 0)), "pha beta");
    }

    #[test]
    fn rows_outside_the_transcript_keep_their_own_columns() {
        // The input box has no spine, so nothing may be shaved off its left.
        assert_eq!(copied(&drag(0, 2, 12, 2)), "> input text");
    }

    #[test]
    fn trailing_padding_cells_are_dropped() {
        // Row 1 is shorter than the buffer, so cells 8..12 are blank padding.
        assert_eq!(copied(&drag(0, 1, 12, 1)), "gamma");
    }

    #[test]
    fn a_whitespace_only_region_copies_nothing() {
        assert_eq!(copied(&drag(0, 3, 12, 3)), "");
    }

    #[test]
    fn rows_join_with_newlines_and_leave_no_trailing_newline() {
        assert_eq!(copied(&drag(3, 0, 12, 1)), "alpha beta\ngamma");
    }

    #[test]
    fn a_span_past_the_buffer_edge_is_clamped() {
        // `contains` reports u16::MAX for every non-final row, and a drag can
        // end past the last column; scraping must not index outside the buffer.
        assert_eq!(copied(&drag(0, 0, 999, 1)), "alpha beta\ngamma");
    }

    #[test]
    fn a_wrapped_line_copies_as_one_line() {
        let text = copy_pane(
            &[" | the quick brown ", " | fox jumps"],
            &[row(Join::Newline, 3), row(Join::Space, 3)],
        );
        assert_eq!(text, "the quick brown fox jumps");
    }

    #[test]
    fn a_long_url_cut_mid_word_copies_with_no_break() {
        let text = copy_pane(
            &[" | see ", " | https://example.c", " | om/a/b"],
            &[
                row(Join::Newline, 3),
                row(Join::Space, 3),
                row(Join::None, 3),
            ],
        );
        assert_eq!(text, "see https://example.com/a/b");
    }

    #[test]
    fn wide_characters_copy_without_added_spaces() {
        let text = copy_pane(
            &[" | 日本語のテキスト", " | > 🦀 ok"],
            &[row(Join::Newline, 3)],
        );
        assert_eq!(text, "日本語のテキスト\n | > 🦀 ok");
    }

    #[test]
    fn a_tool_card_row_copies_without_a_leading_space() {
        let text = copy_pane(
            &[" | prose", "  ✓ Read src/main.rs"],
            &[row(Join::Newline, 3), row(Join::Newline, 4)],
        );
        assert_eq!(text, "prose\nRead src/main.rs");
    }

    #[test]
    fn two_paragraphs_still_copy_with_a_newline_between() {
        let text = copy_pane(
            &[" | first one ", " | wraps", " |", " | second"],
            &[
                row(Join::Newline, 3),
                row(Join::Space, 3),
                row(Join::Newline, 3),
                row(Join::Newline, 3),
            ],
        );
        assert_eq!(text, "first one wraps\n\nsecond");
    }

    #[test]
    fn blank_rows_above_the_first_text_are_not_copied() {
        let text = copy_pane(&["", " | text"], &[row(Join::Newline, 3); 2]);
        assert_eq!(text, "text");
    }
}
