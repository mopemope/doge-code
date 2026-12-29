//! Select assistant text from retained agent history for MCP and handoffs.

use dgc_protocol::event::{AgentEvent, EventKind, TurnOutcome};
use dgc_protocol::ids::TurnId;

/// Answer identity must come from the very same candidate as the text.
pub fn completed_with_id(events: &[AgentEvent], max_bytes: usize) -> Option<(TurnId, String)> {
    let turn = select(events, false)?;
    Some((turn.first()?.turn_id.clone()?, render(turn, max_bytes)))
}

/// Report the latest attempt independently from the last successful answer.
/// Never reach back through a missing start, gap or a new input for a result.
pub fn latest_turn(events: &[AgentEvent]) -> Option<(TurnId, Option<TurnOutcome>)> {
    let start = events
        .iter()
        .rposition(|e| matches!(e.kind, EventKind::TurnStarted))?;
    let tail = &events[start..];
    let first = &tail[0];
    let id = first.turn_id.clone()?;
    if tail
        .windows(2)
        .any(|w| w[0].seq.checked_add(1) != Some(w[1].seq))
        || tail.iter().any(|e| {
            e.agent_id != first.agent_id
                || (e.turn_id.is_some() && e.turn_id != first.turn_id)
                || matches!(
                    e.kind,
                    EventKind::StateChanged {
                        state: dgc_protocol::model::AgentState::Starting
                    }
                )
                || (matches!(e.kind, EventKind::UserMessage { .. }) && e.turn_id.is_none())
        })
    {
        return None;
    }
    let mut result = None;
    for e in tail {
        if let EventKind::TurnCompleted { outcome, .. } = e.kind {
            if result.is_some() || e.turn_id != first.turn_id {
                return None;
            }
            result = Some(outcome);
        }
    }
    Some((id, result))
}

/// Return the newest clean, successful answer within the supplied pages.
/// The caller may need to fetch an earlier page to find the turn start.
pub fn last_completed(events: &[AgentEvent], max_bytes: usize) -> Option<String> {
    completed_with_id(events, max_bytes).map(|(_, text)| text)
}

/// Handoffs also support old, untagged answer fragments without a completion
/// marker. The handoff builder strips controls before taking the answer tail.
pub(crate) fn for_handoff(events: &[AgentEvent]) -> String {
    select(events, true).map_or_else(String::new, |turn| render(turn, usize::MAX))
}

fn select(mut events: &[AgentEvent], allow_legacy_fragment: bool) -> Option<&[AgentEvent]> {
    while !events.is_empty() {
        let start = events
            .iter()
            .rposition(|e| matches!(e.kind, EventKind::TurnStarted));
        let (older, candidate) = events.split_at(start.unwrap_or(0));
        events = older;
        // Errors after a completion belong outside this turn.
        let turn = candidate
            .split_inclusive(|e| matches!(e.kind, EventKind::TurnCompleted { .. }))
            .next()?;
        let first = turn.first()?;
        let legacy = allow_legacy_fragment && first.turn_id.is_none();
        if start.is_none() && !legacy {
            break;
        }
        // emit_turn_start writes the new prompt's chunks before TurnStarted.
        // They do not belong to a preceding untagged answer.
        while first.turn_id.is_some()
            && let Some((message, rest)) = events.split_last()
            && message.agent_id == first.agent_id
            && message.turn_id == first.turn_id
            && matches!(message.kind, EventKind::UserMessage { .. })
        {
            events = rest;
        }
        match turn.last()?.kind {
            EventKind::TurnCompleted {
                outcome: TurnOutcome::Succeeded,
                ..
            } => {}
            EventKind::TurnCompleted { .. } => continue,
            _ if legacy => {}
            _ => continue,
        }
        // A missing or mismatched event could hide a failure, a rate limit,
        // or the boundary between two different answers.
        if turn
            .windows(2)
            .any(|pair| pair[0].seq.checked_add(1) != Some(pair[1].seq))
            || turn.iter().any(|e| {
                e.agent_id != first.agent_id
                    || e.turn_id != first.turn_id
                    || matches!(
                        e.kind,
                        EventKind::RateLimited { .. } | EventKind::Error { .. }
                    )
            })
        {
            continue;
        }
        if turn
            .iter()
            .any(|e| matches!(&e.kind, EventKind::AssistantText { text, .. } if !text.is_empty()))
        {
            return Some(turn);
        }
    }
    None
}

fn render(turn: &[AgentEvent], max_bytes: usize) -> String {
    let mut answer = String::new();
    let mut finished_block = false;
    for event in turn {
        if let EventKind::AssistantText { text, final_ } = &event.kind {
            if finished_block {
                answer.push('\n');
            }
            let end = text.floor_char_boundary(max_bytes - answer.len());
            answer.push_str(&text[..end]);
            if end < text.len() || answer.len() == max_bytes {
                break;
            }
            finished_block = *final_;
        }
    }
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answer_outcome_handoff_keeps_legacy_text_before_a_tagged_prompt() {
        use dgc_protocol::ids::{AgentId, TurnId};
        use dgc_protocol::model::SendBehavior;

        let agent_id = AgentId::generate();
        let turn_id = TurnId::generate();
        let event = |seq, kind| AgentEvent {
            agent_id: agent_id.clone(),
            turn_id: (seq >= 3).then(|| turn_id.clone()),
            seq,
            at: String::new(),
            kind,
        };
        let prompt = || EventKind::UserMessage {
            text: "next".into(),
            behavior: SendBehavior::Queue,
        };
        let history = [
            event(1, EventKind::TurnStarted),
            event(
                2,
                EventKind::AssistantText {
                    text: "legacy".into(),
                    final_: true,
                },
            ),
            event(3, prompt()),
            event(4, prompt()),
            event(5, EventKind::TurnStarted),
            event(
                6,
                EventKind::AssistantText {
                    text: "draft".into(),
                    final_: true,
                },
            ),
            event(
                7,
                EventKind::TurnCompleted {
                    outcome: TurnOutcome::Failed,
                    usage: None,
                },
            ),
        ];
        assert_eq!(for_handoff(&history), "legacy");
        assert_eq!(last_completed(&history, 128), None);
    }

    #[test]
    fn answer_outcome_mcp_requires_one_contiguous_turn() {
        use dgc_protocol::ids::{AgentId, TurnId};

        let start = AgentEvent {
            agent_id: AgentId::generate(),
            turn_id: Some(TurnId::generate()),
            seq: 1,
            at: String::new(),
            kind: EventKind::TurnStarted,
        };
        let mut turn = [
            start.clone(),
            AgentEvent {
                seq: 2,
                kind: EventKind::AssistantText {
                    text: "answer".into(),
                    final_: true,
                },
                ..start.clone()
            },
            AgentEvent {
                seq: 3,
                kind: EventKind::TurnCompleted {
                    outcome: TurnOutcome::Succeeded,
                    usage: None,
                },
                ..start
            },
        ];
        assert_eq!(last_completed(&turn, 128).as_deref(), Some("answer"));
        turn[2].seq = 4;
        assert_eq!(last_completed(&turn, 128), None);
        turn[2].seq = 3;
        turn[1].turn_id = Some(TurnId::generate());
        assert_eq!(last_completed(&turn, 128), None);
    }
}
