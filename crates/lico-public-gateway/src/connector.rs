//! Host argument grammar and startup diagnostics; Registrar drives the session.
use fairliny_registrar::{
    connector::{ConnectorOptions, run_with_options},
    transport::{ConnectorDiscoveryError, load_connector_discovery},
};
use lico_public_gateway::{application::server_definition, private_state};
use std::process::ExitCode;

const PREFIX: &str = "lico-subagent-mcp";
const CALLER_ENV: &str = "LICO_MCP_CALLER_PROVIDER";
const LEGACY_CALLER_ENV: &str = "LICOUP_MCP_CALLER_PROVIDER";

pub fn run(args: &[String]) -> ExitCode {
    let argument = match args {
        [] => None,
        [flag, provider] if flag == "--caller" => Some(provider.as_str()),
        _ => {
            // Registrar's standalone --home must not override the leased data home.
            eprintln!("{PREFIX}: unexpected arguments; the accepted form is --caller <provider>");
            return ExitCode::FAILURE;
        }
    };
    if private_state::configure_reader().is_err() {
        eprintln!("{PREFIX}: subagent_mcp_discovery_unavailable");
        return ExitCode::FAILURE;
    }
    let env = std::env::var(CALLER_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var(LEGACY_CALLER_ENV).ok());
    let env = env.as_deref().filter(|s| !s.trim().is_empty());
    if !matches!((argument, env), (Some(a), Some(e)) if a != e)
        && let Some(caller) = argument.or(env).map(str::trim).filter(|s| !s.is_empty())
    {
        // Preserve the product's process-start diagnostics. Registrar performs
        // the authoritative discovery and admission for the actual session.
        match load_connector_discovery(caller) {
            Ok(_) => {}
            Err(ConnectorDiscoveryError::CallerNotSupported(seats)) => {
                eprintln!(
                    "{PREFIX}: '{caller}' is not an admitted Subagents caller (supported: {})",
                    seats.join(", ")
                );
                return ExitCode::FAILURE;
            }
            Err(ConnectorDiscoveryError::Unavailable) => {
                eprintln!("{PREFIX}: subagent_mcp_discovery_unavailable");
                return ExitCode::FAILURE;
            }
        }
    }
    run_with_options(
        args,
        &ConnectorOptions {
            diagnostic_prefix: PREFIX,
            caller_env_var: CALLER_ENV,
            definition: server_definition(),
        },
    )
}
