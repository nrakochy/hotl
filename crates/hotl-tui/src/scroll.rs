use crate::app::Scroll;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    Up(usize),
    Down(usize),
    PageUp,
    PageDown,
    Top,
    Bottom,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Viewport {
    pub total_rows: usize,
    pub height: usize,
}

impl Viewport {
    pub fn max_top(self) -> usize {
        self.total_rows.saturating_sub(self.height)
    }
}

pub fn top(scroll: Scroll, viewport: Viewport) -> usize {
    match scroll {
        Scroll::Follow => viewport.max_top(),
        Scroll::Row(row) => row.min(viewport.max_top()),
    }
}

pub fn apply(scroll: Scroll, viewport: Viewport, intent: Intent) -> Scroll {
    let max_top = viewport.max_top();
    if max_top == 0 {
        return Scroll::Follow;
    }
    let page = viewport.height.saturating_sub(1).max(1);
    let current = top(scroll, viewport);
    let down = |n: usize| {
        if current.saturating_add(n) >= max_top {
            Scroll::Follow
        } else {
            Scroll::Row(current + n)
        }
    };
    match intent {
        Intent::Up(n) => Scroll::Row(current.saturating_sub(n)),
        Intent::PageUp => Scroll::Row(current.saturating_sub(page)),
        Intent::Down(n) => down(n),
        Intent::PageDown => down(page),
        Intent::Top => Scroll::Row(0),
        Intent::Bottom => Scroll::Follow,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(total_rows: usize, height: usize) -> Viewport {
        Viewport { total_rows, height }
    }

    #[test]
    fn one_wheel_notch_up_from_the_bottom_moves_three_rows() {
        let v = pane(40, 10);
        assert_eq!(apply(Scroll::Follow, v, Intent::Up(3)), Scroll::Row(27));
    }

    #[test]
    fn page_up_moves_one_pane_less_a_row() {
        let v = pane(100, 10);
        assert_eq!(apply(Scroll::Follow, v, Intent::PageUp), Scroll::Row(81));
        assert_eq!(apply(Scroll::Row(81), v, Intent::PageDown), Scroll::Follow);
        assert_eq!(apply(Scroll::Row(50), v, Intent::PageDown), Scroll::Row(59));
        assert_eq!(
            apply(Scroll::Row(5), pane(9, 1), Intent::PageUp),
            Scroll::Row(4)
        );
    }

    #[test]
    fn scrolling_up_never_passes_row_zero() {
        let v = pane(40, 10);
        assert_eq!(apply(Scroll::Row(2), v, Intent::Up(3)), Scroll::Row(0));
        assert_eq!(apply(Scroll::Row(0), v, Intent::PageUp), Scroll::Row(0));
        assert_eq!(apply(Scroll::Follow, v, Intent::Top), Scroll::Row(0));
    }

    #[test]
    fn scrolling_down_to_the_last_pane_returns_to_follow() {
        let v = pane(40, 10);
        assert_eq!(apply(Scroll::Row(27), v, Intent::Down(3)), Scroll::Follow);
        assert_eq!(apply(Scroll::Row(20), v, Intent::Down(3)), Scroll::Row(23));
        assert_eq!(apply(Scroll::Row(500), v, Intent::Up(3)), Scroll::Row(27));
        assert_eq!(apply(Scroll::Row(3), v, Intent::Bottom), Scroll::Follow);
    }

    #[test]
    fn a_transcript_shorter_than_the_pane_always_follows() {
        for v in [pane(0, 10), pane(7, 10), pane(10, 10)] {
            for intent in [
                Intent::Up(3),
                Intent::Down(3),
                Intent::PageUp,
                Intent::PageDown,
                Intent::Top,
                Intent::Bottom,
            ] {
                assert_eq!(apply(Scroll::Row(4), v, intent), Scroll::Follow);
            }
        }
    }
}
