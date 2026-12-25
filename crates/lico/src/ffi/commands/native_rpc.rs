//! Native CLI admission and presentation for the persistent RPC surface.

use super::{AdmittedCommand, CliExecution};
use crate::contracts::conversation_protocol::ConversationProtocolMethod;
use crate::platform::conversation_host_client::{self, HostResponse};
use anyhow::{Result, anyhow};
use serde_json::Value;
use std::io::{self, Read, Write};

pub use crate::platform::conversation_host_client::HostOutput;

pub fn host_steer_request(params: &Value) -> Result<Value> {
    conversation_host_client::request_for_wire_method(
        ConversationProtocolMethod::AgentConversationSteer.as_str(),
        params,
    )
}

/// Normalize user-facing commands into their canonical CLI routes.
///
/// `resource scan` is a short alias for `resource-usage scan`.
/// `state get`/`state set` accept `--collection <name>` as an alternative to
/// the positional collection argument, and `--stdin` instead of a positional
/// document payload. Trailing `--json` is stripped (it only affects output
/// formatting, not command routing).
pub fn normalize(args: Vec<String>) -> Result<Vec<String>> {
    let mut result = args;
    // Strip trailing --json (output formatting flag, not a routing token)
    if result.last().is_some_and(|a| a == "--json") {
        result.pop();
    }
    if result.len() >= 2 && result[0] == "resource" && result[1] == "scan" {
        result[0] = "resource-usage".to_owned();
    }
    // Normalize state get/set --collection into positional
    if result.len() >= 2 && result[0] == "state" {
        let sub = result[1].as_str();
        if sub == "get" || sub == "set" {
            let mut positional = Vec::new();
            let mut i = 2;
            // Collect existing positionals before any options
            while i < result.len() && !result[i].starts_with('-') {
                positional.push(result[i].clone());
                i += 1;
            }
            // Scan remaining tokens for --collection and --stdin
            let mut stdin_mode = false;
            let mut collection_opt = None;
            let mut document_opt = None;
            let mut unrecognized = Vec::new();
            while i < result.len() {
                match result[i].as_str() {
                    "--collection" if i + 1 < result.len() => {
                        collection_opt = Some(result[i + 1].clone());
                        i += 2;
                    }
                    "--document" if i + 1 < result.len() => {
                        document_opt = Some(result[i + 1].clone());
                        i += 2;
                    }
                    "--stdin" => {
                        stdin_mode = true;
                        i += 1;
                    }
                    _ => {
                        unrecognized.push(result[i].clone());
                        i += 1;
                    }
                }
            }
            // Rebuild: state <sub> [collection] [payload]
            let mut normalized = vec!["state".to_string(), sub.to_string()];
            let positional_count = positional.len();
            if !positional.is_empty() {
                normalized.extend(positional);
            } else if let Some(coll) = collection_opt {
                normalized.push(coll);
            }
            if sub == "set" && !stdin_mode && positional_count < 2 {
                // `--document <json>` is the option spelling of the positional
                // payload, mirroring how `--collection` spells the first one.
                if let Some(document) = document_opt {
                    normalized.push(document);
                }
            }
            if sub == "set" && stdin_mode {
                // `state set <collection> --stdin` reads the document payload
                // from stdin: keep the marker in the payload position so
                // materialize_private_stdin_json substitutes the piped JSON
                // exactly where admission expects the positional payload.
                normalized.push("--stdin".to_string());
            }
            // Unknown tokens survive normalization so command admission can
            // still reject them with the stable unknown-option error class.
            normalized.extend(unrecognized);
            return Ok(normalized);
        }
    }
    Ok(result)
}

/// Check whether the args name a direct host-RPC method call that bypasses
/// CLI admission. Returns `Some(request)` for host-routed commands, `None`
/// for commands that follow the normal admission path.
///
/// `catalog <operation> [--params <json>]` routes through the shared
/// persistent host rather than opening a process-local catalog runtime, so
/// mutations wake live `catalog.observe` subscribers in the host and every
/// client reads one converged engine state.
pub fn named_request(args: &[String]) -> Result<Option<Value>> {
    if args.len() < 2 || args[0] != "catalog" {
        return Ok(None);
    }
    const OPERATIONS: &[&str] = &[
        "status",
        "list",
        "refresh",
        "invalidate",
        "reconnect",
        "purge",
        "observe",
        "receipt",
    ];
    let operation = args[1].as_str();
    if !OPERATIONS.contains(&operation) {
        return Ok(None);
    }
    let mut params = Value::Object(serde_json::Map::new());
    let mut index = 2;
    while index < args.len() {
        if args[index] == "--params" && index + 1 < args.len() {
            params =
                serde_json::from_str(&args[index + 1]).map_err(|_| anyhow!("invalid_params"))?;
            index += 2;
        } else {
            index += 1;
        }
    }
    let method = ConversationProtocolMethod::from_wire(&format!("catalog.{operation}"))
        .ok_or_else(|| anyhow!("invalid_method"))?;
    Ok(Some(conversation_host_client::request_for_wire_method(
        method.as_str(),
        &params,
    )?))
}

/// Validate before the executable starts a host or touches client state.
pub fn request_for_command(command: &AdmittedCommand) -> Result<Option<(Value, HostOutput)>> {
    let (method, output) = match command.path() {
        ["rpc", "call"] => (
            ConversationProtocolMethod::from_wire(command.required_text("method"))
                .ok_or_else(|| anyhow!("invalid_method"))?,
            HostOutput::Frames,
        ),
        ["conversation", "execute"] => (
            ConversationProtocolMethod::ClientConversationExecute,
            HostOutput::Result,
        ),
        ["strategy", "execute"] => (
            ConversationProtocolMethod::StrategyExecute,
            HostOutput::Result,
        ),
        _ => return Ok(None),
    };
    let params = command
        .option_json("stdin-json")
        .ok_or_else(|| anyhow!("invalid_params"))?;
    if command.path() == ["conversation", "execute"]
        && super::client_conversation::requires_existing_host(params)
    {
        return Ok(None);
    }
    Ok(Some((
        conversation_host_client::request_for_wire_method(method.as_str(), params)?,
        output,
    )))
}

pub(super) fn handle_rpc_call(command: AdmittedCommand) -> Result<CliExecution> {
    let method = ConversationProtocolMethod::from_wire(command.required_text("method"))
        .ok_or_else(|| anyhow!("invalid_method"))?;
    let params = command
        .option_json("stdin-json")
        .ok_or_else(|| anyhow!("invalid_params"))?;
    let request = conversation_host_client::request_for_wire_method(method.as_str(), params)?;
    let stream = crate::platform::conversation_host_transport::connect_existing()
        .map_err(|_| anyhow!("persistent_conversation_transport_required"))?;
    execute_host_call(stream, request, io::stdout().lock(), HostOutput::Frames)
}

/// Project the platform's neutral response into the CLI presentation result.
pub fn execute_host_call(
    stream: impl Read + Write,
    request: Value,
    output: impl Write,
    mode: HostOutput,
) -> Result<CliExecution> {
    Ok(
        match conversation_host_client::execute_host_call(stream, request, output, mode)? {
            HostResponse::Json(value) => CliExecution::Json(value),
            HostResponse::Streamed => CliExecution::Streamed,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::conversation_protocol::CONVERSATION_PROTOCOL_METHODS;
    use crate::ffi::commands::admit_cli_command;

    #[test]
    fn resource_scan_alias_admits_the_canonical_resource_usage_route() {
        let args = normalize(
            ["resource", "scan", "--json"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        )
        .expect("resource scan alias must normalize");
        assert_eq!(args, vec!["resource-usage", "scan"]);
        assert!(admit_cli_command(args).is_ok());
    }

    fn admitted(method: &str, params: &str) -> AdmittedCommand {
        admit_cli_command(
            ["rpc", "call", method, "--stdin-json", params]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        )
        .unwrap()
    }

    #[test]
    fn every_generated_native_method_has_a_cli_call() {
        // Server-meta methods are answered by the stdio server itself and are
        // never forwarded through `rpc call` into the persistent host.
        const SERVER_META_METHODS: [&str; 5] = [
            "cli.execute",
            "rpc.ping",
            "system.ping",
            "rpc.cancel",
            "$/cancelRequest",
        ];
        for method in CONVERSATION_PROTOCOL_METHODS
            .iter()
            .filter(|method| !SERVER_META_METHODS.contains(*method))
        {
            let params = if *method == "execute" {
                r#"{"args":["commands"]}"#
            } else {
                "{}"
            };
            let (frame, mode) = request_for_command(&admitted(method, params))
                .unwrap()
                .unwrap();
            assert_eq!(frame["method"], *method);
            assert_eq!(mode, HostOutput::Frames);
            assert_eq!(frame["jsonrpc"], "2.0");
        }
        assert!(request_for_command(&admitted("unknown-private-method", "{}")).is_err());
        assert!(request_for_command(&admitted("execute", "{}")).is_err());
        assert!(request_for_command(&admitted("catalog.list", "[]")).is_err());
    }

    #[test]
    fn governed_conversation_execute_stays_on_the_local_command_path() {
        let command = |body: &str| {
            admit_cli_command(
                ["conversation", "execute", "--stdin-json", body]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            )
            .unwrap()
        };
        for governed in [
            r#"{"action":"conversation.room.mcp"}"#,
            r#"{"action":"conversation.room.summon","mode":"async"}"#,
            r#"{"action":"conversation.room.summon","verifyProfile":"check"}"#,
        ] {
            assert!(request_for_command(&command(governed)).unwrap().is_none());
        }
        for ordinary in [
            r#"{"action":"conversation.room.summon","mode":"await"}"#,
            r#"{"action":"conversation.room.roster"}"#,
        ] {
            assert!(request_for_command(&command(ordinary)).unwrap().is_some());
        }
    }
}
