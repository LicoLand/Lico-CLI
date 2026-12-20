use crate::platform::{native_agent_interaction, runtime_adapters};
use licoup_agent_drivers::acp_session_transport::{
    governance::{
        ApprovalBroker, ApprovalError, ApprovalKey, Decision, PendingDecision, SafeApproval,
        with_broker,
    },
    park_and_inbox,
};
use serde_json::Value;
use std::sync::{
    Arc,
    mpsc::{Receiver, TryRecvError},
};
use uuid::Uuid;

pub(super) fn with_run<T>(
    run_id: &str,
    conversation_id: &str,
    membership_id: &str,
    agent_id: &str,
    owner_turn_grant: bool,
    hub: Option<Arc<super::events::PrismEventHub>>,
    send: impl FnOnce() -> T,
) -> T {
    let broker = RoomBroker {
        run: run_id.to_owned(),
        room: conversation_id.to_owned(),
        seat: membership_id.to_owned(),
        agent: agent_id.to_owned(),
        owner_turn_grant,
        forward: None,
        hub,
    };
    // The shared A4AA permission operator projects governed ACP frames: only
    // an unambiguous one-shot option becomes a `ProtocolPermissionRequest`
    // option id, so persistent and ambiguous offers cancel rather than guess.
    with_broker(
        run_id,
        Arc::new(broker),
        Some(governed_permission_reader),
        send,
    )
}

fn governed_permission_reader(
    _driver: &str,
    frame: &Value,
) -> Option<licoup_agent_drivers::ProtocolPermissionRequest> {
    let request = licoup_a4aa_bridge::permission_ops().project(frame)?;
    Some(licoup_agent_drivers::ProtocolPermissionRequest {
        id: request.request_id,
        method: request.method.to_owned(),
        session_id: request.session_id,
        display_summary: request.display_summary,
        option_id: request.option_id,
        requested_tools: request.requested_tools,
    })
}

/// Whether the published card for one agent proves the fresh, tool-disabled
/// launch an isolated review call requires.
pub(super) fn review_capability_supported(agent_id: &str) -> bool {
    licoup_a4aa_bridge::review_ops_for(agent_id).is_some_and(|ops| ops.capability().supported())
}

struct RoomBroker {
    run: String,
    room: String,
    seat: String,
    agent: String,
    owner_turn_grant: bool,
    forward: Option<Arc<dyn IsolatedReviewer>>,
    hub: Option<Arc<super::events::PrismEventHub>>,
}

struct OwnerTurnGrant {
    key: ApprovalKey,
    consumed: bool,
}

impl PendingDecision for OwnerTurnGrant {
    fn poll(&mut self, key: &ApprovalKey) -> Decision {
        if self.consumed || self.key != *key {
            return Decision::Deny;
        }
        self.consumed = true;
        Decision::AllowOnce
    }
}

// Only a host-authorized Forward may supply this port. It belongs to a fresh,
// tool-disabled review context, not a live Assistant turn. The host retains
// native request identity and binds the typed reply via a unique challenge.
trait IsolatedReviewer: Send + Sync {
    /// Host-side authorization only. Human-required effects have no grant.
    fn grant(&self, key: &ApprovalKey) -> Option<ReviewGrant>;
    fn submit(&self, input: SafeApproval, binding: ReviewBinding) -> Option<Receiver<Verdict>>;
}

#[derive(Eq, PartialEq)]
struct ReviewGrant {
    assistant_id: String,
    profile: String,
    epoch: u64,
    tools_disabled: bool,
    fresh_session: bool,
}

impl ReviewGrant {
    /// A host grant is usable only when every restriction is asserted and the
    /// agent card proves the restricted fresh launch exists; otherwise the
    /// request parks for a human decision instead of forwarding.
    fn supported_by(&self, agent_id: &str) -> bool {
        self.tools_disabled
            && self.fresh_session
            && !self.assistant_id.is_empty()
            && !self.profile.is_empty()
            && review_capability_supported(agent_id)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct ReviewBinding {
    nonce: Uuid,
    digest: [u8; 32],
    epoch: u64,
}

struct Verdict {
    binding: ReviewBinding,
    decision: Decision,
}

struct Review {
    key: ApprovalKey,
    grant: ReviewGrant,
    port: Arc<dyn IsolatedReviewer>,
    binding: ReviewBinding,
    receiver: Receiver<Verdict>,
}

impl PendingDecision for Review {
    fn poll(&mut self, key: &ApprovalKey) -> Decision {
        if self.key != *key || self.port.grant(key).as_ref() != Some(&self.grant) {
            return Decision::Deny;
        }
        match self.receiver.try_recv() {
            Ok(verdict)
                if verdict.binding == self.binding
                    && verdict.decision == Decision::AllowOnce
                    && self.port.grant(key).as_ref() == Some(&self.grant) =>
            {
                Decision::AllowOnce
            }
            Err(TryRecvError::Empty) => Decision::Defer,
            _ => Decision::Deny,
        }
    }
}

struct Human {
    key: ApprovalKey,
    parked: native_agent_interaction::ParkedInteraction,
    room: String,
    agent: String,
    hub: Option<Arc<super::events::PrismEventHub>>,
}

impl PendingDecision for Human {
    fn poll(&mut self, key: &ApprovalKey) -> Decision {
        if key != &self.key {
            return Decision::Deny;
        }
        match self.parked.response_rx.try_recv() {
            Ok(response) if response["allow"] == true => Decision::AllowOnce,
            Err(TryRecvError::Empty) => Decision::Defer,
            _ => Decision::Deny,
        }
    }
}

impl Drop for Human {
    fn drop(&mut self) {
        runtime_adapters::remove_prism_approval(&self.key, Some(&self.parked.token));
        if let Some(hub) = &self.hub {
            hub.record_room_event(
                &self.room,
                &self.key.run_id,
                &self.agent,
                None,
                "approval_resolved",
                "running",
                "approval resolved",
            );
        }
    }
}

impl ApprovalBroker for RoomBroker {
    fn submit(
        &self,
        key: &ApprovalKey,
        input: SafeApproval,
    ) -> Result<Box<dyn PendingDecision>, ApprovalError> {
        if self.run != key.run_id
            || self.room.is_empty()
            || self.seat.is_empty()
            || input.display_summary.trim().is_empty()
            || input.display_summary.len() > 1024
            || input.display_summary.chars().any(char::is_control)
            || input.requested_tools.len() > 16
            || input.requested_tools.iter().any(|name| {
                name.is_empty()
                    || name.len() > 128
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
            })
        {
            return Err(ApprovalError);
        }
        if self.owner_turn_grant {
            if let Some(hub) = &self.hub {
                hub.record_room_event(
                    &self.room,
                    &self.run,
                    &self.agent,
                    None,
                    "approval_auto_granted",
                    "running",
                    &input.display_summary,
                );
            }
            return Ok(Box::new(OwnerTurnGrant {
                key: key.clone(),
                consumed: false,
            }));
        }
        if let Some(port) = &self.forward
            && let Some(grant) = port.grant(key)
            && grant.supported_by(&self.agent)
        {
            let binding = ReviewBinding {
                nonce: Uuid::new_v4(),
                digest: key.action_digest,
                epoch: grant.epoch,
            };
            if let Some(receiver) = port.submit(input.clone(), binding) {
                return Ok(Box::new(Review {
                    key: key.clone(),
                    grant,
                    port: Arc::clone(port),
                    binding,
                    receiver,
                }));
            }
        }
        let token = Uuid::new_v4().to_string();
        let (parked, mut payload) = park_and_inbox(
            &token,
            &key.session_id,
            &key.turn_id,
            &self.agent,
            &key.request_id,
            &input.display_summary,
            &input.requested_tools,
        )
        .map_err(|_| ApprovalError)?;
        let pending = Human {
            key: key.clone(),
            parked,
            room: self.room.clone(),
            agent: self.agent.clone(),
            hub: self.hub.clone(),
        };
        payload["conversationId"] = Value::from(self.room.as_str());
        payload["membershipId"] = Value::from(self.seat.as_str());
        payload["seatId"] = Value::from(self.seat.as_str());
        payload["runId"] = Value::from(self.run.as_str());
        if !runtime_adapters::publish_prism_approval(key, payload) {
            native_agent_interaction::abandon(&token);
            return Err(ApprovalError);
        }
        if let Some(hub) = &self.hub {
            hub.record_room_event(
                &self.room,
                &self.run,
                &self.agent,
                None,
                "approval_pending",
                "waiting-approval",
                &input.display_summary,
            );
        }
        Ok(Box::new(pending))
    }

    fn abandon(&self, key: &ApprovalKey) {
        if key.run_id == self.run {
            runtime_adapters::remove_prism_approval(key, None);
            if let Some(hub) = &self.hub {
                hub.record_room_event(
                    &self.room,
                    &self.run,
                    &self.agent,
                    None,
                    "approval_resolved",
                    "running",
                    "approval abandoned",
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;

    fn fixture() -> (RoomBroker, ApprovalKey, SafeApproval) {
        let run = Uuid::new_v4().to_string();
        (
            RoomBroker {
                run: run.clone(),
                room: "room".into(),
                seat: "seat".into(),
                agent: "claude-code".into(),
                owner_turn_grant: false,
                forward: None,
                hub: None,
            },
            ApprovalKey {
                run_id: run,
                session_id: "session".into(),
                turn_id: "turn".into(),
                request_id: json!(42),
                action_digest: [7; 32],
            },
            SafeApproval {
                display_summary: "Read selected document".into(),
                requested_tools: vec!["read".into()],
            },
        )
    }

    #[test]
    fn unavailable_review_parks_for_scoped_human_once_and_teardown_revokes() {
        runtime_adapters::install();
        let (broker, key, input) = fixture();
        let reconnect = || runtime_adapters::pending_prism_approvals("room", "seat", &key.run_id);
        let mut pending = broker.submit(&key, input.clone()).unwrap();
        assert_eq!(pending.poll(&key), Decision::Defer);
        let cards = reconnect();
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0]["event"], "agent.approval.needed");
        assert!(runtime_adapters::pending_prism_approvals("other", "seat", &key.run_id).is_empty());
        let token = cards[0]["payload"]["adapterCallbackTokenRef"]
            .as_str()
            .unwrap();
        let resolve = |session| {
            native_agent_interaction::resolve_scoped(
                token,
                Some(session),
                Some("turn"),
                json!({"allow":true}),
            )
        };
        assert!(resolve("wrong").is_err());
        assert_eq!(pending.poll(&key), Decision::Defer);
        assert!(resolve("session").is_ok());
        assert_eq!(pending.poll(&key), Decision::AllowOnce);
        assert!(resolve("session").is_err());
        drop(pending);
        assert!(reconnect().is_empty());
        let mut pending = broker.submit(&key, input).unwrap();
        let cards = reconnect();
        let token = cards[0]["payload"]["adapterCallbackTokenRef"]
            .as_str()
            .unwrap();
        broker.abandon(&key);
        assert_eq!(pending.poll(&key), Decision::Deny);
        drop(pending);
        assert!(native_agent_interaction::resolve(token, json!({"allow":true})).is_err());
        assert!(reconnect().is_empty());
    }

    struct Reviewer(AtomicU64, bool);
    impl IsolatedReviewer for Reviewer {
        fn grant(&self, _: &ApprovalKey) -> Option<ReviewGrant> {
            Some(ReviewGrant {
                assistant_id: "assistant".into(),
                profile: "profile".into(),
                epoch: self.0.load(Ordering::Relaxed),
                tools_disabled: self.1,
                fresh_session: true,
            })
        }
        fn submit(&self, _: SafeApproval, binding: ReviewBinding) -> Option<Receiver<Verdict>> {
            let (tx, rx) = mpsc::channel();
            tx.send(Verdict {
                binding,
                decision: Decision::AllowOnce,
            })
            .unwrap();
            Some(rx)
        }
    }

    #[test]
    fn isolated_forward_is_bound_to_digest_epoch_and_one_consumption() {
        let (mut broker, mut key, input) = fixture();
        runtime_adapters::install();
        broker.forward = Some(Arc::new(Reviewer(AtomicU64::new(1), false)));
        let mut unsafe_review = broker.submit(&key, input.clone()).unwrap();
        assert_eq!(unsafe_review.poll(&key), Decision::Defer);
        drop(unsafe_review);
        let reviewer = Arc::new(Reviewer(AtomicU64::new(1), true));
        broker.forward = Some(reviewer.clone());
        let mut first = broker.submit(&key, input.clone()).unwrap();
        assert_eq!(first.poll(&key), Decision::AllowOnce);
        assert_eq!(first.poll(&key), Decision::Deny);
        let mut second = broker.submit(&key, input.clone()).unwrap();
        key.action_digest[0] ^= 1;
        assert_eq!(second.poll(&key), Decision::Deny);
        let mut third = broker.submit(&key, input).unwrap();
        reviewer.0.store(2, Ordering::Relaxed);
        assert_eq!(third.poll(&key), Decision::Deny);
    }

    #[test]
    fn review_grant_requires_card_capability_evidence() {
        runtime_adapters::install();
        assert!(review_capability_supported("claude-code"));
        assert!(review_capability_supported("claude"));
        assert!(!review_capability_supported("devin"));
        assert!(!review_capability_supported("unseen"));

        let (mut broker, key, input) = fixture();
        broker.agent = "devin".into();
        broker.forward = Some(Arc::new(Reviewer(AtomicU64::new(1), true)));
        let mut pending = broker.submit(&key, input).unwrap();
        // Devin's card cannot prove a fresh, tool-disabled review launch, so
        // the host grant parks for a human instead of forwarding.
        assert_eq!(pending.poll(&key), Decision::Defer);
        assert_eq!(
            runtime_adapters::pending_prism_approvals("room", "seat", &key.run_id).len(),
            1
        );
        drop(pending);
        assert!(runtime_adapters::pending_prism_approvals("room", "seat", &key.run_id).is_empty());
    }

    #[test]
    fn governed_permission_reader_projects_only_unambiguous_one_shot_options() {
        let frame = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "session/request_permission",
            "params": {
                "sessionId": "session",
                "toolCall": {
                    "toolCallId": "call-1",
                    "name": "run_command",
                    "kind": "execute",
                    "rawInput": {"command": "printf secret"},
                },
                "options": [
                    {"optionId": "always", "kind": "allow_always", "name": "Always"},
                    {"optionId": "once", "kind": "allow_once", "name": "Once"},
                ],
            },
        });
        let request = governed_permission_reader("devin", &frame).expect("projected request");
        assert_eq!(request.id, json!(9));
        assert_eq!(request.method, "session/request_permission");
        assert_eq!(request.session_id.as_deref(), Some("session"));
        assert_eq!(request.option_id.as_deref(), Some("once"));
        assert_eq!(request.requested_tools, vec!["run_command".to_owned()]);
        assert_eq!(
            request.display_summary,
            "Permission requested for run_command"
        );

        let persistent_only = json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "session/request_permission",
            "params": {
                "sessionId": "session",
                "options": [{"optionId": "always", "kind": "allow_always"}],
            },
        });
        let withheld =
            governed_permission_reader("devin", &persistent_only).expect("projected request");
        assert_eq!(withheld.id, json!(10));
        assert!(withheld.option_id.is_none());

        assert!(
            governed_permission_reader("devin", &json!({"id": 1, "method": "session/update"}))
                .is_none()
        );
    }

    #[test]
    fn owner_turn_grant_authorizes_matching_key_once_without_parking_human() {
        runtime_adapters::install();
        let (mut broker, mut key, input) = fixture();
        broker.owner_turn_grant = true;
        let mut decision = broker.submit(&key, input).unwrap();
        assert!(runtime_adapters::pending_prism_approvals("room", "seat", &key.run_id).is_empty());
        assert_eq!(decision.poll(&key), Decision::AllowOnce);
        assert_eq!(decision.poll(&key), Decision::Deny);
        key.action_digest[0] ^= 0xff;
        assert_eq!(decision.poll(&key), Decision::Deny);
    }
}
