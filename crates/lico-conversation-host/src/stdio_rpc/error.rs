use lico_contracts::errors::{ClientError, ClientErrorCode};

#[path = "error/metadata.rs"]
mod metadata;

pub fn stdio_rpc_client_error(code: &str) -> ClientError {
    let code = serde_json::from_value(serde_json::Value::String(code.to_owned()))
        .unwrap_or(ClientErrorCode::CommandFailed);
    let (stage, component, retryable, recovery) = metadata::for_code(&code);
    ClientError::new(code, stage, component, retryable, recovery)
}

pub fn stdio_rpc_state_failure(code: &str) -> ClientError {
    stdio_rpc_client_error(code)
}

pub fn stdio_rpc_command_error(error: &anyhow::Error) -> ClientError {
    if let Ok(bridge) = crate::ports::cli_bridge() {
        let code = bridge.classify_command_error_code(error);
        return stdio_rpc_client_error(&code);
    }
    stdio_rpc_client_error("command_failed")
}
