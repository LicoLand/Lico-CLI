use super::super::*;
use licoup::domain::client_conversation::ConversationService;

pub(super) fn requires_worker(params: &Value) -> bool {
    params["action"].as_str().is_some_and(|action| {
        action == "conversation.dispatch.after-post"
            || action == "conversation.room.mcp"
            || licoup_application::room::RoomCapability::by_action(action).is_some()
    })
}

pub(super) fn spawn_execute<W>(
    writer: Arc<StdioRpcWriter<W>>,
    request_id: String,
    workflow_id: String,
    params: Value,
    service: ConversationService,
    portable_data_dir: Option<PathBuf>,
) -> io::Result<std::thread::JoinHandle<()>>
where
    W: Write + Send + 'static,
{
    std::thread::Builder::new()
        .name("conversation-worker".to_owned())
        .spawn(move || {
            let _ = execute(
                &writer,
                StdioRpcFrameLane::Stream,
                &request_id,
                &workflow_id,
                params,
                service,
                portable_data_dir,
            );
        })
}

pub(super) fn execute<W: Write>(
    writer: &Arc<StdioRpcWriter<W>>,
    lane: StdioRpcFrameLane,
    request_id: &str,
    workflow_id: &str,
    params: Value,
    service: ConversationService,
    portable_data_dir: Option<PathBuf>,
) -> Result<()> {
    let subagent_host_operation =
        params
            .get("action")
            .and_then(Value::as_str)
            .is_some_and(|action| {
                action.starts_with("conversation.subagent.")
                    || action.starts_with("conversation.room.")
            });
    let execution = catch_unwind(AssertUnwindSafe(|| {
        let _guard = PortableDataDirOverrideGuard::set(portable_data_dir);
        service.execute(params)
    }));
    let target = writer.lane_target(lane);
    match execution {
        Ok(Ok(result)) => write_stdio_rpc_success_shared(
            target,
            request_id,
            workflow_id,
            json!({"ok": true, "result": result}),
        )?,
        Ok(Err(error)) if subagent_host_operation => {
            let reason = subagent_host_error_code(&error);
            write_stdio_rpc_success_shared(
                target,
                request_id,
                workflow_id,
                json!({
                    "ok": false,
                    "error": {"code": reason,"message":reason,"data":{"reason":reason}},
                }),
            )?
        }
        Ok(Err(error))
            if !request_id.is_empty()
                && subagent_host_error_code(&error) != "conversation_state_unavailable" =>
        {
            let reason = subagent_host_error_code(&error);
            let mut data = serde_json::to_value(stdio_rpc_command_error(&error))?;
            data["reason"] = json!(reason);
            write_rpc_error(
                target,
                &typed_id_value(request_id, workflow_id),
                APPLICATION_ERROR,
                reason,
                Some(data),
            )?;
        }
        Ok(Err(error)) => write_stdio_rpc_client_error_shared(
            target,
            Some(request_id),
            Some(workflow_id),
            &stdio_rpc_command_error(&error),
        )?,
        Err(_) => write_stdio_rpc_error_shared(
            target,
            Some(request_id),
            Some(workflow_id),
            "command_panicked",
        )?,
    }
    Ok(())
}

fn subagent_host_error_code(error: &anyhow::Error) -> &'static str {
    match error.to_string().split(':').next().unwrap_or("") {
        "conversation_not_found" => "conversation_not_found",
        "membership_not_found" => "membership_not_found",
        "membership_already_active" => "membership_already_active",
        "conversation_clear_blocked" => "conversation_clear_blocked",
        "profile_revision_stale" => "profile_revision_stale",
        "conversation_revision_stale" => "conversation_revision_stale",
        "unsupported_action" => "unsupported_action",
        "attachment_invalid" => "attachment_invalid",
        "attachment_limit_exceeded" => "attachment_limit_exceeded",
        "attachment_media_unsupported" => "attachment_media_unsupported",
        "attachment_unavailable" => "attachment_unavailable",
        "attachment_remote_unsupported" => "attachment_remote_unsupported",
        "attachment_size_exceeded" => "attachment_size_exceeded",
        "subagent_self_call_rejected" => "subagent_self_call_rejected",
        "subagent_caller_membership_inactive" => "subagent_caller_membership_inactive",
        "subagent_target_membership_inactive" => "subagent_target_membership_inactive",
        "subagent_target_invalid" => "subagent_target_invalid",
        "subagent_duplicate_active_edge" => "subagent_duplicate_active_edge",
        "subagent_parent_dispatch_unavailable" => "subagent_parent_dispatch_unavailable",
        "subagent_cross_conversation_rejected" => "subagent_cross_conversation_rejected",
        "subagent_lineage_caller_mismatch" => "subagent_lineage_caller_mismatch",
        "subagent_repeated_ancestor" | "subagent_lineage_cycle" => "subagent_lineage_cycle",
        "subagent_depth_exceeded" => "subagent_depth_exceeded",
        "subagent_dispatch_not_found" => "subagent_dispatch_not_found",
        "subagent_dispatch_transition_invalid" => "subagent_dispatch_transition_invalid",
        "git_command_failed" | "git_apply_failed" | "git_execution_failed" => "sandbox_git_failed",
        "invalid_request" => "invalid_request",
        code => {
            licoup_application::room::error_code(code).unwrap_or("conversation_state_unavailable")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dispatch_and_room_operations_require_workers() {
        assert!(requires_worker(
            &json!({"action":"conversation.room.summon"})
        ));
        assert!(requires_worker(
            &json!({"action":"conversation.room.sandbox.inspect"})
        ));
        assert!(!requires_worker(&json!({
            "action": "conversation.message.post",
            "mentionedMembershipIds": ["membership:agent"]
        })));
        assert!(!requires_worker(&json!({
            "action": "conversation.message.post",
            "mentionedMembershipIds": []
        })));
        assert!(requires_worker(&json!({
            "action": "conversation.dispatch.after-post",
            "eventId": "event:1",
            "mentionedMembershipIds": ["membership:agent"]
        })));
        assert!(!requires_worker(&json!({
            "action": "conversation.list",
            "mentionedMembershipIds": ["membership:agent"]
        })));
    }

    #[test]
    fn subagent_host_failures_are_reduced_to_stable_safe_codes() {
        assert_eq!(
            subagent_host_error_code(&anyhow::anyhow!("subagent_duplicate_active_edge: private")),
            "subagent_duplicate_active_edge"
        );
        assert_eq!(
            subagent_host_error_code(&anyhow::anyhow!("database path unavailable")),
            "conversation_state_unavailable"
        );
        // Git stderr after the colon never reaches the caller.
        assert_eq!(
            subagent_host_error_code(&anyhow::anyhow!("git_apply_failed:/private/path")),
            "sandbox_git_failed"
        );
    }
}
