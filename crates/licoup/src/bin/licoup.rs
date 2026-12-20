//! Native client CLI and bounded stdio RPC entry point.

use anyhow::Result;
use serde_json::{Value, json};
use std::{
    env,
    io::{self, BufRead, Write},
    panic::{self, AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{Arc, Mutex, atomic::AtomicU64},
};

#[path = "licoup/conversation_host.rs"]
mod conversation_host;
#[path = "licoup/lico_agent.rs"]
mod lico_agent;
#[path = "licoup/llm_gateway_service.rs"]
mod llm_gateway_service;
#[path = "licoup/presentation.rs"]
mod presentation;
#[path = "licoup/prism_hook.rs"]
mod prism_hook;
#[path = "licoup/private_stdin_json.rs"]
mod private_stdin_json;
#[path = "licoup/stdio_rpc.rs"]
mod stdio_rpc;

use presentation::{print_json, print_usage};
use private_stdin_json::materialize_private_stdin_json;
use stdio_rpc::{execute_rpc_cli, serve_data_home_stdio_rpc};

// Keep the public CLI boundary token explicit here: the source-boundary gate
// verifies that malformed or substituted protocols cannot silently enter the
// native stdio request parser.
const STDIO_RPC_MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;
const STDIO_RPC_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Unit tests share this binary's one set of process-wide host ports.
#[cfg(test)]
fn install_test_environment_ports() {
    static PORTS: std::sync::OnceLock<std::result::Result<(), &'static str>> =
        std::sync::OnceLock::new();
    PORTS
        .get_or_init(licoup::install_environment_ports)
        .expect("test process environment ports must be fully installed");
}

fn main() -> Result<()> {
    env_logger::Builder::from_default_env()
        .target(env_logger::Target::Stderr)
        .init();
    let args = env::args().skip(1).collect::<Vec<_>>();
    if args.as_slice() == [licoup::platform::vendor_runtime::antigravity::CLI_SUBCOMMAND] {
        return Ok(licoup::platform::vendor_runtime::antigravity::internal_receipt_main()?);
    }
    if args.len() >= 2 && args[..2] == ["prism", "hook"] {
        return prism_hook::entry(&args[2..]);
    }
    #[cfg(target_os = "macos")]
    if let [op, root, attempt] = args.as_slice()
        && op == "internal-update-launcher"
    {
        return licoup::domain::client_update::launcher_action(root.as_ref(), attempt);
    }
    if args.as_slice() == ["--version"] {
        println!("licoup {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if args.as_slice() == ["serve", "--help"] {
        println!(
            "Usage: licoup serve --stdio\nServe the native JSON-RPC 2.0 interface over standard input/output."
        );
        return Ok(());
    }
    // Process-mode entries: the single `licoup` binary also carries the Lico
    // Agent runtime, the LLM gateway service process and the migration tool.
    // They dispatch before command admission and each acquires its own
    // data-home lease, like the dedicated binaries they replace did.
    if args.len() >= 2 && args[..2] == ["agent", "run"] {
        std::process::exit(lico_agent::entry(args[2..].to_vec()));
    }
    if args.len() >= 2 && args[..2] == ["gateway", "run"] {
        std::process::exit(llm_gateway_service::entry(args[2..].to_vec()));
    }
    // Relocation and archive recovery use dedicated, otherwise idle processes: they
    // must acquire the exclusive coordinator lease rather than wait on their own
    // process-lifetime shared lease.
    let host_stop_control = matches!(args.as_slice(), [rpc, host, action]
        if rpc == "rpc" && host == "conversation-host"
            && matches!(action.as_str(), "--stop" | "stop" | "--shutdown" | "shutdown"));
    let exclusive_data_home_process = args.as_slice() == ["serve", "--stdio", "--exclusive-data-home"]
        // A stop request only controls an already owned host. Taking a shared
        // data lease here would prevent it from draining an exclusive barrier.
        || host_stop_control
        || args.first().map(String::as_str) == Some("backup");
    let self_update = args.first().is_some_and(|cmd| cmd == "self-update");
    let stateless_info_command = self_update
        || args.is_empty()
        || matches!(args.as_slice(), [cmd] if matches!(cmd.as_str(), "help" | "--help" | "-h" | "commands"))
        || matches!(args.as_slice(), [cmd, flag] if matches!(cmd.as_str(), "help" | "--help" | "-h" | "commands") && flag == "--json");
    let _data_home_access = if exclusive_data_home_process || stateless_info_command {
        None
    } else {
        Some(licoup_foundation::platform::data_home_access::acquire_process_data_home_access()?)
    };
    if _data_home_access.is_some() {
        let root = licoup_foundation::platform::paths::portable_data_dir_read_only()?;
        licoup::domain::client_update::reconcile_startup_handoff(&root)?;
    }
    // The domain asks environment ports instead of inspecting the host itself.
    // This process installs the answers it can truthfully give; a port whose
    // installation fails stays fail-closed rather than fabricating a fact.
    if !self_update && let Err(error) = licoup::install_environment_ports() {
        eprintln!("licoup environment ports remain unavailable: {error}");
    }
    if args.as_slice() == ["serve", "--stdio"] {
        // The RPC wire response is already fail-closed and redacted. Keep the
        // process panic hook equally bounded so a panic payload cannot leak a
        // path, command argument, or secret to the parent application's logs.
        panic::set_hook(Box::new(|_| {
            eprintln!("licoup RPC command terminated unexpectedly");
        }));
        // The desktop client spawns this bridge lane during normal startup,
        // so it owns starting the persistent conversation host — and with it
        // the default-enabled, supervised Subagent MCP service — without
        // waiting for a first conversation RPC.
        return conversation_host::serve_proxy();
    }
    if args.as_slice() == ["serve", "--stdio", "--exclusive-data-home"] {
        panic::set_hook(Box::new(|_| {
            eprintln!("licoup data-home operation terminated unexpectedly");
        }));
        let stdin = io::stdin();
        return serve_data_home_stdio_rpc(stdin.lock(), io::stdout(), execute_rpc_cli).map(|_| ());
    }
    if args.as_slice() == ["rpc", "conversation-host", "--stop"]
        || args.as_slice() == ["rpc", "conversation-host", "stop"]
        || args.as_slice() == ["rpc", "conversation-host", "--shutdown"]
        || args.as_slice() == ["rpc", "conversation-host", "shutdown"]
    {
        return conversation_host::request_host_stop();
    }
    if args.as_slice() == ["rpc", "conversation-host"] {
        panic::set_hook(Box::new(|_| {
            eprintln!("licoup conversation RPC host terminated unexpectedly");
        }));
        // The one persistent host per data home owns the enrolled device's
        // mailbox connection for its lifetime; the bridge lanes reach it
        // through this host rather than opening a competing connection.
        let _devices_receive_loop = licoup::domain::devices::host::start();
        return conversation_host::serve_host();
    }
    let json_output = args.last().is_some_and(|arg| arg == "--json");
    let result = licoup::ffi::commands::native_rpc::normalize(args)
        .and_then(|args| materialize_private_stdin_json(args, io::stdin().lock()))
        .and_then(execute_local_cli);
    if json_output && let Err(error) = &result {
        print_json(&json!({"ok":false,"error":stdio_rpc::stdio_rpc_command_error(error)}));
        std::process::exit(1);
    }
    match result? {
        licoup::ffi::commands::CliExecution::Usage if json_output => {
            print_json(&json!(licoup::ffi::commands::cli_command_help()))
        }
        licoup::ffi::commands::CliExecution::Usage => print_usage(),
        licoup::ffi::commands::CliExecution::Json(value) => {
            print_json(&value);
            if self_update && value["ok"] == false {
                std::process::exit(1);
            }
        }
        licoup::ffi::commands::CliExecution::Streamed => {}
    }
    Ok(())
}

/// Compose native command admission with the persistent host without Flutter.
fn execute_local_cli(args: Vec<String>) -> Result<licoup::ffi::commands::CliExecution> {
    use licoup::ffi::commands::{admit_cli_command, execute_cli, native_rpc};
    if matches!(args.as_slice(), [value] if matches!(value.as_str(), "help" | "--help" | "-h")) {
        return execute_cli(args);
    }
    if let Some(request) = native_rpc::named_request(&args)? {
        let stream = conversation_host::connect_for_cli(false)?;
        return native_rpc::execute_host_call(
            stream,
            request,
            io::sink(),
            native_rpc::HostOutput::Result,
        );
    }
    let command = admit_cli_command(args)?;
    if let Some((request, output)) = native_rpc::request_for_command(&command)? {
        let stream =
            conversation_host::connect_for_cli(command.option_flag("require-running-host"))?;
        return native_rpc::execute_host_call(stream, request, io::stdout().lock(), output);
    }
    let requires_host = matches!(
        command.path(),
        ["subagents", "execute"] | ["conversation", "list"] | ["mcp", "start" | "reload"]
    ) || (command.path() == ["conversation", "get"]
        && command
            .option_text("conversation-id")
            .is_some_and(|value| !value.trim().is_empty()));
    if requires_host {
        drop(conversation_host::connect_for_cli(false)?);
    }
    command.execute()
}

#[cfg(test)]
#[path = "licoup/tests.rs"]
mod tests;
