use super::{AdmittedCommand, CliExecution};
use anyhow::{Result, anyhow};
use serde_json::Value;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::domain::client_conversation::ConversationService;
use licoup_foundation::platform::paths::portable_data_dir;

const MAX_CONVERSATION_SERVICE_ROOTS: usize = 4;
static CONVERSATION_SERVICES: OnceLock<Mutex<VecDeque<(PathBuf, ConversationService)>>> =
    OnceLock::new();

pub(super) fn handle_conversation_execute(mut command: AdmittedCommand) -> Result<CliExecution> {
    let require_running_host = command.option_flag("require-running-host");
    let ensure_host = command.option_flag("ensure-host");
    let input = match command.take_option_json("stdin-json") {
        Some(Value::Object(input)) => Value::Object(input),
        Some(_) => return Err(anyhow!("conversation_request_invalid")),
        None => return Err(anyhow!("conversation_request_required")),
    };
    let room = input["action"]
        .as_str()
        .is_some_and(|action| action.starts_with("conversation.room."));
    if require_running_host || ensure_host || requires_existing_host(&input) {
        let result = crate::platform::conversation_host_client::execute_existing(
            "client.conversation.execute",
            &input,
        );
        if room && !require_running_host {
            return Ok(CliExecution::Json(result.unwrap_or_else(room_error)));
        }
        return Ok(CliExecution::Json(result?));
    }
    // Dispatch-type work needs the persistent host runtime. A one-shot
    // process would open a turn no observer can attach, so it fails closed
    // with the typed transport rejection and performs no Agent work.
    if input.get("action").and_then(Value::as_str) == Some("conversation.dispatch.after-post") {
        return Err(anyhow!(
            crate::domain::client_conversation::PERSISTENT_TRANSPORT_REQUIRED
        ));
    }
    let root = portable_data_dir()?;
    let service = conversation_service(&root)?;
    if room {
        return Ok(CliExecution::Json(
            service
                .execute(input)
                .map(|result| serde_json::json!({"ok":true,"result":result}))
                .unwrap_or_else(room_error),
        ));
    }
    Ok(CliExecution::Json(serde_json::json!({
        "ok": true,
        "result": service.execute(input)?,
    })))
}

/// Governed room operations run only through an already-running persistent
/// host. They never auto-start a host or fall back to a one-shot service.
pub(super) fn requires_existing_host(input: &Value) -> bool {
    let action = input.get("action").and_then(Value::as_str);
    action == Some("conversation.room.mcp")
        || (action == Some("conversation.room.summon")
            && (input.get("mode").and_then(Value::as_str) == Some("async")
                || input.get("verifyProfile").is_some()))
}

fn room_error(err: anyhow::Error) -> Value {
    let reason = match err.to_string().split(':').next().unwrap_or_default() {
        "invalid_request" => "invalid_request",
        "git_command_failed" | "git_apply_failed" | "git_execution_failed" => "sandbox_git_failed",
        code => {
            licoup_application::room::error_code(code).unwrap_or("conversation_state_unavailable")
        }
    };
    serde_json::json!({"ok":false,"error":{"code":reason,"message":reason,"data":{"reason":reason}}})
}

fn conversation_service(root: &Path) -> Result<ConversationService> {
    let services = CONVERSATION_SERVICES.get_or_init(|| Mutex::new(VecDeque::new()));
    let mut services = services
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(position) = services.iter().position(|(candidate, _)| candidate == root) {
        let entry = services
            .remove(position)
            .expect("conversation service position exists");
        let service = entry.1.clone();
        services.push_back(entry);
        return Ok(service);
    }
    let service = ConversationService::open(root)?;
    if services.len() == MAX_CONVERSATION_SERVICE_ROOTS {
        services.pop_front();
    }
    services.push_back((root.to_owned(), service.clone()));
    Ok(service)
}

#[cfg(test)]
mod tests {
    use super::super::execute_cli;
    use super::requires_existing_host;
    use licoup_foundation::platform::paths::set_portable_data_dir_override;

    #[test]
    fn required_host_mode_never_opens_a_local_conversation_store() {
        let root = std::env::temp_dir().join(format!(
            "licoup-required-conversation-host-{}",
            uuid::Uuid::new_v4()
        ));
        let previous = set_portable_data_dir_override(Some(root.clone()));
        let error = execute_cli(vec![
            "conversation".into(),
            "execute".into(),
            "--require-running-host".into(),
            "--stdin-json".into(),
            r#"{"action":"conversation.list"}"#.into(),
        ])
        .expect_err("a missing persistent host must fail closed");
        set_portable_data_dir_override(previous);

        assert_eq!(
            error.to_string(),
            "persistent_conversation_transport_required"
        );
        assert!(!root.exists());
    }

    #[test]
    fn governed_room_requests_require_an_existing_host() {
        use serde_json::json;
        for governed in [
            json!({"action":"conversation.room.mcp"}),
            json!({"action":"conversation.room.summon","mode":"async"}),
            json!({"action":"conversation.room.summon","verifyProfile":"check"}),
        ] {
            assert!(requires_existing_host(&governed), "{governed}");
        }
        for ordinary in [
            json!({"action":"conversation.room.summon"}),
            json!({"action":"conversation.room.summon","mode":"await"}),
            json!({"action":"conversation.room.roster"}),
        ] {
            assert!(!requires_existing_host(&ordinary), "{ordinary}");
        }
    }
}
