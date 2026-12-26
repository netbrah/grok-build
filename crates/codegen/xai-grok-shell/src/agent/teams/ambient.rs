//! Deterministic, zero-LLM Ambient wake/defer triage for inbound team mailbox events.
//!
//! Classifies inbound mail into [`AmbientDecision::WakeNow`], [`AmbientDecision::DeferQueued`],
//! [`AmbientDecision::DropSuperseded`], or [`AmbientDecision::ExplicitlyRejected`]:
//! - Suppresses self-loops (`sender == recipient`).
//! - Always rejects `Draining` or `TornDown` recipients with `ExplicitlyRejected` (zero wake).
//! - Coalesces bursty non-urgent notifications while a worker turn is already active.
//! - Wakes an `IdleParked` worker only when `trigger_turn == true` or explicit `WakeWorker` mode applies.

use super::TeamMemberState;

/// Delivery urgency mode carried by an inbound team mailbox event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AmbientDeliveryMode {
    /// Ordinary informational notification (`send_message`, does not wake parked workers).
    #[default]
    Notify,
    /// Explicit follow-up / wake (`followup_task` or explicit wake request).
    WakeWorker,
    /// Urgent control/escalation mail that must never be coalesced away.
    Urgent,
}

/// Deterministic input to the zero-LLM Ambient triage evaluator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmbientTriageInput<'a> {
    pub sender_id: &'a str,
    pub recipient_id: &'a str,
    pub recipient_state: TeamMemberState,
    pub recipient_active_turns: u32,
    pub recipient_muted: bool,
    pub trigger_turn: bool,
    pub delivery_mode: AmbientDeliveryMode,
    /// Number of already-queued unread non-urgent `Notify` messages from `sender_id` to `recipient_id`.
    pub pending_non_urgent_from_sender: usize,
    /// True when the incoming `Notify` message carries an identical body to the latest queued non-urgent item.
    pub supersedes_pending_notify: bool,
}

/// Output of the deterministic Ambient triage rule evaluator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmbientDecision {
    /// Wake an `IdleParked` worker or deliver live immediately.
    WakeNow,
    /// Append durably to the recipient's bounded FIFO mailbox without starting/waking a turn.
    DeferQueued,
    /// Suppress a self-loop or redundant bursty non-urgent ping already represented in the queue.
    DropSuperseded { reason: &'static str },
    /// Explicitly reject delivery (recipient is `Draining` or `TornDown`) with zero silent drop.
    ExplicitlyRejected { reason: &'static str },
}

/// Deterministic zero-LLM rule evaluator for inbound team mailbox events.
pub fn triage_inbound_event(input: &AmbientTriageInput<'_>) -> AmbientDecision {
    if input.sender_id == input.recipient_id {
        return AmbientDecision::DropSuperseded {
            reason: "self_loop_suppressed",
        };
    }

    match input.recipient_state {
        TeamMemberState::Draining => {
            return AmbientDecision::ExplicitlyRejected {
                reason: "recipient_draining",
            };
        }
        TeamMemberState::TornDown => {
            return AmbientDecision::ExplicitlyRejected {
                reason: "recipient_torn_down",
            };
        }
        TeamMemberState::Running | TeamMemberState::IdleParked => {}
    }

    if input.recipient_muted && input.delivery_mode != AmbientDeliveryMode::Urgent {
        return AmbientDecision::DeferQueued;
    }

    if input.recipient_state == TeamMemberState::IdleParked {
        if input.trigger_turn
            || matches!(
                input.delivery_mode,
                AmbientDeliveryMode::WakeWorker | AmbientDeliveryMode::Urgent
            )
        {
            return AmbientDecision::WakeNow;
        }
        return AmbientDecision::DeferQueued;
    }

    // Recipient is Running.
    if input.recipient_active_turns > 0 {
        if input.delivery_mode == AmbientDeliveryMode::Notify && !input.trigger_turn {
            if input.supersedes_pending_notify && input.pending_non_urgent_from_sender > 0 {
                return AmbientDecision::DropSuperseded {
                    reason: "coalesced_duplicate_non_urgent_burst",
                };
            }
            return AmbientDecision::DeferQueued;
        }
        if input.delivery_mode == AmbientDeliveryMode::Urgent {
            return AmbientDecision::WakeNow;
        }
        return AmbientDecision::DeferQueued;
    }

    if input.trigger_turn
        || matches!(
            input.delivery_mode,
            AmbientDeliveryMode::WakeWorker | AmbientDeliveryMode::Urgent
        )
    {
        AmbientDecision::WakeNow
    } else {
        AmbientDecision::DeferQueued
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_input() -> AmbientTriageInput<'static> {
        AmbientTriageInput {
            sender_id: "root",
            recipient_id: "worker-1",
            recipient_state: TeamMemberState::Running,
            recipient_active_turns: 0,
            recipient_muted: false,
            trigger_turn: false,
            delivery_mode: AmbientDeliveryMode::Notify,
            pending_non_urgent_from_sender: 0,
            supersedes_pending_notify: false,
        }
    }

    #[test]
    fn self_loops_are_suppressed_and_draining_or_torn_down_are_explicitly_rejected() {
        let mut self_loop = base_input();
        self_loop.sender_id = "worker-1";
        assert!(matches!(
            triage_inbound_event(&self_loop),
            AmbientDecision::DropSuperseded {
                reason: "self_loop_suppressed"
            }
        ));

        for (state, expected_reason) in [
            (TeamMemberState::Draining, "recipient_draining"),
            (TeamMemberState::TornDown, "recipient_torn_down"),
        ] {
            let mut input = base_input();
            input.recipient_state = state;
            input.trigger_turn = true;
            input.delivery_mode = AmbientDeliveryMode::Urgent;
            assert_eq!(
                triage_inbound_event(&input),
                AmbientDecision::ExplicitlyRejected {
                    reason: expected_reason
                }
            );
        }
    }

    #[test]
    fn idle_parked_wakes_only_on_trigger_turn_or_wake_worker_mode() {
        let mut passive = base_input();
        passive.recipient_state = TeamMemberState::IdleParked;
        assert_eq!(triage_inbound_event(&passive), AmbientDecision::DeferQueued);

        let mut trigger = passive.clone();
        trigger.trigger_turn = true;
        assert_eq!(triage_inbound_event(&trigger), AmbientDecision::WakeNow);

        let mut wake_mode = passive;
        wake_mode.delivery_mode = AmbientDeliveryMode::WakeWorker;
        assert_eq!(triage_inbound_event(&wake_mode), AmbientDecision::WakeNow);
    }

    #[test]
    fn active_turn_coalesces_bursty_non_urgent_mail_without_dropping_urgent_mail() {
        let mut active_notify = base_input();
        active_notify.recipient_active_turns = 1;
        assert_eq!(
            triage_inbound_event(&active_notify),
            AmbientDecision::DeferQueued
        );

        let mut dup_burst = active_notify.clone();
        dup_burst.pending_non_urgent_from_sender = 1;
        dup_burst.supersedes_pending_notify = true;
        assert_eq!(
            triage_inbound_event(&dup_burst),
            AmbientDecision::DropSuperseded {
                reason: "coalesced_duplicate_non_urgent_burst"
            }
        );

        let mut urgent = active_notify;
        urgent.delivery_mode = AmbientDeliveryMode::Urgent;
        assert_eq!(triage_inbound_event(&urgent), AmbientDecision::WakeNow);
    }

    #[test]
    fn muted_worker_defers_non_urgent_but_wakes_on_urgent() {
        let mut muted = base_input();
        muted.recipient_muted = true;
        muted.trigger_turn = true;
        muted.delivery_mode = AmbientDeliveryMode::WakeWorker;
        assert_eq!(triage_inbound_event(&muted), AmbientDecision::DeferQueued);

        muted.delivery_mode = AmbientDeliveryMode::Urgent;
        assert_eq!(triage_inbound_event(&muted), AmbientDecision::WakeNow);
    }
}
