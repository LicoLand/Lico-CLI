use super::*;

#[path = "request/io_policy.rs"]
mod io_policy;
pub use io_policy::{rpc_command_reads_external_stdin, rpc_command_writes_external_stdout};

fn json_id_to_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn err(json_id: &Value, code: i64, message: &str) -> StdioRpcRequestError {
    StdioRpcRequestError {
        code,
        message: message.into(),
        data: request_error_data(code),
        json_id: json_id.clone(),
    }
}

fn err_with_id(id: &Option<Value>, code: i64, message: &str) -> StdioRpcRequestError {
    let json_id = id.clone().unwrap_or(Value::Null);
    StdioRpcRequestError {
        code,
        message: message.into(),
        data: request_error_data(code),
        json_id,
    }
}

/// Typed wire code the desktop client decodes from `error.data.code`, so a
/// parse-level rejection surfaces the same typed failure as a dispatch one.
fn request_error_data(code: i64) -> Option<Value> {
    (code == INVALID_PARAMS).then(|| json!({"code": "invalid_params"}))
}

/// Parse one NDJSON line as a JSON-RPC 2.0 request.
#[allow(clippy::result_large_err)]
pub fn parse_stdio_rpc_request(
    bytes: &[u8],
) -> std::result::Result<StdioRpcRequest, StdioRpcRequestError> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|_| err(&Value::Null, PARSE_ERROR, "Parse error"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| err(&Value::Null, INVALID_REQUEST, "Invalid Request"))?;

    // Validate jsonrpc field
    match obj.get("jsonrpc").and_then(Value::as_str) {
        Some("2.0") => {}
        _ => return Err(err(&Value::Null, INVALID_REQUEST, "Invalid Request")),
    }

    // Validate method field
    let method_str = match obj.get("method").and_then(Value::as_str) {
        Some(m) => m.to_string(),
        _ => return Err(err(&Value::Null, INVALID_REQUEST, "Invalid Request")),
    };

    // Extract and validate id (string, integer, or absent for notifications)
    let id = match obj.get("id") {
        Some(v) if v.is_string() || v.is_number() => Some(v.clone()),
        Some(_) => return Err(err(&Value::Null, INVALID_REQUEST, "Invalid Request")),
        None => None,
    };

    // Extract params (must be object if present)
    let params = match obj.get("params") {
        Some(v) if v.is_object() => v.clone(),
        Some(_) => return Err(err_with_id(&id, INVALID_PARAMS, "Invalid params")),
        None => json!({}),
    };

    // Reject portableDataDir in params
    if params.get("portableDataDir").is_some() {
        return Err(err_with_id(&id, INVALID_PARAMS, "Invalid params"));
    }

    let lane = reply_lane_for_method(&method_str);
    let method = match method_str.as_str() {
        "cli.execute" => {
            let args = params
                .get("args")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            StdioRpcMethod::Execute {
                args,
                portable_data_dir: None,
            }
        }
        "rpc.ping" | "system.ping" => StdioRpcMethod::RpcPing,
        "rpc.cancel" | "$/cancelRequest" => StdioRpcMethod::RpcCancel { params },
        "shutdown" => StdioRpcMethod::Shutdown { params },
        "state.get" => {
            let collection = params
                .get("collection")
                .and_then(Value::as_str)
                .unwrap_or("settings");
            if lico_contracts::client_state::find_collection_contract(collection).is_none() {
                return Err(err_with_id(&id, INVALID_PARAMS, "Invalid params"));
            }
            StdioRpcMethod::StateGet {
                request: json!({ "collection": collection }),
                portable_data_dir: None,
            }
        }
        "state.set" => {
            // The params collection owns the document: fill the document's
            // collection/schema fields from it before typed validation so
            // partial documents round-trip exactly like the CLI positional form.
            let mut normalized = params.clone();
            if let Some(collection) = normalized.get("collection").cloned()
                && let Some(document) = normalized
                    .get_mut("document")
                    .and_then(Value::as_object_mut)
            {
                document
                    .entry("collection".to_owned())
                    .or_insert(collection);
            }
            let collection = normalized
                .get("collection")
                .and_then(Value::as_str)
                .unwrap_or("");
            if lico_contracts::client_state::find_collection_contract(collection).is_none()
                || !normalized.get("document").is_some_and(Value::is_object)
            {
                return Err(err_with_id(&id, INVALID_PARAMS, "Invalid params"));
            }
            StdioRpcMethod::StateSet {
                request: normalized,
                portable_data_dir: None,
            }
        }
        "client.conversation.execute" => StdioRpcMethod::ClientConversation {
            params,
            portable_data_dir: None,
        },
        "strategy.execute" => StdioRpcMethod::StrategyExecute {
            params,
            portable_data_dir: None,
        },
        m if m.starts_with("catalog.") => {
            let operation = m.strip_prefix("catalog.").unwrap_or(m).to_string();
            StdioRpcMethod::Catalog {
                operation,
                params,
                portable_data_dir: None,
            }
        }
        m if m.starts_with("agent.conversation.") => {
            let operation = m
                .strip_prefix("agent.conversation.")
                .unwrap_or(m)
                .to_string();
            StdioRpcMethod::Conversation {
                operation,
                params,
                portable_data_dir: None,
            }
        }
        m if m.starts_with("selection.") => {
            let operation = m.strip_prefix("selection.").unwrap_or(m);
            let request = SelectionRequest::parse(operation, params).map_err(|code| {
                let mut e = err_with_id(&id, INVALID_PARAMS, "Invalid params");
                e.data = Some(json!({"code": code}));
                e
            })?;
            StdioRpcMethod::Selection {
                request,
                portable_data_dir: None,
            }
        }
        "cli.selfUpdate" | "update.status" | "update.check" | "update.download"
        | "update.verify" | "update.apply" => {
            let mut args = match method_str.strip_prefix("update.") {
                Some(action) => vec!["update".to_string(), action.to_string()],
                None => vec!["self-update".to_string()],
            };
            for (key, value) in params.as_object().expect("validated object") {
                let name = match key.as_str() {
                    "check" | "force" => {
                        let enabled = value
                            .as_bool()
                            .ok_or_else(|| err_with_id(&id, INVALID_PARAMS, "Invalid params"))?;
                        if enabled {
                            args.push(format!("--{key}"));
                        }
                        continue;
                    }
                    "repo" | "source" | "execute" => key.as_str(),
                    "manifestPath" => "manifest-path",
                    "stateRoot" => "state-root",
                    "dataRoot" => "data-root",
                    "stagingRoot" => "staging-root",
                    "revocationPath" => "revocation-path",
                    "sourcePath" => "source-path",
                    "installRoot" => "install-root",
                    "guiPid" => "gui-pid",
                    "targetReleaseTrack" => "target-release-track",
                    "waitForScript" => "wait-for-script",
                    _ => return Err(err_with_id(&id, INVALID_PARAMS, "Invalid params")),
                };
                let value = match (name, value) {
                    ("execute" | "wait-for-script", Value::Bool(v)) => v.to_string(),
                    ("gui-pid", Value::Number(v)) if v.is_u64() => v.to_string(),
                    (_, Value::String(v)) if !v.starts_with("--") => v.clone(),
                    _ => return Err(err_with_id(&id, INVALID_PARAMS, "Invalid params")),
                };
                args.extend([format!("--{name}"), value]);
            }
            StdioRpcMethod::UpdateCommand { args }
        }
        "targets.scan" => StdioRpcMethod::TargetsScan { params },
        "targets.add" => StdioRpcMethod::TargetsAdd { params },
        "gateway.credentials.create" => StdioRpcMethod::GatewayCredentialsCreate { params },
        "gateway.credentials.update" => StdioRpcMethod::GatewayCredentialsUpdate { params },
        "data.home.status" => StdioRpcMethod::DataHomeStatus,
        "data.home.relocate" => StdioRpcMethod::DataHomeRelocate { params },
        "data.home.recover" => StdioRpcMethod::DataHomeRecover { params },
        "data.home.cleanup" => StdioRpcMethod::DataHomeCleanup { params },
        _ => return Err(err_with_id(&id, METHOD_NOT_FOUND, "Method not found")),
    };

    // `workflow_id` is a legacy internal field repurposed as the id type tag:
    // "n" when the original JSON id was a number, "s" for a string. It is
    // threaded alongside the stringified id through every streaming worker so
    // output framing can reconstruct the original JSON type losslessly.
    let (string_id, wf_id) = match &id {
        Some(v) => (
            json_id_to_string(v),
            if v.is_number() { "n" } else { "s" }.to_string(),
        ),
        None => (String::new(), String::new()),
    };
    Ok(StdioRpcRequest {
        id: string_id,
        workflow_id: wf_id,
        method,
        json_id: id,
        lane,
    })
}

fn reply_lane_for_method(method: &str) -> StdioRpcFrameLane {
    match method {
        "rpc.cancel"
        | "$/cancelRequest"
        | "agent.conversation.cancel"
        | "agent.conversation.steer"
        | "agent.conversation.stop"
        | "agent.conversation.force.preview"
        | "agent.conversation.force.confirm"
        | "agent.conversation.execution.detach" => StdioRpcFrameLane::Control,
        _ => StdioRpcFrameLane::Ordered,
    }
}
