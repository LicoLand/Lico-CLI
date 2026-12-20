use super::*;
use licoup::domain::client_conversation::ConversationService;
use licoup::platform::runtime_adapters::RuntimeAdapterError;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, OnceLock};
use std::time::Duration;

const MAX_CONVERSATION_SERVICE_ROOTS: usize = 4;

#[derive(Default)]
struct ConversationServices {
    entries: VecDeque<(Option<PathBuf>, ConversationService)>,
}

/// One cancellable in-flight operation on this session: a catalog observer
/// waiting on its notice condvar, or a conversation turn the runtime owns.
struct CancellationEntry {
    flag: AtomicBool,
    notice: (Mutex<()>, Condvar),
    turn_handle: Mutex<Option<String>>,
}

impl CancellationEntry {
    fn new() -> Self {
        Self {
            flag: AtomicBool::new(false),
            notice: (Mutex::new(()), Condvar::new()),
            turn_handle: Mutex::new(None),
        }
    }
}

type CancelRegistry = Arc<Mutex<HashMap<String, Arc<CancellationEntry>>>>;

/// Process-wide catalog mutation generation. Every refresh/invalidate/purge/
/// reconnect dispatched in this process bumps it, so catalog.observe
/// subscriptions — fed by RPC frames or by one-shot CLI operations routed
/// through this same host — wake without polling SQLite.
static CATALOG_CHANGE_HUB: OnceLock<Arc<(Mutex<u64>, Condvar)>> = OnceLock::new();

fn catalog_change_hub() -> Arc<(Mutex<u64>, Condvar)> {
    Arc::clone(CATALOG_CHANGE_HUB.get_or_init(|| Arc::new((Mutex::new(0), Condvar::new()))))
}

fn notify_catalog_changed() {
    let hub = catalog_change_hub();
    let (lock, cv) = &*hub;
    {
        let mut generation = lock.lock().unwrap_or_else(|poison| poison.into_inner());
        *generation += 1;
    }
    cv.notify_all();
}

fn catalog_generation() -> u64 {
    let hub = catalog_change_hub();
    *hub.0.lock().unwrap_or_else(|poison| poison.into_inner())
}

#[path = "server/client_conversation.rs"]
mod client_conversation;
#[path = "server/conversation.rs"]
mod conversation;
pub(crate) use conversation::PersistentConversationRuntime;
#[path = "server/blocking_commands.rs"]
mod blocking_commands;
#[cfg(test)]
#[path = "server/data_home_tests.rs"]
mod data_home_tests;
#[path = "server/state.rs"]
mod state;
#[cfg(test)]
#[path = "server/work_control_routing_tests.rs"]
mod work_control_routing_tests;

#[cfg(test)]
pub(crate) fn serve_stdio_rpc<R, W, F>(reader: R, writer: W, execute: F) -> Result<W>
where
    R: BufRead,
    W: Write + Send + 'static,
    F: FnMut(Vec<String>, Option<PathBuf>) -> Result<licoup::ffi::commands::CliExecution>,
{
    serve_stdio_rpc_inner(
        reader,
        writer,
        execute,
        None,
        None,
        false,
        blocking_commands::Workers::default(),
    )
}

/// One-shot bridge reserved for the data-home relocation owner. Its process
/// deliberately has no shared data-home lease, so only this operation may
/// acquire the exclusive relocation lease.
pub(crate) fn serve_data_home_stdio_rpc<R, W, F>(reader: R, writer: W, execute: F) -> Result<W>
where
    R: BufRead,
    W: Write + Send + 'static,
    F: FnMut(Vec<String>, Option<PathBuf>) -> Result<licoup::ffi::commands::CliExecution>,
{
    serve_stdio_rpc_inner(
        reader,
        writer,
        execute,
        None,
        None,
        true,
        blocking_commands::Workers::default(),
    )
}

#[cfg(test)]
pub(crate) fn serve_stdio_rpc_with_runtime<R, W, F>(
    reader: R,
    writer: W,
    execute: F,
    conversation_runtime: PersistentConversationRuntime,
) -> Result<W>
where
    R: BufRead,
    W: Write + Send + 'static,
    F: FnMut(Vec<String>, Option<PathBuf>) -> Result<licoup::ffi::commands::CliExecution>,
{
    serve_stdio_rpc_inner(
        reader,
        writer,
        execute,
        Some((conversation_runtime, None)),
        None,
        false,
        blocking_commands::Workers::default(),
    )
}

#[cfg(test)]
pub(crate) fn serve_stdio_rpc_with_persistent_conversation<R, W, F>(
    reader: R,
    writer: W,
    execute: F,
    conversation_runtime: PersistentConversationRuntime,
    conversation_service: ConversationService,
) -> Result<W>
where
    R: BufRead,
    W: Write + Send + 'static,
    F: FnMut(Vec<String>, Option<PathBuf>) -> Result<licoup::ffi::commands::CliExecution>,
{
    serve_stdio_rpc_inner(
        reader,
        writer,
        execute,
        Some((conversation_runtime, Some(conversation_service))),
        None,
        false,
        blocking_commands::Workers::default(),
    )
}

pub(crate) fn serve_host_session<R, W, F>(
    reader: R,
    writer: W,
    execute: F,
    host: Arc<conversation_host::HostConversations>,
) -> Result<W>
where
    R: BufRead,
    W: Write + Send + 'static,
    F: FnMut(Vec<String>, Option<PathBuf>) -> Result<licoup::ffi::commands::CliExecution>,
{
    serve_stdio_rpc_inner(
        reader,
        writer,
        execute,
        None,
        Some(host),
        false,
        blocking_commands::Workers::default(),
    )
}

fn serve_stdio_rpc_inner<R, W, F>(
    mut reader: R,
    writer: W,
    mut execute: F,
    initial: Option<(PersistentConversationRuntime, Option<ConversationService>)>,
    host: Option<Arc<conversation_host::HostConversations>>,
    data_home_rpc_enabled: bool,
    mut blocking_commands: blocking_commands::Workers,
) -> Result<W>
where
    R: BufRead,
    W: Write + Send + 'static,
    F: FnMut(Vec<String>, Option<PathBuf>) -> Result<licoup::ffi::commands::CliExecution>,
{
    let writer = Arc::new(StdioRpcWriter::new(writer));
    let cancellations: CancelRegistry = Arc::new(Mutex::new(HashMap::new()));
    let mut conversation_workers = Vec::new();
    let mut conversation_services = ConversationServices::default();
    let (mut conversation_runtime, initial_conversation_service) = initial.unzip();
    let mut _client = None;
    if let Some(service) = initial_conversation_service.flatten() {
        // The host (or test) already bound this instance. Re-binding here
        // would replace a typed admitted/held cognition port with the
        // generic public binder and hide the actual listener owner.
        conversation_services.entries.push_back((None, service));
    }
    loop {
        conversation::reap_finished(&mut conversation_workers);
        blocking_commands.reap_finished();
        let line = read_stdio_rpc_line(&mut reader, STDIO_RPC_MAX_REQUEST_BYTES)?;
        let bytes = match line {
            StdioRpcLine::Eof => {
                // The observer disappeared; the dispatched work did not. Keep
                // this native host alive until every Agent reaches a terminal
                // state. Only the explicit conversation cancel operation may
                // interrupt a running turn.
                conversation::join_until_completion(&mut conversation_workers);
                blocking_commands.join_until_completion();
                return recover_stdio_rpc_writer(writer);
            }
            StdioRpcLine::TooLarge => {
                write_stdio_rpc_error_shared(writer.ordered(), None, None, "request_too_large")?;
                continue;
            }
            StdioRpcLine::Request(bytes) => bytes,
        };
        let request = match parse_stdio_rpc_request(&bytes) {
            Ok(request) => request,
            Err(error) => {
                write_rpc_request_error(writer.ordered(), &error)?;
                continue;
            }
        };
        let data_home_mutation = matches!(
            &request.method,
            StdioRpcMethod::DataHomeRelocate { .. }
                | StdioRpcMethod::DataHomeRecover { .. }
                | StdioRpcMethod::DataHomeCleanup { .. }
        );
        let data_home_status = matches!(&request.method, StdioRpcMethod::DataHomeStatus);
        if (data_home_rpc_enabled && (!data_home_mutation || data_home_status))
            || (!data_home_rpc_enabled && data_home_mutation)
        {
            write_stdio_rpc_error_shared(
                writer.ordered(),
                Some(&request.id),
                Some(&request.workflow_id),
                "data_home_operation_requires_dedicated_process",
            )?;
            if data_home_rpc_enabled {
                return recover_stdio_rpc_writer(writer);
            }
            continue;
        }

        // One host-facing boundary: the whole per-request dispatch is
        // unwind-safe. A panic in any arm (including arms without their own
        // catch-unwind guard) becomes a structured error delta and the frame
        // loop keeps serving; only a response-write failure or the explicit
        // shutdown acknowledgment may end the loop.
        let json_id = request.json_id.clone();
        let dispatch = catch_unwind(AssertUnwindSafe(|| -> Result<bool> {
            if conversation_runtime.is_none()
                && let Some(host) = &host
                && matches!(
                    &request.method,
                    StdioRpcMethod::ClientConversation { .. }
                        | StdioRpcMethod::Conversation { .. }
                        | StdioRpcMethod::StrategyExecute { .. }
                )
            {
                match host.connect() {
                    Ok((service, client)) => {
                        conversation_services.entries.push_back((None, service));
                        conversation_runtime = Some(client.0.clone());
                        _client = Some(client);
                    }
                    Err(error)
                        if matches!(&request.method,
                            StdioRpcMethod::ClientConversation { params, .. }
                                if !client_conversation::requires_worker(params)
                        ) =>
                    {
                        // Never cache an unbound fallback service in a host session.
                        write_json_client_error(
                            &writer,
                            request.lane,
                            &json_id,
                            &stdio_rpc_command_error(&error),
                        )?;
                        return Ok(false);
                    }
                    // Other methods already handle an absent runtime, including
                    // independent controls and stream-specific terminal frames.
                    Err(_) => {}
                }
            }
            match request.method {
                StdioRpcMethod::StateGet {
                    request: state_request,
                    portable_data_dir,
                } => {
                    state::get(
                        &writer,
                        request.lane,
                        &request.id,
                        &request.workflow_id,
                        &json_id,
                        state_request,
                        portable_data_dir,
                    )?;
                }
                StdioRpcMethod::StateSet {
                    request: state_request,
                    portable_data_dir,
                } => {
                    state::set(
                        &writer,
                        request.lane,
                        &request.id,
                        &request.workflow_id,
                        &json_id,
                        state_request,
                        portable_data_dir,
                    )?;
                }
                StdioRpcMethod::Shutdown { params } => {
                    let stop_host = params
                        .get("host")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if stop_host {
                        if let Some(host) = &host {
                            host.request_stop();
                        } else if let Some(runtime) = conversation_runtime.as_ref() {
                            runtime.request_host_stop();
                        }
                    }
                    write_json_success(
                        &writer,
                        request.lane,
                        &json_id,
                        json!({"status": "shutdown", "host_stop_requested": stop_host}),
                    )?;
                    // Shutdown closes the RPC session, not the Agent turns it has
                    // already accepted. Acknowledge first so the client can leave.
                    conversation::join_until_completion(&mut conversation_workers);
                    blocking_commands.join_until_completion();
                    return Ok(true);
                }
                StdioRpcMethod::DataHomeRelocate { params } => {
                    dispatch_data_home_result(
                        &writer,
                        request.lane,
                        &request.id,
                        &request.workflow_id,
                        || licoup::platform::data_home_relocation::relocate(&params),
                    )?;
                    return Ok(true);
                }
                StdioRpcMethod::DataHomeStatus => dispatch_data_home_result(
                    &writer,
                    request.lane,
                    &request.id,
                    &request.workflow_id,
                    licoup::platform::data_home_relocation::status,
                )?,
                StdioRpcMethod::DataHomeRecover { params } => {
                    dispatch_data_home_result(
                        &writer,
                        request.lane,
                        &request.id,
                        &request.workflow_id,
                        || licoup::platform::data_home_relocation::recover(&params),
                    )?;
                    return Ok(true);
                }
                StdioRpcMethod::DataHomeCleanup { params } => {
                    dispatch_data_home_result(
                        &writer,
                        request.lane,
                        &request.id,
                        &request.workflow_id,
                        || licoup::platform::data_home_relocation::cleanup_previous(&params),
                    )?;
                    return Ok(true);
                }
                StdioRpcMethod::RpcPing => {
                    write_json_success(
                        &writer,
                        request.lane,
                        &json_id,
                        json!({"ok": true, "protocol": "jsonrpc-2.0"}),
                    )?;
                }
                StdioRpcMethod::RpcCancel { params } => {
                    let cancel_id = params.get("id").cloned().unwrap_or(Value::Null);
                    let key = match &cancel_id {
                        Value::String(text) => text.clone(),
                        Value::Number(number) => number.to_string(),
                        _ => String::new(),
                    };
                    let entry = cancellations
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .get(&key)
                        .cloned();
                    let cancelled = if let Some(entry) = entry {
                        entry.flag.store(true, Ordering::Release);
                        {
                            let _guard = entry
                                .notice
                                .0
                                .lock()
                                .unwrap_or_else(|poison| poison.into_inner());
                            entry.notice.1.notify_all();
                        }
                        if let Some(handle) = entry
                            .turn_handle
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner())
                            .clone()
                            && let Some(runtime) = conversation_runtime.as_ref()
                        {
                            runtime.cancel_opened_turn(&handle);
                        }
                        true
                    } else {
                        false
                    };
                    write_json_success(
                        &writer,
                        request.lane,
                        &json_id,
                        json!({"cancelled": cancelled}),
                    )?;
                }
                StdioRpcMethod::UpdateCommand { args } => {
                    dispatch_admitted_cli(
                        AdmittedCliResponse {
                            writer: &writer,
                            lane: request.lane,
                            json_id: &json_id,
                        },
                        &mut blocking_commands,
                        args,
                        None,
                        "invalid_params",
                    )?;
                }
                StdioRpcMethod::TargetsScan { params } => {
                    let args = targets_scan_args(&params);
                    dispatch_admitted_cli(
                        AdmittedCliResponse {
                            writer: &writer,
                            lane: request.lane,
                            json_id: &json_id,
                        },
                        &mut blocking_commands,
                        args,
                        None,
                        "targets_scan_failed",
                    )?;
                }
                StdioRpcMethod::TargetsAdd { params } => {
                    let args = targets_add_args(&params);
                    dispatch_admitted_cli(
                        AdmittedCliResponse {
                            writer: &writer,
                            lane: request.lane,
                            json_id: &json_id,
                        },
                        &mut blocking_commands,
                        args,
                        None,
                        "targets_add_failed",
                    )?;
                }
                StdioRpcMethod::GatewayCredentialsCreate { params } => {
                    let args = vec![
                        "llm-gateway".to_string(),
                        "credentials".to_string(),
                        "create".to_string(),
                        "--stdin-json".to_string(),
                        params.to_string(),
                    ];
                    dispatch_admitted_cli(
                        AdmittedCliResponse {
                            writer: &writer,
                            lane: request.lane,
                            json_id: &json_id,
                        },
                        &mut blocking_commands,
                        args,
                        None,
                        "gateway_credentials_create_failed",
                    )?;
                }
                StdioRpcMethod::GatewayCredentialsUpdate { params } => {
                    let Some(credential_id) = params.get("credentialId").and_then(Value::as_str)
                    else {
                        write_stdio_rpc_error_shared(
                            writer.lane_target(request.lane),
                            Some(&request.id),
                            Some(&request.workflow_id),
                            "gateway_credentials_update_failed",
                        )?;
                        return Ok(false);
                    };
                    let args = vec![
                        "llm-gateway".to_string(),
                        "credentials".to_string(),
                        "update".to_string(),
                        credential_id.to_string(),
                        "--stdin-json".to_string(),
                        params.to_string(),
                    ];
                    dispatch_admitted_cli(
                        AdmittedCliResponse {
                            writer: &writer,
                            lane: request.lane,
                            json_id: &json_id,
                        },
                        &mut blocking_commands,
                        args,
                        None,
                        "gateway_credentials_update_failed",
                    )?;
                }
                StdioRpcMethod::Conversation {
                    operation,
                    params,
                    portable_data_dir,
                } => {
                    let persistent_operation = matches!(
                        operation.as_str(),
                        "send"
                            | "dispatch"
                            | "stream"
                            | "steer"
                            | "cancel"
                            | "active"
                            | "attach"
                            | "execution"
                            | "execution.detach"
                    );
                    if persistent_operation && conversation_runtime.is_none() {
                        let rejection = persistent_runtime_rejection();
                        if matches!(
                            operation.as_str(),
                            "send" | "stream" | "attach" | "execution"
                        ) {
                            write_stdio_rpc_terminal_success(
                                writer.lane_target(request.lane),
                                &request.id,
                                &request.workflow_id,
                                1,
                                rejection,
                            )?;
                        } else {
                            write_json_success(&writer, request.lane, &json_id, rejection)?;
                        }
                        return Ok(false);
                    }
                    if operation == "dispatch" {
                        let runtime = conversation_runtime
                            .as_ref()
                            .expect("persistent operation validated");
                        match runtime.start_background(&params, portable_data_dir) {
                            Ok(value) => {
                                write_json_success(&writer, request.lane, &json_id, value)?
                            }
                            Err(error) => write_json_client_error(
                                &writer,
                                request.lane,
                                &json_id,
                                &licoup::platform::runtime_adapters::client_error::client_error(
                                    &error,
                                ),
                            )?,
                        }
                    } else if operation == "send" {
                        let runtime = conversation_runtime
                            .as_ref()
                            .expect("persistent operation validated");
                        if !conversation::has_capacity(&conversation_workers) {
                            write_stdio_rpc_terminal_error(
                                writer.lane_target(request.lane),
                                &request.id,
                                &request.workflow_id,
                                1,
                                &stdio_rpc_client_error("conversation_capacity_exhausted"),
                            )?;
                            return Ok(false);
                        }
                        let entry = Arc::new(CancellationEntry::new());
                        cancellations
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner())
                            .insert(request.id.clone(), Arc::clone(&entry));
                        match conversation::spawn_send_cancellable(
                            Arc::clone(&writer),
                            request.id.clone(),
                            request.workflow_id.clone(),
                            params,
                            portable_data_dir,
                            runtime.clone(),
                            Arc::clone(&entry),
                        ) {
                            Ok(worker) => conversation_workers.push(worker),
                            Err(error) => write_stdio_rpc_terminal_error(
                                writer.lane_target(request.lane),
                                &request.id,
                                &request.workflow_id,
                                1,
                                &error,
                            )?,
                        }
                    } else if operation == "execution.detach" {
                        let runtime = conversation_runtime
                            .as_ref()
                            .expect("persistent operation validated");
                        match runtime.detach_execution(&params) {
                            Ok(value) => {
                                write_json_success(&writer, request.lane, &json_id, value)?
                            }
                            Err(error) => {
                                write_json_client_error(&writer, request.lane, &json_id, &error)?
                            }
                        }
                    } else if operation == "execution" {
                        let runtime = conversation_runtime
                            .as_ref()
                            .expect("persistent operation validated");
                        match conversation::spawn_execution(
                            Arc::clone(&writer),
                            request.id.clone(),
                            request.workflow_id.clone(),
                            params,
                            runtime.clone(),
                        ) {
                            Ok(worker) => conversation_workers.push(worker),
                            Err(error) => write_stdio_rpc_terminal_error(
                                writer.lane_target(request.lane),
                                &request.id,
                                &request.workflow_id,
                                1,
                                &error,
                            )?,
                        }
                    } else if operation == "attach" {
                        let runtime = conversation_runtime
                            .as_ref()
                            .expect("persistent operation validated");
                        match conversation::spawn_attach(
                            Arc::clone(&writer),
                            request.id.clone(),
                            request.workflow_id.clone(),
                            params,
                            runtime.clone(),
                        ) {
                            Ok(worker) => conversation_workers.push(worker),
                            Err(error) => write_stdio_rpc_terminal_error(
                                writer.lane_target(request.lane),
                                &request.id,
                                &request.workflow_id,
                                1,
                                &error,
                            )?,
                        }
                    } else if operation == "active" {
                        let runtime = conversation_runtime
                            .as_ref()
                            .expect("persistent operation validated");
                        write_json_success(
                            &writer,
                            request.lane,
                            &json_id,
                            runtime.active(&params),
                        )?;
                    } else if matches!(
                        operation.as_str(),
                        "stop" | "force.preview" | "force.confirm"
                    ) {
                        // Manual stop and owned-process force stop are control
                        // operations: they never fabricate a business success,
                        // and a force-stop confirm terminates only the
                        // re-verified owned process group.
                        let execution = catch_unwind(AssertUnwindSafe(|| {
                            let _guard =
                                PortableDataDirOverrideGuard::set(portable_data_dir.clone());
                            match operation.as_str() {
                                "stop" => conversation::stop_task(
                                    &params,
                                    conversation_runtime.as_ref(),
                                    portable_data_dir,
                                ),
                                "force.preview" => {
                                    licoup::platform::stop_control::force_stop_preview(&params)
                                }
                                _ => licoup::platform::stop_control::force_stop_confirm(&params),
                            }
                        }));
                        match execution {
                            Ok(value) => {
                                write_json_success(&writer, request.lane, &json_id, value)?
                            }
                            Err(_) => write_stdio_rpc_error_shared(
                                writer.lane_target(request.lane),
                                Some(&request.id),
                                Some(&request.workflow_id),
                                "command_panicked",
                            )?,
                        }
                    } else if operation == "cancel" {
                        let runtime = conversation_runtime
                            .as_ref()
                            .expect("persistent operation validated");
                        match runtime.request_cancel(&params) {
                            Ok(value) => {
                                write_json_success(&writer, request.lane, &json_id, value)?
                            }
                            Err(error) => write_stdio_rpc_terminal_error(
                                writer.lane_target(request.lane),
                                &request.id,
                                &request.workflow_id,
                                1,
                                &error,
                            )?,
                        }
                    } else {
                        let params = if operation == "steer"
                            && conversation::is_native_interaction_steer(&params)
                            && params
                                .get("turnHandle")
                                .and_then(Value::as_str)
                                .is_none_or(|value| value.trim().is_empty())
                        {
                            // Structured native interaction replies (Desktop
                            // resolveInteraction and async Prism
                            // pendingApprovals) carry no turn handle: async
                            // Prism runs never live in
                            // PersistentConversationRuntime, so the parked
                            // route is validated and resolved directly by
                            // conversation::execute.
                            params
                        } else if operation == "steer" {
                            let runtime = conversation_runtime
                                .as_ref()
                                .expect("persistent operation validated");
                            match runtime.scoped_control_params(&params) {
                                Ok(params) => params,
                                Err(error) => {
                                    write_stdio_rpc_terminal_error(
                                        writer.lane_target(request.lane),
                                        &request.id,
                                        &request.workflow_id,
                                        1,
                                        &error,
                                    )?;
                                    return Ok(false);
                                }
                            }
                        } else {
                            params
                        };
                        conversation::execute(
                            &writer,
                            request.lane,
                            &request.id,
                            &request.workflow_id,
                            &operation,
                            params,
                            portable_data_dir,
                            false,
                            None,
                        )?;
                    }
                }
                StdioRpcMethod::ClientConversation {
                    params,
                    portable_data_dir,
                } => {
                    if client_conversation::requires_worker(&params)
                        && conversation_runtime.is_none()
                    {
                        write_json_success(
                            &writer,
                            request.lane,
                            &json_id,
                            persistent_runtime_rejection(),
                        )?;
                        return Ok(false);
                    }
                    let service = match conversation_service(
                        &mut conversation_services,
                        portable_data_dir.clone(),
                        conversation_runtime.as_ref(),
                    ) {
                        Ok(service) => service,
                        Err(error) => {
                            write_json_client_error(
                                &writer,
                                request.lane,
                                &json_id,
                                &stdio_rpc_command_error(&error),
                            )?;
                            return Ok(false);
                        }
                    };
                    if client_conversation::requires_worker(&params) {
                        if !conversation::has_capacity(&conversation_workers) {
                            write_json_client_error(
                                &writer,
                                request.lane,
                                &json_id,
                                &stdio_rpc_client_error("conversation_capacity_exhausted"),
                            )?;
                            return Ok(false);
                        }
                        match client_conversation::spawn_execute(
                            Arc::clone(&writer),
                            request.id.clone(),
                            request.workflow_id.clone(),
                            params,
                            service,
                            portable_data_dir,
                        ) {
                            Ok(worker) => conversation_workers.push(worker),
                            Err(_) => write_json_success(
                                &writer,
                                request.lane,
                                &json_id,
                                json!({
                                    "ok": false,
                                    "error": {
                                        "code": "conversation_dispatch_failed",
                                        "stage": "conversation/dispatch",
                                    }
                                }),
                            )?,
                        }
                    } else {
                        client_conversation::execute(
                            &writer,
                            request.lane,
                            &request.id,
                            &request.workflow_id,
                            params,
                            service,
                            portable_data_dir,
                        )?;
                    }
                }
                StdioRpcMethod::StrategyExecute {
                    params,
                    portable_data_dir,
                } => {
                    if strategy_requires_persistent_runtime(&params)
                        && conversation_runtime.is_none()
                    {
                        write_json_success(
                            &writer,
                            request.lane,
                            &json_id,
                            persistent_runtime_rejection(),
                        )?;
                        return Ok(false);
                    }
                    let runtime = conversation_runtime.clone();
                    let execution = catch_unwind(AssertUnwindSafe(|| {
                        let _guard = PortableDataDirOverrideGuard::set(portable_data_dir.clone());
                        let root = licoup_foundation::platform::paths::portable_data_dir()?;
                        let service =
                            licoup::domain::workflow_runtime::StrategyService::open(&root)?;
                        let service = if let Some(runtime) = runtime {
                            service
                                .with_actor_turn_port(conversation::strategy_turn_port(
                                    runtime.clone(),
                                    portable_data_dir.clone(),
                                ))
                                .with_assistant_wake_port(conversation::assistant_wake_port(
                                    runtime,
                                    portable_data_dir.clone(),
                                ))
                        } else {
                            service
                        };
                        service.execute(params)
                    }));
                    match execution {
                        Ok(Ok(value)) => {
                            write_json_success(&writer, request.lane, &json_id, value)?
                        }
                        Ok(Err(error)) => write_json_client_error(
                            &writer,
                            request.lane,
                            &json_id,
                            &stdio_rpc_command_error(&error),
                        )?,
                        Err(_) => write_stdio_rpc_error_shared(
                            writer.lane_target(request.lane),
                            Some(&request.id),
                            Some(&request.workflow_id),
                            "command_panicked",
                        )?,
                    }
                }
                StdioRpcMethod::Selection {
                    request: selection_request,
                    portable_data_dir,
                } => {
                    // The selection facts and the durable policy both live in the
                    // data home this frame names, and the transitions write through
                    // the one store their owner opens. Nothing is composed here.
                    let execution = catch_unwind(AssertUnwindSafe(|| {
                        let _guard = PortableDataDirOverrideGuard::set(portable_data_dir);
                        selection_request.dispatch()
                    }));
                    match execution {
                        Ok(Ok(value)) => {
                            write_json_success(&writer, request.lane, &json_id, value)?
                        }
                        Ok(Err(error)) => {
                            write_json_client_error(&writer, request.lane, &json_id, &error)?
                        }
                        Err(_) => write_stdio_rpc_error_shared(
                            writer.lane_target(request.lane),
                            Some(&request.id),
                            Some(&request.workflow_id),
                            "command_panicked",
                        )?,
                    }
                }
                StdioRpcMethod::Catalog {
                    operation,
                    params,
                    portable_data_dir,
                } => {
                    let subscribe = operation == "observe"
                        && params
                            .get("subscribe")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                    if subscribe {
                        let entry = Arc::new(CancellationEntry::new());
                        cancellations
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner())
                            .insert(request.id.clone(), Arc::clone(&entry));
                        match spawn_catalog_observation(
                            Arc::clone(&writer),
                            request.id.clone(),
                            request.workflow_id.clone(),
                            params.clone(),
                            portable_data_dir,
                            entry,
                            Arc::clone(&cancellations),
                        ) {
                            Ok(worker) => conversation_workers.push(worker),
                            Err(error) => write_json_client_error(
                                &writer,
                                request.lane,
                                &json_id,
                                &stdio_rpc_command_error(&error),
                            )?,
                        }
                        return Ok(false);
                    }
                    let execution = catch_unwind(AssertUnwindSafe(|| {
                        let _guard = PortableDataDirOverrideGuard::set(portable_data_dir);
                        licoup::domain::catalog_convergence::dispatch(
                            &["catalog".to_string(), operation.clone()],
                            &params,
                        )
                    }));
                    let mutated = matches!(
                        operation.as_str(),
                        "refresh" | "invalidate" | "purge" | "reconnect"
                    );
                    match execution {
                        Ok(Ok(value)) => {
                            let failed = value.get("ok").and_then(Value::as_bool) == Some(false);
                            if mutated && !failed {
                                notify_catalog_changed();
                            }
                            write_json_success(&writer, request.lane, &json_id, value)?
                        }
                        Ok(Err(error)) => write_json_client_error(
                            &writer,
                            request.lane,
                            &json_id,
                            &stdio_rpc_command_error(&error),
                        )?,
                        Err(_) => write_stdio_rpc_error_shared(
                            writer.lane_target(request.lane),
                            Some(&request.id),
                            Some(&request.workflow_id),
                            "command_panicked",
                        )?,
                    }
                }
                StdioRpcMethod::Execute {
                    args,
                    portable_data_dir,
                } => {
                    if licoup_cmd_conversation::is_isolated_non_conversation_cli_args(&args)
                        .is_some()
                    {
                        write_stdio_rpc_error_shared(
                            writer.lane_target(request.lane),
                            Some(&request.id),
                            Some(&request.workflow_id),
                            "domain_channel_isolated",
                        )?;
                        return Ok(false);
                    }
                    if rpc_args_dispatch_conversation(&args) {
                        match licoup::ffi::commands::admit_cli_command(args) {
                            Ok(_) => write_json_success(
                                &writer,
                                request.lane,
                                &json_id,
                                persistent_runtime_rejection(),
                            )?,
                            Err(error) => write_json_client_error(
                                &writer,
                                request.lane,
                                &json_id,
                                &stdio_rpc_command_error(&error),
                            )?,
                        }
                        return Ok(false);
                    }
                    if rpc_command_reads_external_stdin(&args) {
                        write_stdio_rpc_error_shared(
                            writer.lane_target(request.lane),
                            Some(&request.id),
                            Some(&request.workflow_id),
                            "private_input_transport_required",
                        )?;
                        return Ok(false);
                    }
                    if rpc_command_writes_external_stdout(&args) {
                        write_stdio_rpc_error_shared(
                            writer.lane_target(request.lane),
                            Some(&request.id),
                            Some(&request.workflow_id),
                            "streaming_command_unsupported",
                        )?;
                        return Ok(false);
                    }
                    let admitted = match blocking_commands::admit(&args) {
                        Ok(command) => command,
                        Err(error) => {
                            write_json_client_error(
                                &writer,
                                request.lane,
                                &json_id,
                                &stdio_rpc_command_error(&error),
                            )?;
                            return Ok(false);
                        }
                    };
                    if let Some(command) = admitted {
                        if let Err(error) = blocking_commands.spawn(
                            Arc::clone(&writer),
                            request.id.clone(),
                            request.workflow_id.clone(),
                            command,
                            portable_data_dir,
                        ) {
                            write_json_client_error(
                                &writer,
                                request.lane,
                                &json_id,
                                &stdio_rpc_command_error(&error.into()),
                            )?;
                        }
                        return Ok(false);
                    }
                    blocking_commands::write_result(
                        &writer,
                        request.lane,
                        &request.id,
                        &request.workflow_id,
                        catch_unwind(AssertUnwindSafe(|| execute(args, portable_data_dir))),
                    )?;
                }
            }
            Ok(false)
        }));
        match dispatch {
            Ok(Ok(true)) => return recover_stdio_rpc_writer(writer),
            Ok(Ok(false)) => {}
            Ok(Err(error)) => return Err(error),
            Err(_) => {
                write_stdio_rpc_error_shared(
                    writer.lane_target(request.lane),
                    Some(&request.id),
                    Some(&request.workflow_id),
                    "command_panicked",
                )?;
                continue;
            }
        }
    }
}

/// Spawn one catalog.observe subscription worker. The first stream event is
/// the immediate observation state; every later catalog mutation in this host
/// emits `{"changed": true}`; `rpc.cancel` completes the subscription with
/// `{"cancelled": true}` as its terminal result frame.
fn spawn_catalog_observation<W: Write + Send + 'static>(
    writer: Arc<StdioRpcWriter<W>>,
    request_id: String,
    workflow_id: String,
    params: Value,
    portable_data_dir: Option<PathBuf>,
    entry: Arc<CancellationEntry>,
    cancellations: CancelRegistry,
) -> Result<std::thread::JoinHandle<()>> {
    let worker = std::thread::Builder::new()
        .name("catalog-observe".to_owned())
        .spawn(move || {
            let mut sequence = 0_u64;
            // Initial observation state as the first stream event.
            let initial = {
                let _guard = PortableDataDirOverrideGuard::set(portable_data_dir.clone());
                licoup::domain::catalog_convergence::dispatch(
                    &["catalog".to_string(), "observe".to_string()],
                    &params,
                )
            };
            match initial {
                Ok(value) => {
                    sequence += 1;
                    if write_rpc_stream_event(
                        writer.stream(),
                        &typed_id_value(&request_id, &workflow_id),
                        "catalog",
                        sequence,
                        value,
                    )
                    .is_err()
                    {
                        return;
                    }
                }
                Err(error) => {
                    let _ = write_stdio_rpc_client_error_shared(
                        writer.stream(),
                        Some(&request_id),
                        Some(&workflow_id),
                        &stdio_rpc_command_error(&error),
                    );
                    cancellations
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .remove(&request_id);
                    return;
                }
            }
            let hub = catalog_change_hub();
            let mut seen_generation = catalog_generation();
            loop {
                // Wait on the entry notice (cancel) with a bounded wake so
                // catalog generation bumps are observed promptly even though
                // they live on a separate condvar.
                {
                    let guard = entry
                        .notice
                        .0
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner());
                    if !entry.flag.load(Ordering::Acquire) {
                        let _ = entry
                            .notice
                            .1
                            .wait_timeout(guard, Duration::from_millis(100))
                            .unwrap_or_else(|poison| poison.into_inner());
                    }
                }
                if entry.flag.load(Ordering::Acquire) {
                    let _ = write_stdio_rpc_success_shared(
                        writer.stream(),
                        &request_id,
                        &workflow_id,
                        json!({"cancelled": true}),
                    );
                    break;
                }
                let generation = catalog_generation();
                let _ = &hub;
                if generation != seen_generation {
                    seen_generation = generation;
                    sequence += 1;
                    if write_rpc_stream_event(
                        writer.stream(),
                        &typed_id_value(&request_id, &workflow_id),
                        "catalog",
                        sequence,
                        json!({"changed": true}),
                    )
                    .is_err()
                    {
                        break;
                    }
                }
            }
            cancellations
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .remove(&request_id);
        })?;
    Ok(worker)
}

/// Write a success response preserving the request id's exact JSON type.
/// Notifications (no id) never produce a response frame.
/// Build the admitted CLI arguments for one `targets.scan` RPC. Public
/// booleans become their CLI text options; the target selection travels in
/// `--stdin-json`, the only keys the admitted command accepts there.
fn targets_scan_args(params: &Value) -> Vec<String> {
    let mut args = vec!["targets".to_string(), "scan".to_string()];
    for (key, flag) in [
        (
            "includeAccessibleEnvironments",
            "--include-accessible-environments",
        ),
        (
            "includeHistoryModelCatalog",
            "--include-history-model-catalog",
        ),
        (
            "enableAgentCliModelLookup",
            "--enable-agent-cli-model-lookup",
        ),
    ] {
        let value = match params.get(key) {
            Some(Value::Bool(flag)) => Some(flag.to_string()),
            Some(Value::String(text)) => Some(text.clone()),
            _ => None,
        };
        if let Some(value) = value {
            args.push(flag.to_string());
            args.push(value);
        }
    }
    if let Some(root) = params.get("stateRoot").and_then(Value::as_str) {
        args.push("--state-root".to_string());
        args.push(root.to_string());
    }
    let mut private = serde_json::Map::new();
    for key in ["targetIds", "modelCatalogTargetIds", "modelCatalogSourceId"] {
        if let Some(value) = params.get(key) {
            private.insert(key.to_string(), value.clone());
        }
    }
    if !private.is_empty() {
        args.push("--stdin-json".to_string());
        args.push(Value::Object(private).to_string());
    }
    args
}

/// Build the admitted CLI arguments for one `targets.add` RPC: the public
/// target facts as CLI options, the private placement facts in `--stdin-json`.
fn targets_add_args(params: &Value) -> Vec<String> {
    let mut args = vec!["targets".to_string(), "add".to_string()];
    for (key, flag) in [
        ("target", "--target"),
        ("configPath", "--config-path"),
        ("binaryPath", "--binary-path"),
        ("historyRoot", "--history-root"),
        ("stateRoot", "--state-root"),
    ] {
        if let Some(value) = params.get(key).and_then(Value::as_str) {
            args.push(flag.to_string());
            args.push(value.to_string());
        }
    }
    let mut private = serde_json::Map::new();
    for key in ["target", "label", "kind", "location", "runtimeConnection"] {
        if let Some(value) = params.get(key) {
            private.insert(key.to_string(), value.clone());
        }
    }
    if !private.is_empty() {
        args.push("--stdin-json".to_string());
        args.push(Value::Object(private).to_string());
    }
    args
}

/// Dispatch one dedicated RPC method's admitted CLI command: slow admitted
/// commands (a target scan probing model catalogs) leave the ordered lane on
/// a blocking worker; everything else executes inline. Either way the success
/// value is the JSON-RPC result itself, the shape these methods answer in.
struct AdmittedCliResponse<'a, W: Write + Send + 'static> {
    writer: &'a Arc<StdioRpcWriter<W>>,
    lane: StdioRpcFrameLane,
    json_id: &'a Option<Value>,
}

fn dispatch_admitted_cli<W: Write + Send + 'static>(
    response: AdmittedCliResponse<'_, W>,
    blocking_commands: &mut blocking_commands::Workers,
    args: Vec<String>,
    portable_data_dir: Option<PathBuf>,
    failure_code: &'static str,
) -> Result<()> {
    let AdmittedCliResponse {
        writer,
        lane,
        json_id,
    } = response;
    let admitted = match blocking_commands::admit(&args) {
        Ok(command) => command,
        Err(_) => {
            write_json_failure(writer, lane, json_id, failure_code)?;
            return Ok(());
        }
    };
    if let Some(command) = admitted {
        if blocking_commands
            .spawn_json(
                Arc::clone(writer),
                json_id.clone(),
                command,
                portable_data_dir,
            )
            .is_err()
        {
            write_json_failure(writer, lane, json_id, failure_code)?;
        }
        return Ok(());
    }
    match licoup::ffi::commands::execute_cli(args) {
        Ok(licoup::ffi::commands::CliExecution::Json(value)) => {
            write_json_success(writer, lane, json_id, value)?;
        }
        _ => {
            write_json_failure(writer, lane, json_id, failure_code)?;
        }
    }
    Ok(())
}

fn write_json_failure<W: Write>(
    writer: &Arc<StdioRpcWriter<W>>,
    lane: StdioRpcFrameLane,
    json_id: &Option<Value>,
    code: &str,
) -> io::Result<()> {
    if let Some(id) = json_id {
        write_rpc_error(
            writer.lane_target(lane),
            id,
            APPLICATION_ERROR,
            "application error",
            Some(json!({"code":code})),
        )?;
    }
    Ok(())
}

fn write_json_success<W: Write>(
    writer: &Arc<StdioRpcWriter<W>>,
    lane: StdioRpcFrameLane,
    json_id: &Option<Value>,
    result: Value,
) -> io::Result<()> {
    match json_id {
        None => Ok(()),
        Some(id) => write_rpc_success(writer.lane_target(lane), id, result),
    }
}

fn write_json_client_error<W: Write>(
    writer: &Arc<StdioRpcWriter<W>>,
    lane: StdioRpcFrameLane,
    json_id: &Option<Value>,
    error: &licoup::ffi::generated::client_error::ClientError,
) -> io::Result<()> {
    match json_id {
        None => Ok(()),
        Some(id) => write_rpc_client_error(writer.lane_target(lane), id, error),
    }
}

fn persistent_runtime_rejection() -> Value {
    json!({
        "ok": false,
        "error": {
            "code": licoup::domain::client_conversation::PERSISTENT_TRANSPORT_REQUIRED,
            "stage": "conversation/dispatch",
        }
    })
}

fn rpc_args_dispatch_conversation(args: &[String]) -> bool {
    matches!(
        args,
        [domain, conversation, operation, ..]
            if domain == "agent"
                && conversation == "conversation"
                && matches!(operation.as_str(), "send" | "stream" | "steer" | "cancel")
    ) || matches!(
        args,
        [conversation, execute, ..]
            if conversation == "conversation" && execute == "execute"
    ) || matches!(
        args,
        [strategy, execute, ..] if strategy == "strategy" && execute == "execute"
    )
}

pub(crate) fn strategy_requires_persistent_runtime(params: &Value) -> bool {
    params
        .get("action")
        .and_then(Value::as_str)
        .is_some_and(|action| {
            matches!(
                action,
                "strategy.run.start"
                    | "strategy.run.resume"
                    | "strategy.run.retry"
                    | "strategy.assistant.workflow.execute"
            )
        })
}

/// Open (once per portable data dir) the process-owned Conversation service.
/// The returned handle is cloned for every request and spawned worker, so all
/// sessions reuse one bounded SQLite pool instead of opening per-call
/// connections. The override guard resolves the root exactly like the legacy
/// per-request open did.
fn conversation_service(
    services: &mut ConversationServices,
    portable_data_dir: Option<PathBuf>,
    runtime: Option<&PersistentConversationRuntime>,
) -> Result<ConversationService> {
    if let Some(position) = services
        .entries
        .iter()
        .position(|(root, _)| root == &portable_data_dir)
    {
        let entry = services
            .entries
            .remove(position)
            .expect("conversation service position exists");
        let service = entry.1.clone();
        services.entries.push_back(entry);
        return Ok(service);
    }
    let _guard = PortableDataDirOverrideGuard::set(portable_data_dir.clone());
    let root = licoup_foundation::platform::paths::portable_data_dir()?;
    let service = ConversationService::open(&root)?;
    let service = match runtime {
        Some(runtime) => bind_conversation_runtime(service, runtime, portable_data_dir.clone()),
        None => service,
    };
    if services.entries.len() == MAX_CONVERSATION_SERVICE_ROOTS {
        services.entries.pop_front();
    }
    services
        .entries
        .push_back((portable_data_dir, service.clone()));
    Ok(service)
}

fn dispatch_data_home_result<W: Write>(
    writer: &Arc<StdioRpcWriter<W>>,
    lane: StdioRpcFrameLane,
    id: &str,
    workflow_id: &str,
    operation: impl FnOnce() -> anyhow::Result<Value>,
) -> io::Result<()> {
    let execution = catch_unwind(AssertUnwindSafe(operation));
    let target = writer.lane_target(lane);
    match execution {
        Ok(Ok(value)) => write_stdio_rpc_success_shared(target, id, workflow_id, value),
        Ok(Err(error)) => write_stdio_rpc_error_shared(
            target,
            Some(id),
            Some(workflow_id),
            data_home_rpc_error_code(&error),
        ),
        Err(_) => write_stdio_rpc_error_shared(
            target,
            Some(id),
            Some(workflow_id),
            "data_home_operation_failed",
        ),
    }
}

fn data_home_rpc_error_code(error: &anyhow::Error) -> &'static str {
    const SAFE_CODES: &[&str] = &[
        "data_home_confirmation_required",
        "data_home_copy_failed",
        "data_home_copy_unsupported_entry",
        "data_home_destination_exists",
        "data_home_destination_invalid",
        "data_home_destination_nested",
        "data_home_destination_unavailable",
        "data_home_environment_selected",
        "data_home_previous_root_cleanup_failed",
        "data_home_previous_root_marker_cleanup_failed",
        "data_home_previous_root_invalid",
        "data_home_previous_root_unavailable",
        "data_home_recovery_autostart_failed",
        "data_home_recovery_cleanup_failed",
        "data_home_recovery_not_available",
        "data_home_recovery_not_required",
        "data_home_relocation_recovery_required",
        "data_home_selection_changed",
        "data_home_source_unavailable",
    ];
    let candidate = error.to_string();
    SAFE_CODES
        .iter()
        .copied()
        .find(|code| *code == candidate)
        .unwrap_or("data_home_operation_failed")
}

struct PrismHost {
    runtime: PersistentConversationRuntime,
    root: PathBuf,
    hub: Arc<licoup::domain::client_conversation::PrismEventHub>,
}

struct PrismWorker(PersistentConversationRuntime);
impl Drop for PrismWorker {
    fn drop(&mut self) {
        self.0.client_disconnected();
    }
}

impl licoup::domain::client_conversation::PrismRuntime for PrismHost {
    fn submit(&self, job: licoup::domain::client_conversation::PrismJob) -> Result<()> {
        if self.runtime.is_host_stop_requested() {
            return Err(anyhow::anyhow!(
                "persistent_conversation_transport_required"
            ));
        }
        // Count independently of the submitting client so shutdown drains
        // the accepted job even if the client closes its pipe immediately.
        self.runtime.client_connected();
        let worker = PrismWorker(self.runtime.clone());
        let root = self.root.clone();
        std::thread::Builder::new()
            .name("prism-specialist".into())
            .spawn(move || {
                let _worker = worker;
                let _guard = PortableDataDirOverrideGuard::set(Some(root));
                job();
            })?;
        Ok(())
    }
    fn kick(&self, room: &str, assistant: &str) {
        self.runtime
            .kick_prism_wakes(room, assistant, Some(self.root.clone()));
    }
    fn event_hub(&self) -> Option<&Arc<licoup::domain::client_conversation::PrismEventHub>> {
        Some(&self.hub)
    }
    fn send(&self, params: &Value) -> std::result::Result<Value, RuntimeAdapterError> {
        let mut effective_params = params.clone();
        effective_params["streamEvents"] = json!(true);
        let conversation_id = params
            .get("conversationId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let run_id = params
            .get("prismRunId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let agent_id = params
            .get("agentId")
            .or_else(|| params.get("agent"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let model = params
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let hub = Arc::clone(&self.hub);
        licoup::platform::install_stream_sink(Box::new(move |frame| {
            if !conversation_id.is_empty() && !run_id.is_empty() {
                hub.record_stream_frame(
                    &conversation_id,
                    &run_id,
                    &agent_id,
                    model.as_deref(),
                    &frame,
                );
            }
        }));
        let _guard = licoup::platform::StreamSinkGuard;
        licoup::send_agent_turn(&effective_params)
    }
}

/// Attach every host-only execution port to one service instance. The
/// pre-opened host service and lazily opened portable-root services must be
/// indistinguishable; otherwise requests without an explicit portable root
/// can persist a message but fail before reaching the selected Agent.
pub(crate) fn bind_conversation_runtime(
    service: ConversationService,
    runtime: &PersistentConversationRuntime,
    portable_data_dir: Option<PathBuf>,
) -> ConversationService {
    let send_runtime = runtime.clone();
    let send_dir = portable_data_dir.clone();
    let active_runtime = runtime.clone();
    let steer_runtime = runtime.clone();
    let cancel_runtime = runtime.clone();
    let inspect_runtime = runtime.clone();
    let complete_runtime = runtime.clone();
    let complete_dir = portable_data_dir.clone();
    let actor_runtime = runtime.clone();
    let prism_root = portable_data_dir.clone().unwrap_or_else(|| {
        licoup::domain::client_conversation::resolve_portable_root_from_db_path(
            service.store().db_path(),
        )
        .expect("conversation store has a portable root")
    });
    let actor_dir = portable_data_dir;
    let strategy_root = service
        .store()
        .db_path()
        .parent()
        .expect("Conversation database always has a parent")
        .to_path_buf();
    let bound = service.bind_conversation_runtime(
        licoup::domain::client_conversation::PersistentRuntimePorts::new(
            move |params| send_runtime.start_admitted_background(params, send_dir.clone()),
            move |conversation_id| {
                active_runtime.active(&json!({ "conversationId": conversation_id }))
            },
            move |params| steer_runtime.steer_sync(params),
            move |params| {
                let handle = complete_runtime.open_admitted_turn(params)?;
                complete_runtime.run_open_turn(&handle, params, complete_dir.clone())
            },
            move |request| {
                let port =
                    conversation::strategy_turn_port(actor_runtime.clone(), actor_dir.clone());
                licoup::domain::workflow_runtime::StrategyService::open(&strategy_root)?
                    .with_actor_turn_port(port)
                    .with_assistant_wake_port(conversation::assistant_wake_port(
                        actor_runtime.clone(),
                        actor_dir.clone(),
                    ))
                    .execute(request)
            },
        )
        .with_cancel(move |params| {
            cancel_runtime
                .request_cancel(params)
                .map_err(|_| RuntimeAdapterError::ConversationDispatchFailed)
        }),
    );
    if let Some(host) = bound.continuity().cloned() {
        let observer_host = host.clone();
        runtime.set_live_turn_observer(
            move |conversation_id, membership_id, dispatch_id, native_turn_id| {
                observer_host.update_live_native_turn(
                    conversation_id,
                    membership_id,
                    dispatch_id,
                    native_turn_id,
                );
            },
        );
        host.bind_work_turn_inspect(std::sync::Arc::new(move |handle| {
            inspect_runtime.inspect_turn(handle)
        }));
    }
    bound.with_prism_runtime(Arc::new(PrismHost {
        runtime: runtime.clone(),
        root: prism_root,
        hub: Arc::new(licoup::domain::client_conversation::PrismEventHub::new()),
    }))
}
