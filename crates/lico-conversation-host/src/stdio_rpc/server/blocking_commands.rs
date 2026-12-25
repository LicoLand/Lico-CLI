use super::super::*;
use super::conversation;
use crate::ports::HostCliOutcome;

#[derive(Clone, Debug)]
pub(super) struct AdmittedRpcCommand {
    pub(super) args: Vec<String>,
    pub(super) path: Vec<String>,
}

impl AdmittedRpcCommand {
    pub(super) fn path(&self) -> Vec<&str> {
        self.path.iter().map(String::as_str).collect()
    }

    pub(super) fn execute(self) -> Result<HostCliOutcome> {
        crate::ports::cli_bridge()?.execute_cli(self.args)
    }
}

pub(super) fn admit_rpc_command(args: Vec<String>) -> Result<AdmittedRpcCommand> {
    let bridge = crate::ports::cli_bridge()?;
    let normalized = bridge.normalize_args(args)?;
    let path = bridge.admit_cli_path(normalized.clone())?;
    Ok(AdmittedRpcCommand {
        args: normalized,
        path,
    })
}

/// Discovery, quota refresh and OS approvals can wait for other processes.
/// The host must keep reading independent RPC frames during those waits.
pub(super) fn admit(args: &[String]) -> Result<Option<AdmittedRpcCommand>> {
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
    let command = admit_rpc_command(args.to_vec())?;
    Ok(matches!(
        command.path().as_slice(),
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

type Executor = dyn Fn(AdmittedRpcCommand) -> Result<HostCliOutcome> + Send + Sync;

pub(super) struct Workers {
    handles: Vec<std::thread::JoinHandle<()>>,
    execute: Arc<Executor>,
}

impl Default for Workers {
    fn default() -> Self {
        Self {
            handles: Vec::new(),
            execute: Arc::new(AdmittedRpcCommand::execute),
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

    pub(super) fn spawn_json<W: Write + Send + 'static>(
        &mut self,
        writer: Arc<StdioRpcWriter<W>>,
        json_id: Option<Value>,
        command: AdmittedRpcCommand,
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
        command: AdmittedRpcCommand,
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
    execution: std::thread::Result<Result<HostCliOutcome>>,
) -> Result<()> {
    let target = writer.lane_target(lane);
    match execution {
        Ok(Ok(HostCliOutcome::Json(value))) => write_stdio_rpc_success_shared(
            target,
            request_id,
            workflow_id,
            json!({"exitCode": 0, "json": value}),
        )?,
        Ok(Ok(HostCliOutcome::Usage)) => write_stdio_rpc_error_shared(
            target,
            Some(request_id),
            Some(workflow_id),
            "command_usage",
        )?,
        Ok(Ok(HostCliOutcome::Streamed)) => write_stdio_rpc_error_shared(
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

fn write_json_result<W: Write>(
    writer: &Arc<StdioRpcWriter<W>>,
    lane: StdioRpcFrameLane,
    id: &Option<Value>,
    execution: std::thread::Result<Result<HostCliOutcome>>,
) -> io::Result<()> {
    match execution {
        Ok(Ok(HostCliOutcome::Json(value))) => super::write_json_success(writer, lane, id, value),
        Ok(Ok(HostCliOutcome::Usage)) => {
            super::write_json_failure(writer, lane, id, "command_usage")
        }
        Ok(Ok(HostCliOutcome::Streamed)) => {
            super::write_json_failure(writer, lane, id, "streaming_command_unsupported")
        }
        Ok(Err(e)) => {
            super::write_json_client_error(writer, lane, id, &stdio_rpc_command_error(&e))
        }
        Err(_) => super::write_json_failure(writer, lane, id, "command_panicked"),
    }
}
