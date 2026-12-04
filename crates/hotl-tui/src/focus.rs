use crate::app::{is_agent_card, live_plan, State, TranscriptItem};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    ThemePicker,
    Help,
    Modal,
    Search,
    Completion,
    PlanCard,
    BandCursor,
    AgentStream,
    Editor,
}

pub fn focus(state: &State) -> Focus {
    if state.theme_picker.is_some() {
        Focus::ThemePicker
    } else if state.help_open {
        Focus::Help
    } else if state.waiting() {
        Focus::Modal
    } else if state.editor.search_prompt().is_some() {
        Focus::Search
    } else if state.completion.is_some() {
        Focus::Completion
    } else if state.plan_focus && live_plan(state).is_some() {
        Focus::PlanCard
    } else if state.band_cursor.is_some() {
        Focus::BandCursor
    } else if agent_stream_shown(state) {
        Focus::AgentStream
    } else {
        Focus::Editor
    }
}

fn agent_stream_shown(state: &State) -> bool {
    let Some(want) = state.selected_agent.as_deref() else {
        return false;
    };
    state.transcript.iter().any(
        |i| matches!(i, TranscriptItem::Tool { id, name, .. } if is_agent_card(name) && id == want),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modal::{EgressModal, Modal};

    #[test]
    fn the_first_owner_in_the_order_wins() {
        let mut s = State::new(false, "m".into());
        assert_eq!(focus(&s), Focus::Editor);
        s.band_cursor = Some(crate::app::BandRow::Main);
        assert_eq!(focus(&s), Focus::BandCursor);
        s.modals.push_back(Modal::Egress(EgressModal {
            req_id: 1,
            host: "example.com".into(),
            turn_bound: false,
            shown_ms: 0,
        }));
        assert_eq!(focus(&s), Focus::Modal);
        s.help_open = true;
        assert_eq!(focus(&s), Focus::Help);
    }
}
