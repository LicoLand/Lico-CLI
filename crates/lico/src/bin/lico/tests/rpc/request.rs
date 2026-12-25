use super::*;

#[test]
fn stdio_rpc_parses_exact_method_and_params() {
    let request = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": "request-1",
        "method": "catalog.list",
        "params": {"source": "cache"},
    }))
    .unwrap();

    let parsed = match parse_stdio_rpc_request(&request) {
        Ok(parsed) => parsed,
        Err(error) => panic!("request should parse, error code: {}", error.code),
    };
    assert_eq!(parsed.id, "request-1");
    match parsed.method {
        StdioRpcMethod::Catalog {
            operation, params, ..
        } => {
            assert_eq!(operation, "list");
            assert_eq!(params, json!({"source": "cache"}));
        }
        _ => panic!("expected a catalog request"),
    }
}

#[test]
fn stdio_rpc_parses_numeric_id_preserving_json_type() {
    let request = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "rpc.ping",
    }))
    .unwrap();
    let parsed = parse_stdio_rpc_request(&request).expect("request should parse");
    assert_eq!(parsed.json_id, Some(json!(7)));
    assert_eq!(parsed.id, "7");
}

#[test]
fn stdio_rpc_parses_notification_without_id() {
    let request = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "method": "rpc.ping",
    }))
    .unwrap();
    let parsed = parse_stdio_rpc_request(&request).expect("notification should parse");
    assert_eq!(parsed.json_id, None);
    assert_eq!(parsed.id, "");
}

#[test]
fn stdio_rpc_parses_client_conversation_execute() {
    let request = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": "request-1",
        "method": "client.conversation.execute",
        "params": {"action": "conversation.list", "includeArchived": false},
    }))
    .unwrap();

    let parsed = parse_stdio_rpc_request(&request).expect("request should parse");
    match parsed.method {
        StdioRpcMethod::ClientConversation { params, .. } => {
            assert_eq!(
                params,
                json!({"action": "conversation.list", "includeArchived": false})
            );
        }
        _ => panic!("expected a client conversation request"),
    }
}

#[test]
fn stdio_rpc_parses_persistent_background_dispatch() {
    let request = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": "request-1",
        "method": "agent.conversation.dispatch",
        "params": {
            "agentId": "codex",
            "text": "bounded prompt",
            "conversationId": "conversation:group",
            "membershipId": "membership:codex"
        },
    }))
    .unwrap();

    let parsed = parse_stdio_rpc_request(&request).expect("request should parse");
    match parsed.method {
        StdioRpcMethod::Conversation {
            operation, params, ..
        } => {
            assert_eq!(operation, "dispatch");
            assert_eq!(params["membershipId"], "membership:codex");
        }
        _ => panic!("expected a persistent Conversation dispatch"),
    }
}

#[test]
fn stdio_rpc_parses_strategy_execute() {
    let request = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": "request-1",
        "method": "strategy.execute",
        "params": {
            "action": "strategy.run.active",
            "revisionDigest": "rev",
            "conversationId": "conversation:group"
        },
    }))
    .unwrap();

    let parsed = parse_stdio_rpc_request(&request).expect("request should parse");
    match parsed.method {
        StdioRpcMethod::StrategyExecute { params, .. } => {
            assert_eq!(params["action"], "strategy.run.active");
        }
        _ => panic!("expected a strategy execute request"),
    }
}

#[test]
fn stdio_rpc_parses_cli_execute_args() {
    let request = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": "request-1",
        "method": "cli.execute",
        "params": {"args": ["usage", "summary"]},
    }))
    .unwrap();
    let parsed = parse_stdio_rpc_request(&request).expect("request should parse");
    match parsed.method {
        StdioRpcMethod::Execute { args, .. } => {
            assert_eq!(args, vec!["usage".to_string(), "summary".to_string()]);
        }
        _ => panic!("expected a cli.execute request"),
    }
}

#[test]
fn stdio_rpc_rejects_invalid_envelopes_with_jsonrpc_error_codes() {
    // Not JSON at all -> parse error -32700
    let error = parse_stdio_rpc_request(b"not json").expect_err("invalid JSON must fail");
    assert_eq!(error.code, PARSE_ERROR);
    assert_eq!(error.json_id, Value::Null);

    // Missing/wrong jsonrpc field -> invalid request -32600
    let invalid_protocol = serde_json::to_vec(&json!({
        "jsonrpc": "1.0",
        "id": "request-1",
        "method": "shutdown",
    }))
    .unwrap();
    let error = parse_stdio_rpc_request(&invalid_protocol)
        .expect_err("unsupported protocol must be rejected");
    assert_eq!(error.code, INVALID_REQUEST);

    // portableDataDir inside params -> invalid params -32602, id preserved
    let portable = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": "request-1",
        "method": "cli.execute",
        "params": {"args": ["usage"], "portableDataDir": "/tmp/anywhere"},
    }))
    .unwrap();
    let error = parse_stdio_rpc_request(&portable).expect_err("portableDataDir must be rejected");
    assert_eq!(error.code, INVALID_PARAMS);
    assert_eq!(error.json_id, json!("request-1"));

    // Unknown method -> method not found -32601
    let unknown = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": "request-1",
        "method": "no.such.method",
    }))
    .unwrap();
    let error = parse_stdio_rpc_request(&unknown).expect_err("unknown method must be rejected");
    assert_eq!(error.code, METHOD_NOT_FOUND);
    assert_eq!(error.json_id, json!("request-1"));

    // Invalid id type (bool) -> invalid request
    let bad_id = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": true,
        "method": "rpc.ping",
    }))
    .unwrap();
    let error = parse_stdio_rpc_request(&bad_id).expect_err("bool id must be rejected");
    assert_eq!(error.code, INVALID_REQUEST);

    // Non-object params -> invalid params
    let bad_params = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": "request-1",
        "method": "rpc.ping",
        "params": [1, 2, 3],
    }))
    .unwrap();
    let error = parse_stdio_rpc_request(&bad_params).expect_err("array params must be rejected");
    assert_eq!(error.code, INVALID_PARAMS);
}

#[test]
fn stdio_rpc_execute_rejects_commands_that_require_external_private_stdin() {
    let args = vec![
        "mcp".to_string(),
        "bridge".to_string(),
        "--stdin-json".to_string(),
        "true".to_string(),
    ];

    assert!(rpc_command_reads_external_stdin(&args));
    assert!(!rpc_command_writes_external_stdout(&args));
}

#[test]
fn gateway_client_token_is_never_projected_over_stdio_rpc() {
    let args = vec![
        "gateway".to_string(),
        "client-token".to_string(),
        "--agent".to_string(),
        "codex".to_string(),
    ];
    assert!(rpc_command_writes_external_stdout(&args));
}
