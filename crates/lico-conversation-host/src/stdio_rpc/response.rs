use super::*;
use lico_contracts::errors::ClientError;

pub fn recover_stdio_rpc_writer<W: Write>(writer: Arc<StdioRpcWriter<W>>) -> Result<W> {
    Arc::try_unwrap(writer)
        .map_err(|_| anyhow::anyhow!("stdio RPC writer is still in use"))?
        .into_writer()
        .map_err(anyhow::Error::from)
}

/// Write a JSON-RPC 2.0 success response.
pub fn write_rpc_success<W: Write>(
    target: StdioRpcFrameTarget<'_, W>,
    id: &Value,
    result: Value,
) -> io::Result<()> {
    let response = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    });
    if target.write_frame(STDIO_RPC_MAX_RESPONSE_BYTES, &response)? {
        return Ok(());
    }
    write_rpc_error(target, id, APPLICATION_ERROR, "response_too_large", None)
}

/// Write a JSON-RPC 2.0 error response.
pub fn write_rpc_error<W: Write>(
    target: StdioRpcFrameTarget<'_, W>,
    id: &Value,
    code: i64,
    message: &str,
    data: Option<Value>,
) -> io::Result<()> {
    let mut error_obj = json!({
        "code": code,
        "message": message,
    });
    if let Some(d) = data {
        error_obj["data"] = d;
    }
    let response = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": error_obj,
    });
    if target.write_frame(STDIO_RPC_MAX_RESPONSE_BYTES, &response)? {
        Ok(())
    } else {
        Err(io::Error::other("stdio RPC error response exceeds limit"))
    }
}

/// Write a JSON-RPC 2.0 error from a ClientError (application error -32000).
pub fn write_rpc_client_error<W: Write>(
    target: StdioRpcFrameTarget<'_, W>,
    id: &Value,
    error: &ClientError,
) -> io::Result<()> {
    let data = serde_json::to_value(error).ok();
    write_rpc_error(target, id, APPLICATION_ERROR, "application error", data)
}

/// Write a JSON-RPC 2.0 stream notification (no id, method = licoup.stream.event).
pub fn write_rpc_stream_event<W: Write>(
    target: StdioRpcFrameTarget<'_, W>,
    request_id: &Value,
    topic: &str,
    sequence: u64,
    event: Value,
) -> io::Result<()> {
    // Check for oversized event
    let event_size = serde_json::to_string(&event).map(|s| s.len()).unwrap_or(0);
    let event = if event_size > STDIO_RPC_MAX_RESPONSE_BYTES {
        json!({"event":"licoup.stream.omitted","code":"event_too_large"})
    } else {
        event
    };
    let notification = json!({
        "jsonrpc": "2.0",
        "method": "licoup.stream.event",
        "params": {
            "requestId": request_id,
            "topic": topic,
            "sequence": sequence,
            "event": event,
        }
    });
    if target.write_frame(STDIO_RPC_MAX_RESPONSE_BYTES, &notification)? {
        Ok(())
    } else {
        Err(io::Error::other(
            "stdio RPC stream notification exceeds limit",
        ))
    }
}

/// Write an error for a request that failed during parsing (before dispatch).
/// `id` is `Value::Null` when the request ID could not be recovered.
pub fn write_rpc_request_error<W: Write>(
    target: StdioRpcFrameTarget<'_, W>,
    error: &StdioRpcRequestError,
) -> io::Result<()> {
    write_rpc_error(
        target,
        &error.json_id,
        error.code,
        &error.message,
        error.data.clone(),
    )
}

/// Reconstruct the original JSON id value from its stringified form and the
/// type tag threaded in the legacy `workflow_id` slot ("n" = numeric id).
pub fn typed_id_value(id: &str, workflow_id: &str) -> Value {
    if workflow_id == "n" {
        serde_json::from_str(id).unwrap_or_else(|_| Value::String(id.to_string()))
    } else {
        Value::String(id.to_string())
    }
}

// Legacy compatibility shims — these map old call sites to the new API.
pub fn write_stdio_rpc_success_shared<W: Write>(
    target: StdioRpcFrameTarget<'_, W>,
    id: &str,
    workflow_id: &str,
    result: Value,
) -> io::Result<()> {
    if id.is_empty() {
        // Notification: JSON-RPC 2.0 forbids any response frame.
        return Ok(());
    }
    write_rpc_success(target, &typed_id_value(id, workflow_id), result)
}

pub fn write_stdio_rpc_error_shared<W: Write>(
    target: StdioRpcFrameTarget<'_, W>,
    id: Option<&str>,
    workflow_id: Option<&str>,
    code: &'static str,
) -> io::Result<()> {
    if id == Some("") {
        // Notification: JSON-RPC 2.0 forbids any response frame.
        return Ok(());
    }
    let id_val = id
        .map(|s| typed_id_value(s, workflow_id.unwrap_or("s")))
        .unwrap_or(Value::Null);
    let data = Some(json!({"code": code}));
    write_rpc_error(
        target,
        &id_val,
        APPLICATION_ERROR,
        "application error",
        data,
    )
}

pub fn write_stdio_rpc_client_error_shared<W: Write>(
    target: StdioRpcFrameTarget<'_, W>,
    id: Option<&str>,
    workflow_id: Option<&str>,
    error: &ClientError,
) -> io::Result<()> {
    if id == Some("") {
        // Notification: JSON-RPC 2.0 forbids any response frame.
        return Ok(());
    }
    let id_val = id
        .map(|s| typed_id_value(s, workflow_id.unwrap_or("s")))
        .unwrap_or(Value::Null);
    write_rpc_client_error(target, &id_val, error)
}

pub fn write_stdio_rpc_event<W: Write>(
    target: StdioRpcFrameTarget<'_, W>,
    id: &str,
    workflow_id: &str,
    sequence: u64,
    event: Value,
) -> io::Result<()> {
    let topic = if event.get("partitionKey").is_some() || event.get("changed").is_some() {
        "catalog"
    } else {
        "conversation"
    };
    write_rpc_stream_event(
        target,
        &typed_id_value(id, workflow_id),
        topic,
        sequence,
        event,
    )
}

/// Write a terminal success frame for a streaming request.
pub fn write_stdio_rpc_terminal_success<W: Write>(
    target: StdioRpcFrameTarget<'_, W>,
    id: &str,
    workflow_id: &str,
    _sequence: u64,
    result: Value,
) -> io::Result<()> {
    if id.is_empty() {
        return Ok(());
    }
    write_rpc_success(target, &typed_id_value(id, workflow_id), result)
}

/// Write a terminal error frame for a streaming request.
pub fn write_stdio_rpc_terminal_error<W: Write>(
    target: StdioRpcFrameTarget<'_, W>,
    id: &str,
    workflow_id: &str,
    _sequence: u64,
    error: &lico_contracts::errors::ClientError,
) -> io::Result<()> {
    if id.is_empty() {
        return Ok(());
    }
    write_rpc_client_error(target, &typed_id_value(id, workflow_id), error)
}

/// Encode a value as a bounded NDJSON frame.
pub fn encode_stdio_rpc_frame(value: &Value, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
    let buf = serde_json::to_vec(value)?;
    if buf.len() > max_bytes {
        return Ok(None);
    }
    Ok(Some(buf))
}
