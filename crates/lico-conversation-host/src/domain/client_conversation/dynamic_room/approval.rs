use crate::platform::{native_agent_interaction, runtime_adapters};
use anyhow::{Result, anyhow, ensure};
use lico_agent_drivers::acp_session_transport::{
    governance::{
        ApprovalBroker, ApprovalError, ApprovalKey, Decision, PendingDecision, SafeApproval,
        with_broker,
    },
    park_and_inbox,
};
use serde_json::{Value, json};
use std::sync::{
    Arc, LazyLock,
    mpsc::{Receiver, TryRecvError},
};
use uuid::Uuid;

pub(super) fn with_run<T>(
    run_id: &str,
    conversation_id: &str,
    membership_id: &str,
    agent_id: &str,
    owner_turn_grant: Option<&str>,
    hub: Option<Arc<super::events::PrismEventHub>>,
    send: impl FnOnce() -> T,
) -> T {
    let broker = RoomBroker {
        run: run_id.to_owned(),
        room: conversation_id.to_owned(),
        seat: membership_id.to_owned(),
        agent: agent_id.to_owned(),
        owner_turn_grant: owner_turn_grant.map(str::to_owned),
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
) -> Option<lico_agent_drivers::ProtocolPermissionRequest> {
    let request = lico_a4aa_bridge::permission_ops().project(frame)?;
    Some(lico_agent_drivers::ProtocolPermissionRequest {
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
    lico_a4aa_bridge::review_ops_for(agent_id).is_some_and(|ops| ops.capability().supported())
}

const LOW_RISK: &str = "low";

/// Tools that read files or list and search a tree, by the names Agents give
/// them, compared without case and separators. A request is low risk only when
/// it names nothing else, so an unknown or unnamed tool never is.
const READING_TOOLS: &[&str] = &[
    "codebasesearch",
    "filesearch",
    "glob",
    "grep",
    "grepsearch",
    "list",
    "listdir",
    "listdirectory",
    "listfiles",
    "ls",
    "notebookread",
    "read",
    "readfile",
    "readmanyfiles",
    "searchfiles",
    "view",
    "viewfile",
];

fn risk(requested_tools: &[String]) -> &'static str {
    let reads = |name: &String| {
        let plain: String = name
            .chars()
            .filter(|c| !matches!(c, '_' | '-'))
            .map(|c| c.to_ascii_lowercase())
            .collect();
        READING_TOOLS.contains(&plain.as_str())
    };
    if !requested_tools.is_empty() && requested_tools.iter().all(reads) {
        LOW_RISK
    } else {
        "elevated"
    }
}

/// Marks an answer the Assistant gave through its own operation. It never
/// leaves the process, so no answer from outside can speak in its name.
static ASSISTANT_MARK: LazyLock<String> = LazyLock::new(|| Uuid::new_v4().to_string());

/// Settles one parked request for the designated Assistant. The caller has
/// already been admitted as such; what it may allow is decided here.
pub(super) fn settle_for_assistant(
    room: &str,
    seat: &str,
    run: &str,
    approval_id: &str,
    allow: bool,
    reason: &str,
    feasibility: Option<&str>,
) -> Result<()> {
    let card = runtime_adapters::pending_prism_approvals(room, seat, run)
        .into_iter()
        .find(|card| card["payload"]["approvalId"] == approval_id)
        .ok_or_else(|| anyhow!("prism_approval_not_found"))?;
    ensure!(
        !allow || card["payload"]["risk"] == LOW_RISK,
        "prism_approval_owner_required"
    );
    native_agent_interaction::resolve_scoped(
        card["payload"]["adapterCallbackTokenRef"]
            .as_str()
            .unwrap_or_default(),
        card["sessionId"].as_str(),
        card["turnId"].as_str(),
        json!({
            "allow": allow,
            "assistantMark": ASSISTANT_MARK.as_str(),
            "reason": reason,
            "feasibility": feasibility,
        }),
    )
    .map_err(|_| anyhow!("prism_approval_not_found"))?;
    Ok(())
}

/// What was asked, kept to tell afterwards what the answer was about.
struct Asked {
    approval_id: String,
    summary: String,
    requested_tools: Vec<String>,
    at_unix_ms: i64,
}

impl Asked {
    fn new(token: &str, input: &SafeApproval) -> Self {
        Self {
            // The token answers the request. Readers get a name for it that
            // does not.
            approval_id: super::runs::digest(token)[..16].to_owned(),
            summary: input.display_summary.clone(),
            requested_tools: input.requested_tools.clone(),
            at_unix_ms: super::runs::now_unix_ms(),
        }
    }

    fn risk(&self) -> &'static str {
        risk(&self.requested_tools)
    }

    fn decision(&self, outcome: &str, by: &str) -> Value {
        json!({
            "approvalId": self.approval_id,
            "outcome": outcome,
            "by": by,
            "risk": self.risk(),
            "summary": self.summary,
            "requestedTools": self.requested_tools,
            "requestedAtUnixMs": self.at_unix_ms,
            "decidedAtUnixMs": super::runs::now_unix_ms(),
        })
    }

    fn answered(&self, outcome: &str, answer: &Value) -> Value {
        if answer["assistantMark"] != ASSISTANT_MARK.as_str() {
            return self.decision(outcome, "owner");
        }
        let mut decision = self.decision(outcome, "assistant");
        for key in ["reason", "feasibility"] {
            if answer[key].is_string() {
                decision[key] = answer[key].clone();
            }
        }
        decision
    }
}

struct RoomBroker {
    run: String,
    room: String,
    seat: String,
    agent: String,
    /// The automatic permission mode the Owner sent this run out with.
    owner_turn_grant: Option<String>,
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
    asked: Asked,
    decision: Option<Value>,
}

impl PendingDecision for Human {
    fn poll(&mut self, key: &ApprovalKey) -> Decision {
        if key != &self.key {
            return Decision::Deny;
        }
        match self.parked.response_rx.try_recv() {
            Ok(answer) => {
                let (outcome, decision) = if answer["allow"] == true || answer["confirmed"] == true
                {
                    ("allowed", Decision::AllowOnce)
                } else {
                    ("denied", Decision::Deny)
                };
                self.decision = Some(self.asked.answered(outcome, &answer));
                decision
            }
            Err(TryRecvError::Empty) => Decision::Defer,
            Err(TryRecvError::Disconnected) => Decision::Deny,
        }
    }
}

impl Drop for Human {
    fn drop(&mut self) {
        runtime_adapters::remove_prism_approval(&self.key, Some(&self.parked.token));
        // An answer the run ended too soon to use was never acted on.
        let decision = self.decision.take().or_else(|| {
            let answer = self.parked.response_rx.try_recv().ok()?;
            Some(self.asked.answered("withdrawn", &answer))
        });
        let Some(hub) = &self.hub else { return };
        match decision {
            Some(decision) => hub.record_decision(
                &self.room,
                &self.key.run_id,
                &self.agent,
                "approval_resolved",
                "approval resolved",
                decision,
            ),
            None => {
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
        if let Some(permission_mode) = &self.owner_turn_grant {
            if let Some(hub) = &self.hub {
                let mut decision = Asked::new(&Uuid::new_v4().to_string(), &input)
                    .decision("allowed", "permission-mode");
                decision["permissionMode"] = json!(permission_mode);
                hub.record_decision(
                    &self.room,
                    &self.run,
                    &self.agent,
                    "approval_auto_granted",
                    &input.display_summary,
                    decision,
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
            asked: Asked::new(&token, &input),
            decision: None,
        };
        payload["approvalId"] = json!(pending.asked.approval_id);
        payload["risk"] = json!(pending.asked.risk());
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
                owner_turn_grant: None,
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
        crate::test_ports::ensure_installed();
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
        crate::test_ports::ensure_installed();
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
        crate::test_ports::ensure_installed();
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

    /// A run the hub knows, with one request parked under it.
    fn asked(
        tools: &[&str],
    ) -> (
        RoomBroker,
        ApprovalKey,
        SafeApproval,
        Arc<super::super::events::PrismEventHub>,
    ) {
        runtime_adapters::install();
        let (mut broker, key, mut input) = fixture();
        input.requested_tools = tools.iter().map(|name| (*name).to_owned()).collect();
        let hub = Arc::new(super::super::events::PrismEventHub::new());
        hub.transition_run(
            "room",
            &key.run_id,
            "claude-code",
            None,
            "running",
            "running",
            "",
        );
        broker.hub = Some(hub.clone());
        (broker, key, input, hub)
    }

    fn open_approval(key: &ApprovalKey) -> Value {
        let mut cards = runtime_adapters::pending_prism_approvals("room", "seat", &key.run_id);
        assert_eq!(cards.len(), 1);
        cards.remove(0)
    }

    #[test]
    fn assistant_settles_a_reading_request_once_and_its_reasons_stay_with_the_run() {
        crate::test_ports::ensure_installed();
        let (broker, key, input, hub) = asked(&["Read", "list_dir"]);
        let mut pending = broker.submit(&key, input).unwrap();
        let card = open_approval(&key);
        assert_eq!(card["payload"]["risk"], "low");
        let id = card["payload"]["approvalId"].as_str().unwrap();
        let settle = |seat, id| {
            settle_for_assistant(
                "room",
                seat,
                &key.run_id,
                id,
                true,
                "The task needs it",
                Some("One read, nothing is written"),
            )
            .map_err(|error| error.to_string())
        };
        assert_eq!(settle("other", id), Err("prism_approval_not_found".into()));
        assert_eq!(settle("seat", "0"), Err("prism_approval_not_found".into()));
        assert_eq!(pending.poll(&key), Decision::Defer);
        settle("seat", id).unwrap();
        assert_eq!(settle("seat", id), Err("prism_approval_not_found".into()));
        assert_eq!(pending.poll(&key), Decision::AllowOnce);
        drop(pending);

        let decisions = hub.live_run(&key.run_id).unwrap().decisions;
        assert_eq!(decisions.len(), 1);
        let decision = &decisions[0];
        for (field, value) in [
            ("approvalId", json!(id)),
            ("outcome", json!("allowed")),
            ("by", json!("assistant")),
            ("risk", json!("low")),
            ("summary", json!("Read selected document")),
            ("requestedTools", json!(["Read", "list_dir"])),
            ("reason", json!("The task needs it")),
            ("feasibility", json!("One read, nothing is written")),
        ] {
            assert_eq!(decision[field], value, "{field}");
        }
        let (_, events) = hub.progress_events_since("room", 0);
        assert_eq!(events.last().unwrap().decision.as_ref(), Some(decision));
        let shown = serde_json::to_string(&events).unwrap();
        let token = card["payload"]["adapterCallbackTokenRef"].as_str().unwrap();
        assert!(!shown.contains(token) && !shown.contains(ASSISTANT_MARK.as_str()));
    }

    #[test]
    fn assistant_may_refuse_but_not_allow_what_is_not_low_risk() {
        crate::test_ports::ensure_installed();
        for tools in [&["read", "run_command"][..], &["web_search"], &[]] {
            let (broker, key, input, hub) = asked(tools);
            let mut pending = broker.submit(&key, input).unwrap();
            let card = open_approval(&key);
            assert_eq!(card["payload"]["risk"], "elevated", "{tools:?}");
            let id = card["payload"]["approvalId"].as_str().unwrap();
            let settle = |allow| {
                settle_for_assistant("room", "seat", &key.run_id, id, allow, "why", Some("how"))
            };
            assert_eq!(
                settle(true).unwrap_err().to_string(),
                "prism_approval_owner_required"
            );
            assert_eq!(pending.poll(&key), Decision::Defer);
            settle(false).unwrap();
            assert_eq!(pending.poll(&key), Decision::Deny);
            drop(pending);
            let decision = &hub.live_run(&key.run_id).unwrap().decisions[0];
            assert_eq!(decision["outcome"], "denied");
            assert_eq!(decision["by"], "assistant");
        }
    }

    #[test]
    fn answers_are_attributed_by_the_host_and_unused_ones_are_withdrawn() {
        crate::test_ports::ensure_installed();
        let resolve = |card: &Value| {
            native_agent_interaction::resolve(
                card["payload"]["adapterCallbackTokenRef"].as_str().unwrap(),
                json!({"allow": true, "assistantMark": "guess", "reason": "forged"}),
            )
            .unwrap()
        };
        let (broker, key, input, hub) = asked(&["read"]);
        let mut pending = broker.submit(&key, input.clone()).unwrap();
        resolve(&open_approval(&key));
        assert_eq!(pending.poll(&key), Decision::AllowOnce);
        drop(pending);
        let pending = broker.submit(&key, input.clone()).unwrap();
        resolve(&open_approval(&key));
        drop(pending);
        drop(broker.submit(&key, input).unwrap());

        let decisions = hub.live_run(&key.run_id).unwrap().decisions;
        let settled: Vec<_> = decisions
            .iter()
            .map(|decision| (decision["outcome"].as_str(), decision["by"].as_str()))
            .collect();
        assert_eq!(
            settled,
            [
                (Some("allowed"), Some("owner")),
                (Some("withdrawn"), Some("owner"))
            ]
        );
        assert!(
            decisions
                .iter()
                .all(|decision| decision.get("reason").is_none())
        );
    }

    #[test]
    fn owner_turn_grant_authorizes_matching_key_once_without_parking_human() {
        let (mut broker, mut key, input, hub) = asked(&["run_command"]);
        broker.owner_turn_grant = Some("auto".into());
        let mut decision = broker.submit(&key, input).unwrap();
        assert!(runtime_adapters::pending_prism_approvals("room", "seat", &key.run_id).is_empty());
        assert_eq!(decision.poll(&key), Decision::AllowOnce);
        assert_eq!(decision.poll(&key), Decision::Deny);
        let decisions = hub.live_run(&key.run_id).unwrap().decisions;
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0]["by"], "permission-mode");
        assert_eq!(decisions[0]["permissionMode"], "auto");
        assert_eq!(decisions[0]["risk"], "elevated");
        key.action_digest[0] ^= 0xff;
        assert_eq!(decision.poll(&key), Decision::Deny);
    }
}
