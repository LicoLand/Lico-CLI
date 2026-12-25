use super::*;

fn response_lines(bytes: Vec<u8>) -> Vec<Value> {
    String::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn stdio_rpc_replaces_oversized_response_with_a_bounded_error() {
    // A result frame larger than the protocol maximum is replaced by a bounded
    // JSON-RPC error response.
    let writer = Arc::new(StdioRpcWriter::new(Vec::new()));
    let oversized = json!({"payload": "x".repeat(STDIO_RPC_MAX_RESPONSE_BYTES)});
    write_rpc_success(writer.ordered(), &json!("request-1"), oversized).unwrap();

    let frames = response_lines(recover_stdio_rpc_writer(writer).unwrap());
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["jsonrpc"], "2.0");
    assert_eq!(frames[0]["error"]["code"], -32000);
    assert_eq!(frames[0]["error"]["message"], "response_too_large");
}

#[test]
fn stdio_rpc_progress_frames_are_ordered_before_the_terminal_frame() {
    let writer = Arc::new(StdioRpcWriter::new(Vec::new()));
    write_rpc_stream_event(
        writer.stream(),
        &json!("request-1"),
        "conversation",
        1,
        json!({
            "sessionId": "session-1",
            "turnId": "turn-1",
            "event": "delta",
            "text": "bounded",
        }),
    )
    .unwrap();
    write_stdio_rpc_terminal_success(
        writer.stream(),
        "request-1",
        "workflow-1",
        2,
        json!({"status": "complete"}),
    )
    .unwrap();

    let frames = response_lines(recover_stdio_rpc_writer(writer).unwrap());
    assert_eq!(frames.len(), 2);
    // Stream notification: no id, method licoup.stream.event
    assert_eq!(frames[0]["jsonrpc"], "2.0");
    assert_eq!(frames[0]["method"], "licoup.stream.event");
    assert_eq!(frames[0]["params"]["requestId"], "request-1");
    assert_eq!(frames[0]["params"]["topic"], "conversation");
    assert_eq!(frames[0]["params"]["sequence"], 1);
    assert!(frames[0].get("id").is_none());
    // Terminal response: standard JSON-RPC result frame
    assert_eq!(frames[1]["jsonrpc"], "2.0");
    assert_eq!(frames[1]["id"], "request-1");
    assert_eq!(frames[1]["result"]["status"], "complete");
}

#[test]
fn stdio_rpc_accepts_persistent_progress_before_native_ids_are_bound() {
    let writer = Arc::new(StdioRpcWriter::new(Vec::new()));
    write_rpc_stream_event(
        writer.stream(),
        &json!("request-1"),
        "conversation",
        1,
        json!({
            "event": "agent.turn.processing",
            "sessionId": "",
            "turnId": "",
            "turnHandle": "dispatch-1",
            "conversationId": "conversation-1",
            "cursor": 1,
        }),
    )
    .unwrap();

    let frames = response_lines(recover_stdio_rpc_writer(writer).unwrap());
    assert_eq!(frames.len(), 1);
    assert_eq!(
        frames[0]["params"]["event"]["event"],
        "agent.turn.processing"
    );
}

#[test]
fn stdio_rpc_omits_oversized_stream_events() {
    let writer = Arc::new(StdioRpcWriter::new(Vec::new()));
    let oversized_event = json!({
        "event": "delta",
        "text": "x".repeat(STDIO_RPC_MAX_RESPONSE_BYTES + 1024),
    });
    write_rpc_stream_event(
        writer.stream(),
        &json!("request-1"),
        "conversation",
        1,
        oversized_event,
    )
    .unwrap();

    let frames = response_lines(recover_stdio_rpc_writer(writer).unwrap());
    assert_eq!(frames.len(), 1);
    assert_eq!(
        frames[0]["params"]["event"]["event"],
        "licoup.stream.omitted"
    );
    assert_eq!(frames[0]["params"]["event"]["code"], "event_too_large");
}
