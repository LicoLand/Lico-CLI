//! Host serve-engine and force-stop contract tests for Kilo Code.

use super::{CONTROL_SPEC, kilo_serve_spec};
use a4aa_kilo_code::SERVE_SPEC;
use serde_json::json;

#[test]
fn the_engine_specification_and_the_force_stop_descriptor_are_one_contract() {
    let spec = kilo_serve_spec();
    let control = CONTROL_SPEC;
    assert_eq!(spec.identity, control.identity);
    assert_eq!(spec.state_dir, control.state_dir);
    assert_eq!(
        spec.errors.executable_missing,
        control.errors.executable_missing
    );
    assert_eq!(spec.errors.stop_failed, control.errors.stop_failed);

    let policy = &SERVE_SPEC;
    assert_eq!(spec.identity, policy.identity);
    assert_eq!(spec.default_port, policy.default_port);
    assert_eq!(spec.port_range_span, policy.port_range_span);
    assert_eq!(spec.default_host, policy.default_host);
    assert_eq!(spec.health_path, policy.health_path);
    assert_eq!(spec.session_probe_path, policy.session_probe_path);
    assert_eq!(spec.config_path, policy.config_path);
    assert_eq!(spec.provider_path, policy.provider_path);
    assert_eq!(spec.state_dir, policy.state_dir);
    assert_eq!(spec.state_schema_version, policy.state_schema_version);
    assert_eq!(
        spec.default_health_timeout_ms,
        policy.default_health_timeout_ms
    );
    assert_eq!(spec.reserved_ports, policy.reserved_ports);
    assert_eq!(spec.executable_environment, policy.executable_environment);
    assert_eq!(spec.default_executable, policy.default_executable);
    assert_eq!(
        spec.errors.executable_missing,
        policy.errors.executable_missing
    );
    assert_eq!(spec.errors.stop_failed, policy.errors.stop_failed);
}

#[test]
fn the_force_stop_descriptor_reads_the_upstream_endpoint_policy() {
    assert_eq!(CONTROL_SPEC.identity, SERVE_SPEC.identity);
    assert_eq!(CONTROL_SPEC.state_dir, SERVE_SPEC.state_dir);
    assert_eq!(
        CONTROL_SPEC.state_schema_version,
        SERVE_SPEC.state_schema_version
    );
    assert_eq!(CONTROL_SPEC.default_port, SERVE_SPEC.default_port);
    assert_eq!(CONTROL_SPEC.reserved_ports, SERVE_SPEC.reserved_ports);
    assert_eq!(
        CONTROL_SPEC.executable_environment,
        SERVE_SPEC.executable_environment
    );
}

#[test]
fn the_engine_launch_shape_is_this_agents_own() {
    let mut command = std::process::Command::new("kilo");
    (kilo_serve_spec().configure_command)(&mut command, "127.0.0.1", 4097);
    let args: Vec<_> = command
        .get_args()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();
    assert_eq!(args, ["serve", "--hostname", "127.0.0.1", "--port", "4097"]);
}

#[test]
fn readiness_reads_the_upstream_documents_and_crosses_with_its_models() {
    let spec = kilo_serve_spec();
    let ready = (spec.parse_readiness)(
        &json!({"healthy": true, "version": "1.2.3"}),
        &json!([]),
        &json!({"model": "kilo-auto/free"}),
        &json!({
            "all": [{"id": "kilo", "models": {"kilo-auto/free": {}}}],
            "default": {"kilo": "kilo-auto/free"}
        }),
    )
    .expect("a healthy endpoint with a provider catalogue is ready");
    assert_eq!(ready.version, "1.2.3");
    assert_eq!(ready.catalog.current.selector(), "kilo/kilo-auto/free");
    assert_eq!(ready.catalog.models.len(), 1);

    assert!(
        (spec.parse_readiness)(
            &json!({"healthy": true, "version": "1.2.3"}),
            &json!([]),
            &json!({}),
            &json!({"all": []}),
        )
        .is_none()
    );
}
