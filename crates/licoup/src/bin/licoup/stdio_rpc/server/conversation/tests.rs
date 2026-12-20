use super::*;
use licoup::domain::client_conversation::{
    ConversationService, DirectTurn, DirectTurnExecutionContext, DispatchSessionMode,
    EventPartKind, ImageAttachment, ImageAttachmentReference, MembershipAccess,
    PersistentRuntimePorts, Principal, PrincipalKind, RuntimeBinding, SubagentDispatchClaimState,
    TurnState,
};
use licoup_conversation::continuity::{
    ASSISTANT_TURN_INVALID_ERROR, ContinuityAssistantTurnResponse, ContinuityCommitmentProposal,
    ContinuityFollowThroughKind, ContinuityInterpretationProposal, ContinuityMatterSubject,
    ContinuityReadPort, ContinuitySpeechAct, ContinuityTaskChildAdmission, ContinuityWriteEnvelope,
    TRUSTED_RESPONSE_MODE_ASSISTANT_TURN, list_all_parent_grants, settlement_applied,
};
use serde_json::{Value, json};

fn runtime(cache_budget: usize) -> PersistentConversationRuntime {
    PersistentConversationRuntime::with_cache_budget(
        ConversationStore::open_in_memory().unwrap(),
        cache_budget,
    )
}

fn decode_replay_frames(writer: &Arc<StdioRpcWriter<Vec<u8>>>) -> Vec<Value> {
    String::from_utf8(writer.lock_for_test().clone())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect()
}

fn assert_contiguous_store_fallback_replay(frames: &[Value], high_water: u64) -> &Value {
    assert!(
        high_water > 0,
        "store-fallback from cursor 0 must have real nonterminal frames"
    );
    assert!(
        frames.len() as u64 > high_water,
        "replay must deliver the committed range then a terminal: {frames:?}"
    );
    let terminal = frames
        .last()
        .expect("replay must end with a terminal frame");
    assert!(
        terminal.get("result").is_some() ^ terminal.get("error").is_some(),
        "replay must end with exactly one terminal result or error frame: {terminal}"
    );
    let event_frames = &frames[..frames.len() - 1];
    assert_eq!(
        event_frames.len() as u64,
        high_water,
        "replay must deliver every committed cursor through high_water: {frames:?}"
    );
    let cursors: Vec<u64> = event_frames
        .iter()
        .map(|frame| {
            frame
                .pointer("/params/event/cursor")
                .and_then(Value::as_u64)
                .expect("committed replay frame must carry a cursor")
        })
        .collect();
    assert_eq!(
        cursors,
        (1..=high_water).collect::<Vec<_>>(),
        "replay cursors must be contiguous through high_water"
    );
    terminal
}

fn public_terminal_code(payload: &Value) -> Option<&str> {
    payload
        .get("code")
        .and_then(Value::as_str)
        .or_else(|| payload.pointer("/error/code").and_then(Value::as_str))
}

fn public_terminal_stage(payload: &Value) -> Option<&str> {
    payload
        .get("stage")
        .and_then(Value::as_str)
        .or_else(|| payload.pointer("/error/stage").and_then(Value::as_str))
}

struct SubagentFixture {
    conversation_id: String,
    caller_membership: String,
    target_membership: String,
    claim_id: String,
}

/// One admitted caller→target edge with the durable claim in `running`,
/// using non-driver agent ids so the callback's lane dispatch fails fast
/// instead of reaching a real provider executable.
fn subagent_fixture(store: &ConversationStore) -> SubagentFixture {
    let owner = Principal {
        id: "human:owner".into(),
        kind: PrincipalKind::Human,
        display_name: "Owner".into(),
        agent_id: None,
        created_at_unix_ms: 1,
    };
    let members = ["caller-agent", "target-agent"].map(|agent_id| {
        (
            Principal {
                id: format!("agent:{agent_id}"),
                kind: PrincipalKind::Agent,
                display_name: agent_id.into(),
                agent_id: Some(agent_id.into()),
                created_at_unix_ms: 1,
            },
            MembershipAccess::Member,
        )
    });
    let conversation = store
        .create_conversation_with_members("Subagent Callback", owner, &members)
        .unwrap();
    let membership = |agent_id: &str| {
        conversation
            .memberships
            .iter()
            .find(|membership| membership.principal.agent_id.as_deref() == Some(agent_id))
            .unwrap()
            .id
            .clone()
    };
    let caller_membership = membership("caller-agent");
    let target_membership = membership("target-agent");
    let claim = store
        .claim_subagent_dispatch(
            &conversation.id,
            &caller_membership,
            &target_membership,
            None,
        )
        .unwrap();
    store
        .update_subagent_claim_state(&claim.id, SubagentDispatchClaimState::Running)
        .unwrap();
    SubagentFixture {
        conversation_id: conversation.id,
        caller_membership,
        target_membership,
        claim_id: claim.id,
    }
}

fn callback_events(
    store: &ConversationStore,
    conversation_id: &str,
) -> Vec<licoup::domain::client_conversation::ConversationEvent> {
    store
        .page_events(conversation_id, None, 50)
        .unwrap()
        .events
        .into_iter()
        .filter(|event| {
            event.causation_id.as_deref() == Some(licoup::domain::subagents::CALLBACK_CAUSATION_ID)
        })
        .collect()
}

fn wait_for_callback_events(
    store: &ConversationStore,
    conversation_id: &str,
    expected: usize,
) -> Vec<licoup::domain::client_conversation::ConversationEvent> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let events = callback_events(store, conversation_id);
        if events.len() >= expected || Instant::now() >= deadline {
            return events;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Runs one `conversation::execute` reply on [lane] from another thread and
/// reports whether it reached the writer inside [within].
///
/// `steer` fails at its first parameter lookup, so this drives the same
/// reply path the request loop uses without needing a live turn, and the
/// deadline is what makes the assertion falsifiable: a reply that waits for
/// a saturated bulk budget fails instead of hanging the suite.
fn spawn_execute_reply(
    writer: &Arc<StdioRpcWriter<Vec<u8>>>,
    lane: StdioRpcFrameLane,
) -> std::sync::mpsc::Receiver<Result<(), String>> {
    let writer = Arc::clone(writer);
    let (finished, reached) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let dispatched = execute(
            &writer,
            lane,
            "request-steer",
            "workflow-1",
            "steer",
            json!({}),
            None,
            false,
            None,
        );
        let _ = finished.send(dispatched.map_err(|error| error.to_string()));
    });
    reached
}

fn execute_reply_finishes_within(
    writer: &Arc<StdioRpcWriter<Vec<u8>>>,
    lane: StdioRpcFrameLane,
    within: std::time::Duration,
) -> bool {
    spawn_execute_reply(writer, lane)
        .recv_timeout(within)
        .is_ok()
}

fn visible_text(store: &ConversationStore, conversation_id: &str, event_id: &str) -> String {
    store
        .event(conversation_id, event_id)
        .unwrap()
        .unwrap()
        .parts
        .iter()
        .filter(|part| part.kind == EventPartKind::Text)
        .map(|part| part.content.as_str())
        .collect()
}

fn question_proposal_json(conversation_id: &str) -> String {
    serde_json::to_string(&ContinuityInterpretationProposal {
        envelope: ContinuityWriteEnvelope {
            conversation_id: conversation_id.to_owned(),
            source_event_refs: Vec::new(),
            observed_revision: 0,
            designation_epoch: 0,
            request_id: "request:question".into(),
        },
        matter_associations: Vec::new(),
        speech_act: ContinuitySpeechAct::Question,
        commitment_proposals: Vec::new(),
        agreement_proposals: Vec::new(),
        capability_needs: Vec::new(),
        uncertainty_reasons: Vec::new(),
        requested_reads: Vec::new(),
        task_child_admission: None,
    })
    .unwrap()
}

fn assistant_envelope_json(reply: &str, proposal_json: &str) -> String {
    let proposal: ContinuityInterpretationProposal = serde_json::from_str(proposal_json).unwrap();
    serde_json::to_string(&ContinuityAssistantTurnResponse {
        reply_text: reply.to_owned(),
        interpretation_proposal: proposal,
    })
    .unwrap()
}

fn create_designated_group(service: &ConversationService, title: &str) -> (String, String, String) {
    let group = service
        .execute(json!({
            "action": "conversation.create",
            "title": title,
            "owner": {"id": "human:local", "kind": "human", "displayName": "You"},
            "members": [{
                "principal": {
                    "id": "agent:codex",
                    "kind": "agent",
                    "displayName": "Codex",
                    "agentId": "codex"
                },
                "access": "member"
            }]
        }))
        .unwrap();
    let conversation_id = group["id"].as_str().unwrap().to_owned();
    let owner = group["memberships"]
        .as_array()
        .unwrap()
        .iter()
        .find(|membership| membership["principal"]["kind"] == "human")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let agent = group["memberships"]
        .as_array()
        .unwrap()
        .iter()
        .find(|membership| membership["principal"]["kind"] == "agent")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let revision = service.store().get(&conversation_id).unwrap().revision;
    service
        .execute(json!({
            "action": "conversation.assistant.set",
            "conversationId": conversation_id,
            "ownerMembershipId": owner,
            "expectedRevision": revision,
            "membershipId": agent,
        }))
        .unwrap();
    (conversation_id, owner, agent)
}

// The host owns registration and settlement. Stop at registration rather than
// starting an adapter so each test can commit exactly the frames it examines.
struct AdmittedTurns {
    runtime: PersistentConversationRuntime,
    service: ConversationService,
    starts: std::sync::mpsc::Receiver<(Arc<PersistentTurn>, Value)>,
    settlements: std::sync::mpsc::Receiver<(String, Value)>,
}

impl AdmittedTurns {
    fn new() -> Self {
        Self::bind(runtime(DEFAULT_TURN_CACHE_BYTES))
    }

    fn bind(runtime: PersistentConversationRuntime) -> Self {
        crate::install_test_environment_ports();
        let (tx, starts) = std::sync::mpsc::channel();
        let open = runtime.clone();
        let active = runtime.clone();
        let steer = runtime.clone();
        let cancel = runtime.clone();
        let inspect = runtime.clone();
        let service = ConversationService::from_store(runtime.inner.store.clone())
            .bind_conversation_runtime(
                PersistentRuntimePorts::new(
                    move |params| {
                        let handle = open.open_admitted_turn(params)?;
                        let turn = open.turn(&handle).expect("admitted turn");
                        let request = open.params_for_turn(&turn, params);
                        tx.send((turn, request)).unwrap();
                        Ok(json!({"ok": true, "accepted": true, "turnHandle": handle}))
                    },
                    move |id| active.active(&json!({"conversationId": id})),
                    move |params| steer.steer_sync(params),
                    |_| Err(RuntimeAdapterError::ConversationDispatchFailed),
                    |_| panic!("unexpected strategy execution"),
                )
                .with_cancel(move |params| {
                    cancel
                        .request_cancel(params)
                        .map_err(|_| RuntimeAdapterError::ConversationDispatchFailed)
                }),
            );
        let host = service.continuity().unwrap();
        host.bind_work_turn_inspect(Arc::new(move |handle| inspect.inspect_turn(handle)));
        let observer = Arc::downgrade(host);
        runtime.set_live_turn_observer(move |conversation, membership, dispatch, native| {
            observer.upgrade().unwrap().update_live_native_turn(
                conversation,
                membership,
                dispatch,
                native,
            );
        });
        let (tx, settlements) = std::sync::mpsc::channel();
        runtime.set_settlement_hook(move |conversation, payload| {
            tx.send((conversation.to_owned(), payload.clone())).unwrap();
            Ok(())
        });
        Self {
            runtime,
            service,
            starts,
            settlements,
        }
    }

    fn post(
        &self,
        conversation: &str,
        owner: &str,
        content: &str,
    ) -> (String, Arc<PersistentTurn>) {
        let posted = self
            .service
            .execute(json!({
                "action": "conversation.message.post",
                "conversationId": conversation,
                "authorMembershipId": owner,
                "content": content,
            }))
            .unwrap();
        let event = posted["event"]["id"].as_str().unwrap();
        let dispatched = self
            .service
            .execute(json!({
                "action": "conversation.dispatch.after-post",
                "conversationId": conversation,
                "eventId": event,
            }))
            .unwrap();
        let (turn, params) = self.starts.try_recv().expect("after-post registration");
        assert_eq!(dispatched["turns"][0]["turnHandle"], turn.scope.dispatch_id);
        assert_eq!(params["continuityKind"], CONTINUITY_KIND_USER_POSTED);
        assert!(turn.admitted_assistant_turn);
        (event.to_owned(), turn)
    }

    fn settle(&self, turn: &Arc<PersistentTurn>, output: &str) -> Value {
        finish_output(turn, output);
        let (conversation, payload) = self.settlements.try_recv().expect("settlement hook");
        assert_eq!(conversation, turn.scope.conversation_id);
        assert_eq!(payload["dispatchId"], turn.scope.dispatch_id);
        assert!(self.settlements.try_recv().is_err());
        let drain = self
            .service
            .after_runtime_settlement(&conversation, &payload)
            .unwrap();
        assert!(drain.is_object());
        payload
    }

    fn delegate(
        &self,
        conversation: &str,
        owner: &str,
        content: &str,
    ) -> (String, Arc<PersistentTurn>, Value) {
        let (event, parent) = self.post(conversation, owner, content);
        let envelope = assistant_envelope_json(
            "I'll prepare the notes in a child conversation.",
            &typed_child_proposal_json(conversation),
        );
        self.settle(&parent, &envelope);
        let (child, params) = self.starts.try_recv().expect("child work registration");
        assert_eq!(params["continuityKind"], "child-work");
        assert!(!child.admitted_assistant_turn);
        (event, child, params)
    }
}

fn finish_output(turn: &Arc<PersistentTurn>, output: &str) {
    PersistentConversationRuntime::record_event(
        turn,
        json!({"event": "agent.message.completed", "payload": {"text": output}}),
    )
    .unwrap();
    PersistentConversationRuntime::finish(
        turn,
        PersistentTerminal {
            ok: true,
            payload: json!({"ok": true, "output": output}),
        },
    )
    .unwrap();
}

fn typed_child_proposal_json(conversation_id: &str) -> String {
    serde_json::to_string(&ContinuityInterpretationProposal {
        envelope: ContinuityWriteEnvelope {
            conversation_id: conversation_id.to_owned(),
            source_event_refs: Vec::new(),
            observed_revision: 0,
            designation_epoch: 0,
            request_id: "request:goal:matter:notes".into(),
        },
        matter_associations: Vec::new(),
        speech_act: ContinuitySpeechAct::Delegation,
        commitment_proposals: vec![ContinuityCommitmentProposal {
            matter_id: Some("matter:notes".into()),
            subject: ContinuityMatterSubject::New,
            expected_result: "Prepare notes".into(),
            criteria: Vec::new(),
            create_goal: true,
        }],
        agreement_proposals: Vec::new(),
        capability_needs: Vec::new(),
        uncertainty_reasons: Vec::new(),
        requested_reads: Vec::new(),
        task_child_admission: Some(ContinuityTaskChildAdmission {
            goal_id: "goal:matter:notes".into(),
            parent_conversation_id: conversation_id.to_owned(),
            speech_act: ContinuitySpeechAct::Delegation,
            follow_through_kind: ContinuityFollowThroughKind::Durable,
            observed_child_conversation_id: None,
            observed_card_anchor: None,
            request_id: "request:admit:goal:matter:notes".into(),
        }),
    })
    .unwrap()
}

#[path = "tests_runtime_replay.rs"]
mod runtime_replay;

#[path = "tests_subagent_completion.rs"]
mod subagent_completion;

#[path = "tests_turn_admission.rs"]
mod turn_admission;

#[path = "tests_child_dispatch.rs"]
mod child_dispatch;

#[path = "tests_live_control.rs"]
mod live_control;

#[path = "tests_response_privacy.rs"]
mod response_privacy;

#[path = "tests_native_interaction_steer.rs"]
mod native_interaction_steer;
