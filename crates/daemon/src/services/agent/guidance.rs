//! What a sender is told about its message, and a caller about the updates it waits for
//! (upstream `agent-messages/guidance.ts`).
use paseo_protocol::AgentActiveTurnBehavior;

/// Tells what happens to a message and how to change it, from what is known when it is
/// accepted: a provider that can steer may still refuse one steer.
pub(super) fn message(
    behavior: AgentActiveTurnBehavior,
    running: bool,
    can_steer: bool,
    immediate_when_idle: bool,
) -> String {
    const DO_NOT_REPEAT: &str =
        "The follow-up carries this message ahead of it, so do not send this message again.";
    let guidance = match behavior {
        AgentActiveTurnBehavior::Queue if running => {
            let follow_up = if can_steer {
                r#"send a short follow-up with activeTurnBehavior "steer" (it joins the running turn) or "interrupt" (it stops the turn and starts a new one)."#
            } else {
                r#"send a short follow-up with activeTurnBehavior "interrupt" (it stops the turn and starts a new one). This agent's provider cannot steer, so "steer" also waits until the current turn ends."#
            };
            return format!(
                "Queued, not delivered yet. The agent is working and reads your message when its current turn ends. If the message cannot wait, {follow_up} {DO_NOT_REPEAT}"
            );
        }
        AgentActiveTurnBehavior::Queue if !immediate_when_idle => {
            "Queued. The agent is idle, so your message starts a turn in about 2 seconds."
        }
        _ if !running => "The agent is idle, so your message starts a turn now.",
        AgentActiveTurnBehavior::Interrupt => {
            "Interrupting the running turn. A new turn starts with your message."
        }
        _ => {
            "Steering the running turn. The agent reads your message at its next step and keeps working."
        }
    };
    guidance.to_owned()
}

/// How a caller waits for updates. One whose provider cannot steer reads them only when its
/// turn ends, so it must not wait inside that turn.
pub(crate) fn updates(caller_can_steer: bool) -> &'static str {
    if caller_can_steer {
        "Do not poll for status; continue with other work or end your turn until updates arrive."
    } else {
        "Updates reach you when your current turn ends, not before. If you need one sooner, use get_agent_status or get_agent_activity."
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AgentActiveTurnBehavior::{Interrupt, Queue, Steer};

    #[test]
    fn the_sender_learns_how_to_reach_an_agent_that_cannot_be_steered() {
        let waiting = message(Queue, true, false, true);
        assert!(waiting.contains(r#""steer" also waits until the current turn ends."#));
        assert!(!message(Queue, true, true, true).contains("cannot steer"));
        assert!(message(Queue, false, true, false).contains("in about 2 seconds"));
        for behavior in [Queue, Steer, Interrupt] {
            assert!(message(behavior, false, true, true).contains("starts a turn now"));
        }
        assert!(updates(false).contains("when your current turn ends"));
    }
}
