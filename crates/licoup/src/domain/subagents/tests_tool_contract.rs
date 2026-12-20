use super::*;

#[test]
fn native_operation_catalog_is_closed_and_ordered() {
    let catalog = tool_catalog();
    assert_eq!(
        catalog
            .iter()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str))
            .collect::<Vec<_>>(),
        TOOL_NAMES
    );
    assert!(catalog.iter().all(|tool| {
        tool.pointer("/inputSchema/additionalProperties") == Some(&Value::Bool(false))
    }));
}

#[test]
fn validation_is_closed_and_bounds_effect_arguments() {
    let valid = json!({
        "conversationId": "conversation:fixture",
        "membershipId": "membership:fixture",
        "prompt": "bounded task",
        "timeoutMs": 0,
    });
    assert!(validate_tool_arguments(
        "lico_subagent_delegate",
        valid.as_object().unwrap()
    ));
    let mut unknown = valid.as_object().unwrap().clone();
    unknown.insert("provider".into(), json!("codex"));
    assert!(!validate_tool_arguments("lico_subagent_delegate", &unknown));
    let oversized = json!({
        "conversationId": "conversation:fixture",
        "membershipId": "membership:fixture",
        "prompt": "x".repeat(MAX_PROMPT_BYTES + 1),
    });
    assert!(!validate_tool_arguments(
        "lico_subagent_delegate",
        oversized.as_object().unwrap()
    ));
    let whitespace_prompt = json!({
        "conversationId": "conversation:fixture",
        "membershipId": "membership:fixture",
        "prompt": "   ",
    });
    assert!(!validate_tool_arguments(
        "lico_subagent_delegate",
        whitespace_prompt.as_object().unwrap()
    ));
    assert!(validate_tool_arguments(
        "lico_subagent_delegate",
        json!({
            "agent": "claude-code",
            "prompt": "bounded task",
        })
        .as_object()
        .unwrap()
    ));
    assert!(validate_tool_arguments(
        "lico_subagent_delegate",
        json!({
            "prompt": "bounded task",
        })
        .as_object()
        .unwrap()
    ));
    assert!(validate_tool_arguments(
        "lico_subagent_cancel",
        json!({
            "agent": "claude-code",
        })
        .as_object()
        .unwrap()
    ));
    assert!(validate_tool_arguments(
        "lico_subagent_delegate",
        json!({
            "prompt": "bounded task",
            "timeoutMs": 0,
            "timeoutUnbounded": true,
            "taskType": "frontend",
        })
        .as_object()
        .unwrap()
    ));
}

#[test]
fn workflow_execute_accepts_optional_callback_decision_fields() {
    let valid = json!({
        "conversationId": "conversation:fixture",
        "membershipId": "membership:fixture",
        "workflow": {"schema": "licoup.adaptive-flywheel.workflow.v1"},
        "bindings": [],
        "idempotencyKey": "key-1",
        "decision": "advance",
        "callbackStateId": "work",
        "callbackStateVisit": 1,
    });
    assert!(validate_tool_arguments(
        "lico_assistant_workflow_execute",
        valid.as_object().unwrap()
    ));
    // The schema surface declares the decision vocabulary for discovery...
    let catalog = tool_catalog();
    let execute = catalog
        .iter()
        .find(|tool| {
            tool.get("name").and_then(Value::as_str) == Some("lico_assistant_workflow_execute")
        })
        .unwrap();
    let properties = execute.pointer("/inputSchema/properties").unwrap();
    assert_eq!(
        properties.pointer("/decision/enum"),
        Some(&json!(["advance", "return", "terminate"]))
    );
    assert!(properties.get("callbackStateId").is_some());
    assert!(properties.get("callbackStateVisit").is_some());
    // ...while the required list and the closed shape stay untouched.
    assert_eq!(
        execute.pointer("/inputSchema/required"),
        Some(&json!([
            "conversationId",
            "membershipId",
            "workflow",
            "bindings",
            "idempotencyKey"
        ]))
    );
    assert_eq!(
        execute.pointer("/inputSchema/additionalProperties"),
        Some(&Value::Bool(false))
    );
    // Value enforcement stays in the domain: the generic validator only
    // enforces type and bounds.
    let mut out_of_vocabulary = valid.as_object().unwrap().clone();
    out_of_vocabulary.insert("decision".into(), json!("warp"));
    assert!(validate_tool_arguments(
        "lico_assistant_workflow_execute",
        &out_of_vocabulary
    ));
    let mut zero_visit = valid.as_object().unwrap().clone();
    zero_visit.insert("callbackStateVisit".into(), json!(0));
    assert!(!validate_tool_arguments(
        "lico_assistant_workflow_execute",
        &zero_visit
    ));
    let mut typed_wrong = valid.as_object().unwrap().clone();
    typed_wrong.insert("callbackStateVisit".into(), json!("1"));
    assert!(!validate_tool_arguments(
        "lico_assistant_workflow_execute",
        &typed_wrong
    ));
    let mut unknown = valid.as_object().unwrap().clone();
    unknown.insert("verdict".into(), json!("advance"));
    assert!(!validate_tool_arguments(
        "lico_assistant_workflow_execute",
        &unknown
    ));
}

#[test]
fn caller_effect_scope_is_exact_membership_and_conversation_bound() {
    let caller = CallerContext {
        provider_id: ProviderId::parse("codex").unwrap(),
        conversation_id: Some("conversation:one".into()),
        membership_id: Some("membership:caller".into()),
        parent_dispatch_id: None,
        prism_run_lineage: None,
        authenticated: true,
    };
    assert_eq!(
        caller.effect_scope("conversation:one").unwrap(),
        "membership:caller"
    );
    assert_eq!(
        caller.effect_scope("conversation:two").unwrap_err().code,
        "subagent_cross_conversation_rejected"
    );
}
