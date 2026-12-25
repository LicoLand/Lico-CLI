use super::super::*;

pub(super) fn get<W: Write>(
    writer: &Arc<StdioRpcWriter<W>>,
    lane: StdioRpcFrameLane,
    request_id: &str,
    workflow_id: &str,
    json_id: &Option<Value>,
    state_request: Value,
    portable_data_dir: Option<PathBuf>,
) -> Result<()> {
    let execution = catch_unwind(AssertUnwindSafe(|| {
        let _guard = PortableDataDirOverrideGuard::set(portable_data_dir);
        let collection = state_request
            .get("collection")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("state_collection_missing"))?;
        crate::ports::cli_bridge()?.state_get(collection)
    }));
    write_result(writer, lane, request_id, workflow_id, json_id, execution)
}

pub(super) fn set<W: Write>(
    writer: &Arc<StdioRpcWriter<W>>,
    lane: StdioRpcFrameLane,
    request_id: &str,
    workflow_id: &str,
    json_id: &Option<Value>,
    state_request: Value,
    portable_data_dir: Option<PathBuf>,
) -> Result<()> {
    let execution = catch_unwind(AssertUnwindSafe(|| {
        let _guard = PortableDataDirOverrideGuard::set(portable_data_dir);
        let collection = state_request
            .get("collection")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("state_collection_missing"))?;
        let document = state_request
            .get("document")
            .cloned()
            .ok_or_else(|| anyhow!("state_document_missing"))?;
        crate::ports::cli_bridge()?.state_set(collection, document)
    }));
    write_result(writer, lane, request_id, workflow_id, json_id, execution)
}

fn write_result<W: Write>(
    writer: &Arc<StdioRpcWriter<W>>,
    lane: StdioRpcFrameLane,
    request_id: &str,
    workflow_id: &str,
    json_id: &Option<Value>,
    execution: std::thread::Result<Result<Value>>,
) -> Result<()> {
    let _ = (request_id, workflow_id);
    let target = writer.lane_target(lane);
    match execution {
        Ok(Ok(result)) => {
            if let Some(id) = json_id {
                write_rpc_success(target, id, result)?;
            }
            Ok(())
        }
        Ok(Err(_)) | Err(_) => {
            if let Some(id) = json_id {
                write_rpc_client_error(
                    target,
                    id,
                    &stdio_rpc_state_failure("state_operation_failed"),
                )?;
            }
            Ok(())
        }
    }
}
