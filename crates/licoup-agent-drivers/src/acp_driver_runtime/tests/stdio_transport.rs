use super::super::stdio_transport::run_protocol_loop;
use super::*;
use crate::acp_session_transport::governance::{
    ApprovalBroker, ApprovalError, ApprovalKey, Decision, PendingDecision, SafeApproval,
    with_broker,
};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Questions {
    submitted: Arc<Mutex<Vec<ApprovalKey>>>,
    abandoned: Mutex<Vec<ApprovalKey>>,
}

struct WaitForPair(Arc<Mutex<Vec<ApprovalKey>>>);
impl PendingDecision for WaitForPair {
    fn poll(&mut self, key: &ApprovalKey) -> Decision {
        if self.0.lock().unwrap().len() < 2 {
            Decision::Defer
        } else if key.request_id.is_string() {
            Decision::Deny
        } else {
            Decision::AllowOnce
        }
    }
}

impl ApprovalBroker for Questions {
    fn submit(
        &self,
        key: &ApprovalKey,
        input: SafeApproval,
    ) -> Result<Box<dyn PendingDecision>, ApprovalError> {
        assert_eq!(input.requested_tools, ["run_command"]);
        assert!(!input.display_summary.contains("private-argument"));
        self.submitted.lock().unwrap().push(key.clone());
        Ok(Box::new(WaitForPair(Arc::clone(&self.submitted))))
    }
    fn abandon(&self, key: &ApprovalKey) {
        self.abandoned.lock().unwrap().push(key.clone());
    }
}

fn permission(id: Value, kind: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"session/request_permission",
        "params":{"sessionId":"native-session","toolCall":{"title":"private-argument"},
        "options":[{"optionId":"bound-option","kind":kind}]}})
}

#[test]
fn cancelled_governed_queue_revokes_pending_grants_and_rejects_forged_scope() {
    use crate::acp_session_transport::governance::Approvals;
    let broker = Arc::new(Questions::default());
    let mut queue = Approvals::default();
    let mut responses = Vec::new();
    with_broker(
        "run",
        broker.clone(),
        Some(crate::test_support::governed_permission),
        || {
            let mut submit = |run: &str, id| {
                let frame = permission(id, "allow_once");
                let request = crate::test_support::governed_permission("test", &frame).unwrap();
                queue.submit(
                    run,
                    "turn",
                    "native-session",
                    request,
                    &serde_json::to_vec(&frame).unwrap(),
                    false,
                )
            };
            assert!(submit("other", json!(1)).is_some());
            assert!(submit("run", json!({"id":2})).is_some());
            assert!(submit("run", json!(3)).is_none());
            assert!(submit("run", json!(4)).is_none());
            assert!(
                queue
                    .drain(true, |message| {
                        responses.push(message.clone());
                        Ok(())
                    })
                    .unwrap()
            );
        },
    );
    assert!(!queue.is_pending());
    assert_eq!(broker.submitted.lock().unwrap().len(), 2);
    assert_eq!(broker.abandoned.lock().unwrap().len(), 2);
    assert_eq!(responses.len(), 2);
    assert!(
        responses
            .iter()
            .all(|message| message["result"]["outcome"]["outcome"] == "cancelled")
    );
}

#[test]
fn governed_loop_drains_frames_with_concurrent_typed_ids_and_refuses_replay() {
    let mut protocol = protocol_awaiting_prompt_response();
    protocol.config.governed_run = Some("run".to_string());
    protocol.config.allow_all_authorized = true;
    let start = Instant::now();
    let mut transport = ScriptedProtocolLoopTransport::messages(
        start,
        vec![
            (Duration::ZERO, permission(json!(7), "allow_once")),
            (
                Duration::ZERO,
                agent_chunk(json!({"type":"text","text":"while parked"})),
            ),
            (Duration::ZERO, permission(json!("7"), "allow_once")),
            (Duration::ZERO, permission(json!(7), "allow_once")),
            (Duration::ZERO, permission(json!(8), "allow_always")),
            (Duration::ZERO, permission(json!(9), "allow")),
            (Duration::ZERO, prompt_response()),
        ],
    );
    let broker = Arc::new(Questions::default());
    let (_, failure, _, _) = with_broker(
        "run",
        broker.clone(),
        Some(crate::test_support::governed_permission),
        || {
            run_protocol_loop(
                &mut transport,
                &mut protocol,
                Some(start + Duration::from_secs(1)),
            )
        },
    );
    assert!(failure.unwrap().user_interaction_required);
    assert_eq!(protocol.output, "while parked");
    let submitted = broker.submitted.lock().unwrap();
    assert_eq!(submitted.len(), 2);
    assert_eq!(submitted[0].request_id, 7);
    assert_eq!(submitted[1].request_id, "7");
    assert_ne!(submitted[0].action_digest, submitted[1].action_digest);
    assert_eq!(broker.abandoned.lock().unwrap().len(), 2);
    let writes = transport.writes();
    assert_eq!(writes.len(), 5);
    assert_eq!(writes[0]["id"], 7);
    assert_eq!(writes[0]["result"]["outcome"]["optionId"], "bound-option");
    assert_eq!(writes[1]["id"], "7");
    for message in &writes[1..] {
        assert_eq!(message["result"]["outcome"]["outcome"], "cancelled");
        assert!(message.get("method").is_none());
    }
}

#[test]
fn governed_deadline_denies_and_abandons_the_original_question() {
    let mut protocol = protocol_awaiting_prompt_response();
    protocol.config.governed_run = Some("run".to_string());
    let start = Instant::now();
    let mut transport = ScriptedProtocolLoopTransport::messages(
        start,
        vec![(Duration::ZERO, permission(json!(5), "allow_once"))],
    );
    let broker = Arc::new(Questions::default());
    let (_, failure, _, _) = with_broker(
        "run",
        broker.clone(),
        Some(crate::test_support::governed_permission),
        || {
            run_protocol_loop(
                &mut transport,
                &mut protocol,
                Some(start + Duration::from_millis(1)),
            )
        },
    );
    assert_eq!(failure.unwrap().code, "acp_protocol_timeout");
    assert_eq!(broker.abandoned.lock().unwrap().len(), 1);
    assert_eq!(transport.writes()[0]["id"], 5);
    assert_eq!(
        transport.writes()[0]["result"]["outcome"]["outcome"],
        "cancelled"
    );
}

fn protocol_awaiting_prompt_response() -> AcpProtocol {
    let mut protocol = new_protocol(json!({}), "private", "");
    let effects = protocol.handle_message(initialize_response(true, true));
    assert!(matches!(effects[0], ProtocolEffect::Send(_)));
    let effects = protocol.handle_message(json!({
        "jsonrpc": "2.0",
        "id": SESSION_REQUEST_ID,
        "result": {"sessionId": "native-session", "configOptions": []}
    }));
    let ProtocolEffect::Send(prompt) = &effects[0] else {
        panic!("expected prompt request")
    };
    assert_eq!(prompt["method"], "session/prompt");
    assert_eq!(protocol.phase, ProtocolPhase::AwaitPrompt);
    protocol
}

fn prompt_response() -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": PROMPT_REQUEST_ID,
        "result": {"stopReason": "end_turn"}
    })
}

fn agent_chunk(content: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "native-session",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": content
            }
        }
    })
}

#[test]
fn unbounded_protocol_loop_binds_session_before_sending_private_prompt() {
    use super::super::stdio_transport::turn_deadline;
    let start = Instant::now();
    let mut protocol = new_protocol(json!({}), "private-stdin-prompt", "");
    let request = protocol.initial_request().unwrap();
    assert_eq!(request["method"], "initialize");
    assert!(!request.to_string().contains("private-stdin-prompt"));
    let mut transport = ScriptedProtocolLoopTransport::messages(
        start,
        vec![
            (Duration::ZERO, initialize_response(true, false)),
            (
                Duration::ZERO,
                json!({
                    "jsonrpc":"2.0","id":SESSION_REQUEST_ID,
                    "result":{"sessionId":"native-session","configOptions":[]}
                }),
            ),
            (
                Duration::from_secs(30),
                agent_chunk(json!({"type":"text","text":"first "})),
            ),
            (
                Duration::from_secs(60),
                agent_chunk(json!({"type":"text","text":"final"})),
            ),
            (Duration::from_secs(60), prompt_response()),
        ],
    );
    transport.events.push_back((
        start + Duration::from_secs(61),
        super::super::events::TransportEvent::StdoutClosed,
    ));
    let deadline = turn_deadline(0);
    assert!(deadline.is_none());
    let (outcome, failure, _, truncated) =
        run_protocol_loop(&mut transport, &mut protocol, deadline);
    assert!(failure.is_none() && !truncated);
    let result = outcome.unwrap();
    assert_eq!(transport.remaining_events(), 1);
    assert_eq!(transport.writes().len(), 2);
    assert_eq!(transport.writes()[0]["method"], "session/new");
    assert!(
        !transport.writes()[0]
            .to_string()
            .contains("private-stdin-prompt")
    );
    let prompt = &transport.writes()[1];
    assert_eq!(prompt["method"], "session/prompt");
    assert_eq!(prompt["params"]["sessionId"], "native-session");
    assert_eq!(
        prompt["params"]["prompt"][0]["text"],
        "private-stdin-prompt"
    );
    assert_eq!(result.output, "first final");
    assert_eq!(result.session_id, "native-session");
    assert_eq!(result.turn_status, "end_turn");
    assert_eq!(result.capabilities.protocol_version, Some(1));
    assert!(matches!(
        result.transitions.last(),
        Some(licoup_agent_adapter_sdk::Transition::Lifecycle(
            licoup_agent_adapter_sdk::LifecycleStage::Completed
        ))
    ));
}

#[test]
fn production_protocol_loop_finishes_only_from_the_prompt_response_signal() {
    let start = Instant::now();
    let hard_deadline = start + Duration::from_millis(350);
    let mut protocol = protocol_awaiting_prompt_response();
    let mut transport = ScriptedProtocolLoopTransport::messages(
        start,
        vec![
            (
                Duration::ZERO,
                agent_chunk(json!({"type": "text", "text": "first "})),
            ),
            (
                Duration::from_millis(90),
                agent_chunk(json!({"type": "text", "text": "second"})),
            ),
            (Duration::from_millis(180), prompt_response()),
        ],
    );

    let (outcome, failure, status_code, stdout_truncated) =
        run_protocol_loop(&mut transport, &mut protocol, Some(hard_deadline));

    let outcome = outcome.expect("valid scripted prompt drain must complete");
    assert!(failure.is_none());
    assert_eq!(status_code, None);
    assert!(!stdout_truncated);
    assert_eq!(outcome.output, "first second");
    assert!(outcome.transitions.iter().any(|transition| matches!(
        transition,
        licoup_agent_adapter_sdk::Transition::Text { text, .. }
            if text == "first second"
    )));
    assert_eq!(transport.now(), start + Duration::from_millis(180));
    assert_eq!(transport.remaining_events(), 0);
    assert!(transport.writes().is_empty());
}

#[test]
fn production_protocol_loop_never_extends_the_explicit_hard_cap() {
    let start = Instant::now();
    let original_request_deadline = start + Duration::from_millis(250);
    let delayed_prompt_response_at = Duration::from_millis(80);
    let mut protocol = protocol_awaiting_prompt_response();
    let mut transport = ScriptedProtocolLoopTransport::messages(
        start,
        vec![
            (
                delayed_prompt_response_at,
                agent_chunk(json!({"type": "text", "text": "one "})),
            ),
            (
                Duration::from_millis(230),
                agent_chunk(json!({"type": "text", "text": "two "})),
            ),
            (
                Duration::from_millis(245),
                agent_chunk(json!({"type": "text", "text": "three"})),
            ),
            (Duration::from_millis(260), prompt_response()),
        ],
    );

    let (outcome, failure, status_code, stdout_truncated) = run_protocol_loop(
        &mut transport,
        &mut protocol,
        Some(original_request_deadline),
    );

    assert!(outcome.is_none());
    assert_eq!(
        failure.as_ref().map(|failure| failure.code.as_str()),
        Some("acp_protocol_timeout")
    );
    assert_eq!(status_code, None);
    assert!(!stdout_truncated);
    assert!(delayed_prompt_response_at > Duration::ZERO);
    assert_eq!(transport.now(), original_request_deadline);
    assert_eq!(transport.remaining_events(), 1);
    assert_eq!(protocol.output, "one two three");
}

#[test]
fn malformed_canary_content_fails_immediately_before_protocol_finish() {
    const MALFORMED_CONTENT_CANARY: &str = "MALFORMED-CONTENT-CANARY";
    let start = Instant::now();
    let hard_deadline = start + Duration::from_millis(300);
    let mut protocol = protocol_awaiting_prompt_response();
    let mut transport = ScriptedProtocolLoopTransport::messages(
        start,
        vec![
            (
                Duration::from_millis(40),
                agent_chunk(json!({"type": "text", "text": "safe"})),
            ),
            (
                Duration::from_millis(80),
                agent_chunk(json!({
                    "type": "text",
                    "text": {"canary": MALFORMED_CONTENT_CANARY}
                })),
            ),
            (
                Duration::from_millis(150),
                agent_chunk(json!({"type": "text", "text": "must-not-run"})),
            ),
        ],
    );

    let (outcome, failure, _, _) =
        run_protocol_loop(&mut transport, &mut protocol, Some(hard_deadline));

    assert!(outcome.is_none());
    assert_eq!(
        failure.as_ref().map(|failure| failure.code.as_str()),
        Some("acp_session_update_invalid")
    );
    assert_eq!(transport.now(), start + Duration::from_millis(80));
    assert_eq!(transport.remaining_events(), 1);
    assert_eq!(protocol.output, "safe");
    assert!(
        !serde_json::to_string(&protocol.events)
            .unwrap()
            .contains(MALFORMED_CONTENT_CANARY)
    );
}

#[test]
fn malformed_notification_before_prompt_response_stops_before_later_response_and_chunk() {
    const MALFORMED_BEFORE_RESPONSE_CANARY: &str = "MALFORMED-BEFORE-RESPONSE-CANARY";
    const UNCONSUMED_VALID_CHUNK: &str = "must-remain-unconsumed";
    let start = Instant::now();
    let hard_deadline = start + Duration::from_millis(300);
    let mut protocol = protocol_awaiting_prompt_response();
    let later_response = prompt_response();
    let later_chunk = agent_chunk(json!({"type": "text", "text": UNCONSUMED_VALID_CHUNK}));
    let mut transport = ScriptedProtocolLoopTransport::messages(
        start,
        vec![
            (
                Duration::from_millis(10),
                agent_chunk(json!({
                    "type": "text",
                    "text": {"canary": MALFORMED_BEFORE_RESPONSE_CANARY}
                })),
            ),
            (Duration::from_millis(20), later_response.clone()),
            (Duration::from_millis(30), later_chunk.clone()),
        ],
    );

    let (outcome, failure, _, _) =
        run_protocol_loop(&mut transport, &mut protocol, Some(hard_deadline));

    assert!(outcome.is_none());
    assert_eq!(
        failure.as_ref().map(|failure| failure.code.as_str()),
        Some("acp_session_update_invalid")
    );
    assert_eq!(transport.now(), start + Duration::from_millis(10));
    assert_eq!(transport.remaining_events(), 2);
    let remaining_messages = transport.remaining_messages();
    assert_eq!(remaining_messages, vec![later_response, later_chunk]);
    assert!(protocol.output.is_empty());
    assert!(protocol.events.is_empty());
}

#[test]
fn reader_limits_and_eof_fail_closed_in_the_protocol_loop() {
    use std::io::Cursor;
    use std::sync::mpsc;

    for (input, code, truncated) in [
        (vec![b'x'; 4097], "acp_protocol_output_limit", true),
        (Vec::new(), "acp_process_exited", false),
    ] {
        let (sender, receiver) = mpsc::sync_channel(ACP_EVENT_CHANNEL_CAPACITY);
        read_protocol_messages(Cursor::new(input), Some(4096), sender);
        let mut protocol = protocol_awaiting_prompt_response();
        let start = Instant::now();
        let mut transport = ScriptedProtocolLoopTransport::messages(start, vec![]);
        transport
            .events
            .push_back((start, receiver.recv().unwrap()));
        let (outcome, failure, _, stdout_truncated) = run_protocol_loop(
            &mut transport,
            &mut protocol,
            Some(start + Duration::from_secs(1)),
        );
        assert!(outcome.is_none());
        let failure = failure.unwrap();
        assert_eq!(failure.code, code);
        assert_eq!(stdout_truncated, truncated);
        if truncated {
            assert_eq!(failure.session_id.as_deref(), Some("native-session"));
            assert_eq!(failure.thread_id.as_deref(), Some("native-session"));
        }
    }
}

#[test]
fn flood_above_queue_capacity_delivers_complete_ordered_output() {
    use super::super::events::TransportEvent;
    use std::io::Cursor;
    use std::sync::mpsc;

    let mut input = Vec::new();
    let mut expected = String::new();
    for index in 0..ACP_EVENT_CHANNEL_CAPACITY + 6 {
        let text = format!("chunk-{index}");
        expected.push_str(&text);
        input.extend(
            acp::encode_json_line(&agent_chunk(json!({"type":"text","text":text}))).unwrap(),
        );
    }
    input.extend(acp::encode_json_line(&prompt_response()).unwrap());
    let (sender, receiver) = mpsc::sync_channel(ACP_EVENT_CHANNEL_CAPACITY);
    let reader =
        std::thread::spawn(move || read_protocol_messages(Cursor::new(input), None, sender));
    let mut protocol = protocol_awaiting_prompt_response();
    let mut effects = Vec::new();
    for event in receiver {
        match event {
            TransportEvent::Frame(line) => effects.extend(protocol.handle_frame(&line).effects),
            TransportEvent::StdoutClosed => break,
            other => panic!("unexpected event: {other:?}"),
        }
    }
    reader.join().unwrap();
    let [ProtocolEffect::Complete(result)] = effects.as_slice() else {
        panic!("expected a single completion")
    };
    assert_eq!(result.output, expected);
    assert!(result.transitions.iter().any(|transition| matches!(
        transition,
        licoup_agent_adapter_sdk::Transition::Text { text, .. }
            if text == &expected
    )));
    assert_eq!(result.turn_status, "end_turn");
}

#[cfg(unix)]
#[test]
fn active_control_writes_only_the_bound_protocol_id_and_unregisters_on_drop() {
    use super::super::control::{ActiveAcpControl, ControlDisposition, cancel_active_turn};
    use super::super::io::write_message;
    use licoup_foundation::platform::process_supervisor::BoundedStdinWriter;
    use licoup_foundation::platform::raw_execution::{
        RawExecutionDirection, RawExecutionObserver, RawExecutionScope,
    };
    use std::os::unix::fs::DirBuilderExt;
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::thread;

    let root = std::env::temp_dir().join(format!("lico-acp-pipe-{}", uuid::Uuid::new_v4()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .unwrap();
    let mut child = Command::new("/bin/cat")
        .env_clear()
        .env("LICOUP_HOME", &root)
        .current_dir(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut writer = BoundedStdinWriter::new(child.stdin.take().unwrap());
    let records = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&records);
    let _scope = RawExecutionScope::enter(Some(RawExecutionObserver::new(
        move |source, direction, text| {
            sink.lock()
                .unwrap()
                .push((source.to_owned(), direction, text.to_owned()));
            Ok(())
        },
    )));
    let prompt = acp::text_prompt_request(
        PROMPT_REQUEST_ID,
        "protocol-session",
        "private-stdin-prompt",
    )
    .unwrap();
    write_message(&mut writer, &prompt).unwrap();
    let mut control = ActiveAcpControl::new("test-control");
    control
        .sync_binding(Some("external-session"), Some("protocol-session"))
        .unwrap();
    assert_eq!(
        cancel_active_turn("other-driver", "external-session"),
        ControlDisposition::NoActiveTurn
    );
    let cancel = thread::spawn(|| cancel_active_turn("test-control", "external-session"));
    while !cancel.is_finished() {
        control.poll(&mut writer).unwrap();
        thread::sleep(Duration::from_millis(1));
    }
    let disposition = cancel.join().unwrap();
    drop(control);
    writer.finish(Duration::from_secs(2)).unwrap();
    let output = child.wait_with_output().unwrap();
    std::fs::remove_dir(root).unwrap();
    assert!(output.status.success());
    assert_eq!(disposition, ControlDisposition::Accepted);
    assert_eq!(
        cancel_active_turn("test-control", "external-session"),
        ControlDisposition::NoActiveTurn
    );
    let records = records.lock().unwrap();
    assert_eq!(records.len(), 2);
    assert!(
        records
            .iter()
            .all(|(source, direction, text)| source == "acp"
                && *direction == RawExecutionDirection::Sent
                && text.ends_with('\n'))
    );
    assert_eq!(
        output.stdout,
        format!("{}{}", records[0].2, records[1].2).as_bytes()
    );
    assert_eq!(
        serde_json::from_str::<Value>(&records[0].2).unwrap(),
        prompt
    );
    let notification: Value = serde_json::from_str(&records[1].2).unwrap();
    assert_eq!(notification["method"], "session/cancel");
    assert_eq!(notification["params"]["sessionId"], "protocol-session");
    assert!(notification.get("id").is_none());
}

#[test]
fn stderr_capture_drains_beyond_the_truncation_threshold() {
    use licoup_foundation::platform::raw_execution::{
        RawExecutionDirection, RawExecutionObserver, RawExecutionScope,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let bytes = Arc::new(AtomicUsize::new(0));
    let captured = Arc::clone(&bytes);
    let _scope = RawExecutionScope::enter(Some(RawExecutionObserver::new(
        move |source, direction, text| {
            assert_eq!(source, "acp");
            assert_eq!(direction, RawExecutionDirection::Stderr);
            captured.fetch_add(text.len(), Ordering::Relaxed);
            Ok(())
        },
    )));
    let truncated = AtomicBool::new(false);
    drain_stderr(
        std::io::Cursor::new(vec![b'x'; 128 * 1024]),
        1024,
        &truncated,
    );
    assert!(truncated.load(Ordering::Relaxed));
    assert_eq!(bytes.load(Ordering::Relaxed), 128 * 1024);
}
