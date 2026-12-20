use super::super::*;
use super::conversation;
use licoup::ffi::commands::{AdmittedCommand, CliExecution, admit_cli_command};

/// Discovery, quota refresh and OS approvals can wait for other processes.
/// The host must keep reading independent RPC frames during those waits.
pub(super) fn admit(args: &[String]) -> Result<Option<AdmittedCommand>> {
    let candidate = matches!(args, [family, operation, ..]
        if (family == "targets" || family == "resource-usage") && operation == "scan")
        || matches!(args, [family, operation, ..]
            if family == "agent-usage" && (operation == "scan" || operation == "report"))
        || matches!(args, [family, operation, ..]
            if family == "agent-hub" && operation == "catalog")
        || matches!(args, [family, operation, ..]
            if family == "provider-quota" && operation == "snapshot")
        || matches!(args, [family, scope, operation, ..]
            if family == "llm-gateway" && scope == "credentials" && operation == "migrate");
    let candidate = candidate
        || matches!(
            args.first().map(String::as_str),
            Some("update" | "self-update")
        );
    if !candidate {
        return Ok(None);
    }
    let normalized = licoup::ffi::commands::native_rpc::normalize(args.to_vec())?;
    let command = admit_cli_command(normalized)?;
    Ok(matches!(
        command.path(),
        [
            "update",
            "status" | "check" | "download" | "verify" | "apply"
        ] | ["self-update"]
            | ["targets", "scan"]
            | ["resource-usage", "scan"]
            | ["agent-usage", "scan"]
            | ["agent-usage", "report"]
            | ["agent-hub", "catalog"]
            | ["provider-quota", "snapshot"]
            | ["llm-gateway", "credentials", "migrate"]
    )
    .then_some(command))
}

type Executor = dyn Fn(AdmittedCommand) -> Result<CliExecution> + Send + Sync;

pub(super) struct Workers {
    handles: Vec<std::thread::JoinHandle<()>>,
    execute: Arc<Executor>,
}

impl Default for Workers {
    fn default() -> Self {
        Self {
            handles: Vec::new(),
            execute: Arc::new(AdmittedCommand::execute),
        }
    }
}

impl Workers {
    pub(super) fn reap_finished(&mut self) {
        conversation::reap_finished(&mut self.handles);
    }

    pub(super) fn join_until_completion(&mut self) {
        conversation::join_until_completion(&mut self.handles);
    }

    /// Spawn one admitted command whose success value is the JSON-RPC result
    /// itself, not the `exitCode`/`json` envelope generic CLI execution
    /// reports. Dedicated RPC methods (`targets.scan`, credential writes)
    /// answer their callers in this shape.
    pub(super) fn spawn_json<W: Write + Send + 'static>(
        &mut self,
        writer: Arc<StdioRpcWriter<W>>,
        json_id: Option<Value>,
        command: AdmittedCommand,
        portable_data_dir: Option<PathBuf>,
    ) -> io::Result<()> {
        if !conversation::has_capacity(&self.handles) {
            return Err(io::Error::other("RPC command capacity exhausted"));
        }
        let execute = Arc::clone(&self.execute);
        let worker = std::thread::Builder::new()
            .name("rpc-blocking-command".to_owned())
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    let _guard = PortableDataDirOverrideGuard::set(portable_data_dir);
                    execute(command)
                }));
                let _ = write_json_result(&writer, StdioRpcFrameLane::Stream, &json_id, result);
            })?;
        self.handles.push(worker);
        Ok(())
    }

    pub(super) fn spawn<W: Write + Send + 'static>(
        &mut self,
        writer: Arc<StdioRpcWriter<W>>,
        request_id: String,
        workflow_id: String,
        command: AdmittedCommand,
        portable_data_dir: Option<PathBuf>,
    ) -> io::Result<()> {
        if !conversation::has_capacity(&self.handles) {
            return Err(io::Error::other("RPC command capacity exhausted"));
        }
        let execute = Arc::clone(&self.execute);
        let worker = std::thread::Builder::new()
            .name("rpc-blocking-command".to_owned())
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    let _guard = PortableDataDirOverrideGuard::set(portable_data_dir);
                    execute(command)
                }));
                let _ = write_result(
                    &writer,
                    StdioRpcFrameLane::Stream,
                    &request_id,
                    &workflow_id,
                    result,
                );
            })?;
        self.handles.push(worker);
        Ok(())
    }
}

pub(super) fn write_result<W: Write>(
    writer: &Arc<StdioRpcWriter<W>>,
    lane: StdioRpcFrameLane,
    request_id: &str,
    workflow_id: &str,
    execution: std::thread::Result<Result<CliExecution>>,
) -> Result<()> {
    let target = writer.lane_target(lane);
    match execution {
        Ok(Ok(CliExecution::Json(value))) => write_stdio_rpc_success_shared(
            target,
            request_id,
            workflow_id,
            json!({"exitCode": 0, "json": value}),
        )?,
        Ok(Ok(CliExecution::Usage)) => write_stdio_rpc_error_shared(
            target,
            Some(request_id),
            Some(workflow_id),
            "command_usage",
        )?,
        Ok(Ok(CliExecution::Streamed)) => write_stdio_rpc_error_shared(
            target,
            Some(request_id),
            Some(workflow_id),
            "streaming_command_unsupported",
        )?,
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

#[cfg(test)]
#[path = "blocking_commands_tests.rs"]
mod tests;

/// Write one command execution in the dedicated-method shape: the success
/// value is the result itself. Error mapping matches `write_result` exactly.
fn write_json_result<W: Write>(
    writer: &Arc<StdioRpcWriter<W>>,
    lane: StdioRpcFrameLane,
    id: &Option<Value>,
    execution: std::thread::Result<Result<CliExecution>>,
) -> io::Result<()> {
    match execution {
        Ok(Ok(CliExecution::Json(value))) => super::write_json_success(writer, lane, id, value),
        Ok(Ok(CliExecution::Usage)) => super::write_json_failure(writer, lane, id, "command_usage"),
        Ok(Ok(CliExecution::Streamed)) => {
            super::write_json_failure(writer, lane, id, "streaming_command_unsupported")
        }
        Ok(Err(e)) => {
            super::write_json_client_error(writer, lane, id, &stdio_rpc_command_error(&e))
        }
        Err(_) => super::write_json_failure(writer, lane, id, "command_panicked"),
    }
}
