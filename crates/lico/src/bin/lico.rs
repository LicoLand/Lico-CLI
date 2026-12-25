//! Native client CLI and bounded stdio RPC entry point.

use anyhow::{Result, anyhow};
use lico_contracts::domains::{CommandError, DomainId, run_with_bulkhead};
use serde_json::{Value, json};
#[cfg(test)]
use std::sync::Arc;
use std::{
    env, io,
    panic::{self, AssertUnwindSafe, catch_unwind},
    path::PathBuf,
};

use lico_conversation_host::{conversation_host, prism_hook, private_stdin_json, stdio_rpc};
use lico_runtime_adapters::lico_agent_bin as lico_agent;
#[path = "lico/presentation.rs"]
mod presentation;

use presentation::{print_json, print_usage};
use private_stdin_json::materialize_private_stdin_json;
use stdio_rpc::{execute_rpc_cli, serve_data_home_stdio_rpc};

// Keep the public CLI boundary token explicit here: the source-boundary gate
// verifies that malformed or substituted protocols cannot silently enter the
// native stdio request parser.
#[allow(dead_code)]
const STDIO_RPC_MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;
#[allow(dead_code)]
const STDIO_RPC_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Unit tests share this binary's one set of process-wide host ports.
#[cfg(test)]
fn install_test_environment_ports() {
    static PORTS: std::sync::OnceLock<std::result::Result<(), &'static str>> =
        std::sync::OnceLock::new();
    PORTS
        .get_or_init(lico::install_environment_ports)
        .expect("test process environment ports must be fully installed");
}

fn main() -> Result<()> {
    lico::runtime_mcp_composition::register_lazy_initializers();
    env_logger::Builder::from_default_env()
        .target(env_logger::Target::Stderr)
        .init();
    let args = lico_foundation::platform::launch::initialize(env::args().skip(1).collect())?;
    if args.as_slice() == [lico::platform::vendor_runtime::antigravity::CLI_SUBCOMMAND] {
        return Ok(lico::platform::vendor_runtime::antigravity::internal_receipt_main()?);
    }
    if args.len() >= 2 && args[..2] == ["prism", "hook"] {
        return prism_hook::entry(&args[2..]);
    }
    #[cfg(target_os = "macos")]
    if let [op, root, attempt] = args.as_slice()
        && op == "internal-update-launcher"
    {
        return lico::domain::client_update::launcher_action(root.as_ref(), attempt);
    }
    let json_output = args.last().is_some_and(|arg| arg == "--json");
    let (pre_dispatch_args, _) = lico_contracts::domains::strip_trailing_json(&args);
    let pre_dispatch_strs: Vec<&str> = pre_dispatch_args.iter().map(String::as_str).collect();
    if pre_dispatch_strs.as_slice() == ["--version"] {
        if json_output {
            print_json(&json!({
                "ok": true,
                "binary": "lico",
                "version": env!("CARGO_PKG_VERSION"),
            }));
        } else {
            println!("lico {}", env!("CARGO_PKG_VERSION"));
        }
        return Ok(());
    }
    if matches!(
        pre_dispatch_strs.as_slice(),
        ["serve", "--help" | "-h" | "help"] | ["conversation", "serve", "--help" | "-h" | "help"]
    ) {
        let usage = "Usage: lico serve --stdio\nUsage: lico conversation serve --stdio\nServe the native JSON-RPC 2.0 interface over standard input/output.";
        if json_output {
            print_json(&json!({
                "ok": true,
                "domain": "conversation",
                "action": "serve",
                "usage": usage,
            }));
        } else {
            println!("{usage}");
        }
        return Ok(());
    }
    if matches!(
        pre_dispatch_strs.as_slice(),
        ["network", "serve", "--help" | "-h" | "help"]
    ) {
        let usage = "Usage: lico network serve --stdio\nRun the isolated Cordinary station receive loop over standard input/output.";
        if json_output {
            print_json(&json!({
                "ok": true,
                "domain": "network",
                "action": "serve",
                "usage": usage,
            }));
        } else {
            println!("{usage}");
        }
        return Ok(());
    }
    // Process-mode entries: the single `lico` binary also carries the Lico
    // Agent runtime and the LLM gateway service process. They dispatch before
    // command admission and each acquires its own data-home lease.
    if args.len() >= 2 && args[..2] == ["agent", "run"] {
        std::process::exit(lico_agent::entry(args[2..].to_vec()));
    }
    if pre_dispatch_args.len() >= 2 && pre_dispatch_args[..2] == ["gateway", "run"] {
        std::process::exit(lico_llm_gateway::runner::entry_with_installer(
            pre_dispatch_args[2..].to_vec(),
            lico::platform::gateway_composition::install,
        ));
    }
    if pre_dispatch_args.len() >= 3 && pre_dispatch_args[..3] == ["gateway", "llm", "run"] {
        std::process::exit(lico_llm_gateway::runner::entry_with_installer(
            pre_dispatch_args[3..].to_vec(),
            lico::platform::gateway_composition::install,
        ));
    }
    // Zero-lock argv[1] routing: ordinary domain commands (`targets`,
    // `statistics`, `gateway`, `network`, `extensions`, `migrate`, `commands`,
    // and non-mutating `system` reads) NEVER acquire a global data-home file
    // lock or run startup handoff reconciliation before dispatch. Only
    // `system data-home relocate|recover|cleanup`, `system backup ...`, and the
    // persistent `conversation-host` writer acquire data-home access leases.
    let self_update = args.first().is_some_and(|cmd| cmd == "self-update")
        || (args.len() >= 2 && args[0] == "system" && args[1] == "self-update");
    let stateless_info_command = args.is_empty()
        || matches!(args.as_slice(), [cmd] if matches!(cmd.as_str(), "help" | "--help" | "-h" | "commands"))
        || matches!(args.as_slice(), [cmd, flag] if matches!(cmd.as_str(), "help" | "--help" | "-h" | "commands") && flag == "--json");
    if !stateless_info_command
        && !self_update
        && let Err(error) = lico::install_environment_ports()
    {
        eprintln!("lico environment ports remain unavailable: {error}");
    }
    // Dedicated conversation/Prism/catalog stdio RPC stream (with legacy alias).
    if pre_dispatch_args == ["conversation", "serve", "--stdio"]
        || pre_dispatch_args == ["serve", "--stdio"]
    {
        // The RPC wire response is already fail-closed and redacted. Keep the
        // process panic hook equally bounded so a panic payload cannot leak a
        // path, command argument, or secret to the parent application's logs.
        panic::set_hook(Box::new(|_| {
            eprintln!("lico RPC command terminated unexpectedly");
        }));
        return conversation_host::serve_proxy();
    }
    // Isolated Cordinary station receive loop moved OUT of conversation-host.
    if pre_dispatch_args == ["network", "serve", "--stdio"] {
        panic::set_hook(Box::new(|_| {
            eprintln!("lico network serve terminated unexpectedly");
        }));
        return serve_network_stdio();
    }
    if matches!(
        pre_dispatch_strs.as_slice(),
        ["serve", "--stdio", "--exclusive-data-home"]
            | ["serve", "--exclusive-data-home", "--stdio"]
            | ["conversation", "serve", "--stdio", "--exclusive-data-home"]
            | ["conversation", "serve", "--exclusive-data-home", "--stdio"]
            | ["system", "serve", "--stdio", "--exclusive-data-home"]
            | ["system", "serve", "--exclusive-data-home", "--stdio"]
    ) {
        panic::set_hook(Box::new(|_| {
            eprintln!("lico data-home operation terminated unexpectedly");
        }));
        let stdin = io::stdin();
        return serve_data_home_stdio_rpc(stdin.lock(), io::stdout(), execute_rpc_cli_compat)
            .map(|_| ());
    }
    if pre_dispatch_args == ["conversation", "serve"]
        || pre_dispatch_args == ["serve"]
        || pre_dispatch_args == ["network", "serve"]
    {
        let domain = if pre_dispatch_args[0] == "network" {
            DomainId::Network
        } else {
            DomainId::Conversation
        };
        let err = CommandError::new(
            domain,
            "cli_required_option_missing",
            format!("{} requires --stdio", pre_dispatch_args.join(" ")),
        );
        return emit_domain_error(err, json_output);
    }
    if pre_dispatch_args == ["rpc", "conversation-host", "--stop"]
        || pre_dispatch_args == ["rpc", "conversation-host", "stop"]
        || pre_dispatch_args == ["rpc", "conversation-host", "--shutdown"]
        || pre_dispatch_args == ["rpc", "conversation-host", "shutdown"]
    {
        return conversation_host::request_host_stop();
    }
    if pre_dispatch_args == ["rpc", "conversation-host"] {
        panic::set_hook(Box::new(|_| {
            eprintln!("lico conversation RPC host terminated unexpectedly");
        }));
        // Only the persistent conversation SQLite writer holds a shared
        // data-home lease so exclusive relocation can stop and drain it safely.
        let _data_home_access =
            lico_foundation::platform::data_home_access::acquire_process_data_home_access()?;
        let root = lico_foundation::platform::paths::portable_data_dir_read_only()?;
        lico::domain::client_update::reconcile_startup_handoff(&root)?;
        return conversation_host::serve_host();
    }

    if let Some(domain) = args.first().and_then(|arg| DomainId::from_prefix(arg)) {
        return dispatch_canonical_domain(domain, &args[1..], json_output, self_update);
    }

    // Legacy compatibility dispatch (zero eager global file lock, bulkhead-wrapped).
    let result = catch_unwind(AssertUnwindSafe(|| {
        lico::ffi::commands::native_rpc::normalize(args)
            .and_then(|args| materialize_private_stdin_json(args, io::stdin().lock()))
            .and_then(execute_local_cli)
    }));
    let result = match result {
        Ok(res) => res,
        Err(_) => {
            let err = CommandError::new(
                DomainId::System,
                "domain_panicked",
                "CLI command panicked and was contained",
            );
            if json_output {
                print_json(&err.to_error_json());
                std::process::exit(1);
            }
            return Err(err.into());
        }
    };
    emit_cli_execution(result, json_output, self_update)
}

/// Run the isolated Cordinary station receive loop until stdin closes.
fn serve_network_stdio() -> Result<()> {
    lico_network::serve_stdio()
}

/// Dispatch one of the 8 canonical top-level domain prefixes through its
/// isolated `licoup-cmd-*` crate bulkhead.
fn dispatch_canonical_domain(
    domain: DomainId,
    sub_args: &[String],
    json_output: bool,
    self_update: bool,
) -> Result<()> {
    // Allow `<domain> --help` / `<domain> help` to print the domain catalog entry.
    if (sub_args.is_empty()
        || matches!(sub_args, [flag] if matches!(flag.as_str(), "help" | "--help" | "-h"))
        || matches!(sub_args, [flag, fmt] if matches!(flag.as_str(), "help" | "--help" | "-h") && fmt == "--json"))
        && let Some(desc) = lico::ffi::commands::domain_catalog()
            .into_iter()
            .find(|d| d.id == domain)
    {
        print_json(&serde_json::to_value(desc)?);
        return Ok(());
    }

    if domain == DomainId::Migrate {
        let outcome = run_with_bulkhead(DomainId::Migrate, || {
            lico::migrate_bridge::execute_migrate_cli(sub_args).map_err(|err| {
                CommandError::new(DomainId::Migrate, "migrate_failed", err.to_string())
            })
        });
        return emit_domain_value(outcome, json_output);
    }

    if domain == DomainId::System && sub_args.first().map(String::as_str) == Some("data-home") {
        let outcome = lico_contracts::routes::system::execute_bulkhead(sub_args, |resolution| {
            let action = resolution
                .canonical_args
                .get(2)
                .map(String::as_str)
                .unwrap_or("status");
            let params =
                extract_data_home_params(&resolution.canonical_args[3..]).map_err(|err| {
                    CommandError::new(DomainId::System, "invalid_params", err.to_string())
                })?;
            let value = match action {
                "status" => lico::platform::data_home_relocation::status(),
                "relocate" => lico::platform::data_home_relocation::relocate(&params),
                "recover" => lico::platform::data_home_relocation::recover(&params),
                "cleanup" => lico::platform::data_home_relocation::cleanup_previous(&params),
                _ => Err(anyhow!("unknown system data-home subcommand: {action}")),
            }
            .map_err(|err| {
                CommandError::new(
                    DomainId::System,
                    "data_home_operation_failed",
                    err.to_string(),
                )
            })?;
            Ok(lico_contracts::domains::CommandResponse::Json(value))
        });
        return match outcome {
            Ok(lico_contracts::domains::CommandResponse::Json(value)) => {
                print_json(&value);
                Ok(())
            }
            Ok(lico_contracts::domains::CommandResponse::Usage(value)) => {
                print_json(&value);
                Ok(())
            }
            Ok(lico_contracts::domains::CommandResponse::Streamed) => Ok(()),
            Err(err) => emit_domain_error(err, json_output),
        };
    }

    let resolution = match domain {
        DomainId::Targets => lico_contracts::routes::targets::resolve_canonical(sub_args),
        DomainId::Statistics => lico_contracts::routes::statistics::resolve_canonical(sub_args),
        DomainId::Gateway => lico_contracts::routes::gateway::resolve_canonical(sub_args),
        DomainId::Network => lico_contracts::routes::network::resolve_canonical(sub_args),
        DomainId::Extensions => lico_contracts::routes::extensions::resolve_canonical(sub_args),
        DomainId::Conversation => lico_contracts::routes::conversation::resolve_canonical(sub_args),
        DomainId::System => lico_contracts::routes::system::resolve_canonical(sub_args),
        DomainId::Migrate => unreachable!("handled above"),
    };
    let resolution = match resolution {
        Ok(res) => res,
        Err(err) => return emit_domain_error(err, json_output),
    };
    if resolution.legacy_args.is_empty() {
        let err = CommandError::new(
            domain,
            "cli_operation_unsupported",
            format!(
                "{} requires a dedicated process mode",
                resolution.canonical_args.join(" ")
            ),
        );
        return emit_domain_error(err, json_output);
    }

    let legacy_args = resolution.legacy_args;
    let exec = catch_unwind(AssertUnwindSafe(|| {
        lico::ffi::commands::native_rpc::normalize(legacy_args)
            .and_then(|args| materialize_private_stdin_json(args, io::stdin().lock()))
            .and_then(execute_local_cli)
    }));
    match exec {
        Ok(result) => emit_cli_execution(result, json_output, self_update),
        Err(_) => emit_domain_error(CommandError::panicked(domain), json_output),
    }
}

fn extract_data_home_params(args: &[String]) -> Result<Value> {
    if args.is_empty() {
        return Ok(json!({}));
    }
    let materialized = materialize_private_stdin_json(args.to_vec(), io::stdin().lock())?;
    let mut i = 0;
    while i < materialized.len() {
        if (materialized[i] == "--stdin-json" || materialized[i] == "--params")
            && i + 1 < materialized.len()
        {
            return serde_json::from_str(&materialized[i + 1])
                .map_err(|_| anyhow!("invalid JSON payload for data-home command"));
        }
        i += 1;
    }
    Ok(json!({}))
}

fn emit_domain_value(
    outcome: std::result::Result<Value, CommandError>,
    json_output: bool,
) -> Result<()> {
    match outcome {
        Ok(value) => {
            print_json(&value);
            Ok(())
        }
        Err(err) => emit_domain_error(err, json_output),
    }
}

fn emit_domain_error(err: CommandError, json_output: bool) -> Result<()> {
    if json_output {
        print_json(&err.to_error_json());
        std::process::exit(1);
    }
    Err(err.into())
}

fn emit_cli_execution(
    result: Result<lico::ffi::commands::CliExecution>,
    json_output: bool,
    self_update: bool,
) -> Result<()> {
    if json_output && let Err(error) = &result {
        print_json(&json!({"ok":false,"error":stdio_rpc::stdio_rpc_command_error(error)}));
        std::process::exit(1);
    }
    match result? {
        lico::ffi::commands::CliExecution::Usage if json_output => {
            print_json(&json!(lico::ffi::commands::cli_command_help()))
        }
        lico::ffi::commands::CliExecution::Usage => print_usage(),
        lico::ffi::commands::CliExecution::Json(value) => {
            print_json(&value);
            if self_update && value["ok"] == false {
                std::process::exit(1);
            }
        }
        lico::ffi::commands::CliExecution::Streamed => {}
    }
    Ok(())
}

/// Adapter between `lico_conversation_host::ports::HostCliOutcome` and `lico::ffi::commands::CliExecution`.
fn execute_rpc_cli_compat(
    args: Vec<String>,
    portable_data_dir: Option<PathBuf>,
) -> Result<lico_conversation_host::ports::HostCliOutcome> {
    execute_rpc_cli(args, portable_data_dir)
}

/// Compose native command admission with the persistent host without Flutter.
fn execute_local_cli(args: Vec<String>) -> Result<lico::ffi::commands::CliExecution> {
    use lico::ffi::commands::{admit_cli_command, execute_cli, native_rpc};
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
    if command.path() == ["agent", "conversation", "steer"]
        && let Some(params) = command.option_json("stdin-json")
        && (params.get("adapterCallbackTokenRef").is_some()
            || params.get("interactionResponse").is_some())
        && let Ok(stream) = lico::platform::conversation_host_transport::connect_existing()
    {
        let request = native_rpc::host_steer_request(params)?;
        let response = native_rpc::execute_host_call(
            stream,
            request,
            io::stdout().lock(),
            native_rpc::HostOutput::Result,
        )?;
        if let lico::ffi::commands::CliExecution::Json(mut value) = response {
            if value.get("ok").and_then(Value::as_bool) == Some(false)
                && let Some(data) = value.pointer("/error/data").cloned()
            {
                value["error"] = data;
            }
            return Ok(lico::ffi::commands::CliExecution::Json(value));
        }
        return Ok(response);
    }
    if let Some((request, output)) = native_rpc::request_for_command(&command)? {
        let stream =
            conversation_host::connect_for_cli(command.option_flag("require-running-host"))?;
        return native_rpc::execute_host_call(stream, request, io::stdout().lock(), output);
    }
    let requires_host = matches!(
        command.path(),
        ["subagents", "execute"] | ["conversation", "list"] | ["mcp", "start" | "reload"]
    ) || (command.path() == ["conversation", "execute"]
        && command.option_flag("ensure-host"))
        || (command.path() == ["conversation", "get"]
            && command
                .option_text("conversation-id")
                .is_some_and(|value| !value.trim().is_empty()));
    if requires_host {
        drop(conversation_host::connect_for_cli(false)?);
    }
    command.execute()
}

#[cfg(test)]
#[path = "lico/tests.rs"]
mod tests;
