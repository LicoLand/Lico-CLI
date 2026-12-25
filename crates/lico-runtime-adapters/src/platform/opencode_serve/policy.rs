//! The serve specification this host runs for the OpenCode endpoint.

use std::process::Command;

use super::super::local_service::{
    ServeErrorCodes, ServeModel, ServeModelCatalog, ServeReadiness, ServeSpec,
};
use a4aa_opencode::SERVE_SPEC as VENDOR_SPEC;
use serde_json::Value;

pub(super) const SPEC: ServeSpec = ServeSpec {
    identity: VENDOR_SPEC.identity,
    default_port: VENDOR_SPEC.default_port,
    port_range_span: VENDOR_SPEC.port_range_span,
    default_host: VENDOR_SPEC.default_host,
    health_path: VENDOR_SPEC.health_path,
    session_probe_path: VENDOR_SPEC.session_probe_path,
    config_path: VENDOR_SPEC.config_path,
    provider_path: VENDOR_SPEC.provider_path,
    state_dir: VENDOR_SPEC.state_dir,
    state_schema_version: VENDOR_SPEC.state_schema_version,
    default_health_timeout_ms: VENDOR_SPEC.default_health_timeout_ms,
    reserved_ports: VENDOR_SPEC.reserved_ports,
    executable_environment: VENDOR_SPEC.executable_environment,
    default_executable: VENDOR_SPEC.default_executable,
    configure_command,
    parse_readiness,
    errors: ServeErrorCodes {
        executable_missing: VENDOR_SPEC.errors.executable_missing,
        port_exhausted: VENDOR_SPEC.errors.port_exhausted,
        start_failed: VENDOR_SPEC.errors.start_failed,
        health_failed: VENDOR_SPEC.errors.health_failed,
        attach_probe_failed: VENDOR_SPEC.errors.attach_probe_failed,
        not_found: VENDOR_SPEC.errors.not_found,
        request_failed: VENDOR_SPEC.errors.request_failed,
        invalid_json: VENDOR_SPEC.errors.invalid_json,
        invalid_state: VENDOR_SPEC.errors.invalid_state,
        stop_failed: VENDOR_SPEC.errors.stop_failed,
    },
};

fn parse_readiness(
    health: &Value,
    sessions: &Value,
    config: &Value,
    providers: &Value,
) -> Option<ServeReadiness> {
    let parsed = a4aa::proto::openagent_serve::readiness(health, sessions, config, providers)?;
    Some(ServeReadiness {
        version: parsed.version,
        catalog: ServeModelCatalog {
            current: ServeModel {
                provider_id: parsed.catalog.current.provider_id,
                model_id: parsed.catalog.current.model_id,
            },
            models: parsed
                .catalog
                .models
                .into_iter()
                .map(|m| ServeModel {
                    provider_id: m.provider_id,
                    model_id: m.model_id,
                })
                .collect(),
        },
        health: parsed.health,
    })
}

fn configure_command(command: &mut Command, host: &str, port: u16) {
    command
        .arg("serve")
        .args(["--hostname", host, "--port", &port.to_string()]);
}
