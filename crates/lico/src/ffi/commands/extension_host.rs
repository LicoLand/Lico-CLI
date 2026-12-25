//! The native command surface for the composed extension runtime.
//!
//! One route, one operation: run a single `agent-execution` call through the
//! production host. The command owns nothing the platform composition does not
//! already own — it resolves the caller's managed root, opens
//! [`ExtensionRuntime`] over it, and reports what the host's own lifecycle
//! produced. Nothing here decides a package's facts, a generation, an admission
//! or a settlement.

use super::{AdmittedCommand, CliExecution};
use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;

use lico_application::{ApplicationFailure, EffectCertainty};
use lico_extension_contracts::host_bridge::UiActionRequest;

use crate::platform::extension_host::isolation::IsolationMode;
use crate::platform::extension_host::{
    AgentExecutionCall, ExtensionRuntime, HostBridgeSupervisor, PermissionDecisionKind,
};

/// The report one `extension-host serve` call publishes.
const SERVE_SCHEMA: &str = "licoup.extension-host.serve.v1";
const UI_CATALOG_SCHEMA: &str = "licoup.extension-host.ui-catalog.v1";
const UI_OPEN_SCHEMA: &str = "licoup.extension-host.ui-open.v1";
const UI_ACTION_SCHEMA: &str = "licoup.extension-host.ui-action.v1";
const PERMISSION_DECIDE_SCHEMA: &str = "licoup.extension-host.permission-decide.v1";
const COLLABORATION_RUNS_SCHEMA: &str = "licoup.extension-host.collaboration-runs.v1";
const PEER_STATE_SCHEMA: &str = "licoup.extension-host.peer-state.v1";
const RESIDENT_STATUS_SCHEMA: &str = "licoup.extension-host.resident-status.v1";

/// The refusal envelope this surface publishes.
const ERROR_SCHEMA: &str = "licoup.extension-host.error.v1";

/// How long a call waits for settlement when the caller names no bound.
const DEFAULT_WAIT_MS: u64 = 30_000;

/// The longest a caller may wait for one call to settle.
const MAX_WAIT_MS: u64 = 10 * 60 * 1_000;

/// Run one `agent-execution` call through the host composed over a managed root.
pub(super) fn handle_serve(command: AdmittedCommand) -> Result<CliExecution> {
    let root = PathBuf::from(command.required_text("data-root"));
    let package_id = command.required_text("package-id").to_owned();
    let version = command.required_text("version").to_owned();
    let mode = isolation_mode(command.option_text("mode"))?;
    let wait = millis_option(command.option_text("await-ms"), "await-ms")?
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_millis(DEFAULT_WAIT_MS));
    let cancel_after = millis_option(command.option_text("cancel-after-ms"), "cancel-after-ms")?
        .map(Duration::from_millis);
    let request = command
        .option_json("request")
        .cloned()
        .unwrap_or(Value::Null);
    let runtime = match ExtensionRuntime::open(&root, mode) {
        Ok(runtime) => runtime,
        Err(failure) => return Ok(CliExecution::Json(failure_envelope(&failure))),
    };
    let mut call = AgentExecutionCall::new(request).with_wait(wait);
    if let Some(capability) = command.option_text("capability") {
        call = call.with_capability(capability);
    }
    if let Some(cancel_after) = cancel_after {
        call = call.with_cancel_after(cancel_after);
    }
    match runtime.serve_agent_execution(&package_id, &version, &call) {
        Ok(mut report) => {
            if let Some(object) = report.as_object_mut() {
                object.insert("schemaVersion".to_owned(), json!(SERVE_SCHEMA));
                object.insert("isError".to_owned(), json!(false));
            }
            Ok(CliExecution::Json(report))
        }
        Err(failure) => Ok(CliExecution::Json(failure_envelope(&failure))),
    }
}

/// `extension-host ui-catalog <data-root>` — list installed & enabled UI plugins.
pub(super) fn handle_ui_catalog(command: AdmittedCommand) -> Result<CliExecution> {
    let root = PathBuf::from(command.required_text("data-root"));
    let supervisor = match HostBridgeSupervisor::open(&root, IsolationMode::Restricted) {
        Ok(supervisor) => supervisor,
        Err(failure) => return Ok(CliExecution::Json(failure_envelope(&failure))),
    };
    match supervisor.ui_catalog() {
        Ok(plugins) => Ok(CliExecution::Json(json!({
            "schemaVersion": UI_CATALOG_SCHEMA,
            "isError": false,
            "plugins": plugins,
        }))),
        Err(failure) => Ok(CliExecution::Json(failure_envelope(&failure))),
    }
}

/// `extension-host ui-open <data-root> <package-id>` — open or refresh a plugin's declarative UI page.
pub(super) fn handle_ui_open(command: AdmittedCommand) -> Result<CliExecution> {
    let root = PathBuf::from(command.required_text("data-root"));
    let package_id = command.required_text("package-id").to_owned();
    let version = command.option_text("version").map(str::to_owned);
    if optional_isolation_mode(command.option_text("mode"))? == Some(IsolationMode::TrustedLocal) {
        return Ok(CliExecution::Json(failure_envelope(
            &ApplicationFailure::permanent(
                "extension_isolation_mode_forbidden",
                "extension/host-bridge",
            )
            .with_field("mode"),
        )));
    }
    let supervisor = match HostBridgeSupervisor::open(&root, IsolationMode::Restricted) {
        Ok(supervisor) => supervisor,
        Err(failure) => return Ok(CliExecution::Json(failure_envelope(&failure))),
    };
    match supervisor.ui_open(&package_id, version.as_deref()) {
        Ok(outcome) => {
            let mut body = serde_json::to_value(outcome)?;
            if let Some(obj) = body.as_object_mut() {
                obj.insert("schemaVersion".to_owned(), json!(UI_OPEN_SCHEMA));
                obj.insert("isError".to_owned(), json!(false));
            }
            Ok(CliExecution::Json(body))
        }
        Err(failure) => Ok(CliExecution::Json(failure_envelope(&failure))),
    }
}

/// `extension-host ui-action <data-root> <package-id> --action <action-id>` — dispatch a UI action.
pub(super) fn handle_ui_action(command: AdmittedCommand) -> Result<CliExecution> {
    let root = PathBuf::from(command.required_text("data-root"));
    let package_id = command.required_text("package-id").to_owned();
    let action_id = command
        .option_text("action")
        .ok_or_else(|| anyhow!("extension_host_action_required"))?
        .to_owned();
    let mut target_id = command.option_text("target-id").map(str::to_owned);
    let version = command.option_text("version").map(str::to_owned);
    if optional_isolation_mode(command.option_text("mode"))? == Some(IsolationMode::TrustedLocal) {
        return Ok(CliExecution::Json(failure_envelope(
            &ApplicationFailure::permanent(
                "extension_isolation_mode_forbidden",
                "extension/host-bridge",
            )
            .with_field("mode"),
        )));
    }
    let values = match command.option_json("payload") {
        None | Some(Value::Null) => Default::default(),
        Some(Value::Object(map)) => {
            if target_id.is_none()
                && let Some(Value::String(tid)) = map.get("targetId")
            {
                target_id = Some(tid.clone());
            }
            if let Some(Value::Object(inner_values)) = map.get("values") {
                inner_values
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            } else {
                map.iter()
                    .filter(|(k, _)| k.as_str() != "targetId")
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            }
        }
        Some(_) => return Err(anyhow!("extension_host_payload_invalid")),
    };

    let request = UiActionRequest {
        action_id,
        target_id,
        values,
    };
    let _ = crate::install_environment_ports();
    let supervisor = match HostBridgeSupervisor::open(&root, IsolationMode::Restricted) {
        Ok(supervisor) => supervisor,
        Err(failure) => return Ok(CliExecution::Json(failure_envelope(&failure))),
    };
    match supervisor.ui_action(&package_id, version.as_deref(), request) {
        Ok(outcome) => {
            let mut body = serde_json::to_value(outcome)?;
            if let Some(obj) = body.as_object_mut() {
                obj.insert("schemaVersion".to_owned(), json!(UI_ACTION_SCHEMA));
                obj.insert("isError".to_owned(), json!(false));
            }
            Ok(CliExecution::Json(body))
        }
        Err(failure) => Ok(CliExecution::Json(failure_envelope(&failure))),
    }
}

/// `extension-host permission-decide <data-root> <package-id> --capability <cap> --decision <decision>`
pub(super) fn handle_permission_decide(command: AdmittedCommand) -> Result<CliExecution> {
    let root = PathBuf::from(command.required_text("data-root"));
    let package_id = command.required_text("package-id").to_owned();
    let capability = command
        .option_text("capability")
        .ok_or_else(|| anyhow!("extension_host_capability_required"))?
        .to_owned();
    let decision_raw = command
        .option_text("decision")
        .ok_or_else(|| anyhow!("extension_host_decision_required"))?;
    let decision = match PermissionDecisionKind::parse(decision_raw) {
        Ok(decision) => decision,
        Err(failure) => return Ok(CliExecution::Json(failure_envelope(&failure))),
    };
    let supervisor = match HostBridgeSupervisor::open(&root, IsolationMode::Restricted) {
        Ok(supervisor) => supervisor,
        Err(failure) => return Ok(CliExecution::Json(failure_envelope(&failure))),
    };
    match supervisor.decide_permission(&package_id, &capability, decision) {
        Ok(record) => {
            let mut body = serde_json::to_value(record)?;
            if let Some(obj) = body.as_object_mut() {
                obj.insert("schemaVersion".to_owned(), json!(PERMISSION_DECIDE_SCHEMA));
                obj.insert("isError".to_owned(), json!(false));
            }
            Ok(CliExecution::Json(body))
        }
        Err(failure) => Ok(CliExecution::Json(failure_envelope(&failure))),
    }
}

/// `extension-host collaboration-runs <data-root>` — query or command plugin-projected collaboration runs.
pub(super) fn handle_collaboration_runs(command: AdmittedCommand) -> Result<CliExecution> {
    let root = PathBuf::from(command.required_text("data-root"));
    let conversation_id = command.option_text("conversation-id").map(str::to_owned);
    let run_id = command.option_text("run-id").map(str::to_owned);
    let revision = match command.option_text("revision") {
        None => None,
        Some(raw) => Some(
            raw.parse::<u64>()
                .map_err(|_| anyhow!("extension_host_revision_invalid"))?,
        ),
    };
    let cmd = command.option_json("command").cloned();
    let supervisor = match HostBridgeSupervisor::open(&root, IsolationMode::Restricted) {
        Ok(supervisor) => supervisor,
        Err(failure) => return Ok(CliExecution::Json(failure_envelope(&failure))),
    };
    match supervisor.collaboration_runs(
        conversation_id.as_deref(),
        run_id.as_deref(),
        revision,
        cmd,
    ) {
        Ok(outcome) => Ok(CliExecution::Json(json!({
            "schemaVersion": COLLABORATION_RUNS_SCHEMA,
            "isError": false,
            "snapshot": outcome.snapshot,
            "graph": outcome.graph,
            "commandResult": outcome.command_result,
        }))),
        Err(failure) => Ok(CliExecution::Json(failure_envelope(&failure))),
    }
}

/// `extension-host peer-state <data-root> <package-id>` — read or update host-mediated peer coordination state.
pub(super) fn handle_peer_state(command: AdmittedCommand) -> Result<CliExecution> {
    let root = PathBuf::from(command.required_text("data-root"));
    let package_id = command.required_text("package-id").to_owned();
    let auto_takeover = parse_optional_bool(command.option_text("set-auto-takeover"))?;
    let auto_forward = parse_optional_bool(command.option_text("set-auto-forward"))?;
    let carrier_owner = command.option_text("set-carrier-owner").map(str::to_owned);
    let updated_by = command.option_text("updated-by").map(str::to_owned);
    let expected_revision = match command.option_text("expected-revision") {
        None => None,
        Some(raw) => Some(
            raw.parse::<u64>()
                .map_err(|_| anyhow!("extension_host_revision_invalid"))?,
        ),
    };
    let supervisor = match HostBridgeSupervisor::open(&root, IsolationMode::Restricted) {
        Ok(supervisor) => supervisor,
        Err(failure) => return Ok(CliExecution::Json(failure_envelope(&failure))),
    };
    let result = if auto_takeover.is_some() || auto_forward.is_some() || carrier_owner.is_some() {
        supervisor.update_peer_state(
            &package_id,
            expected_revision,
            auto_takeover,
            auto_forward,
            carrier_owner.as_deref(),
            updated_by.as_deref(),
        )
    } else {
        supervisor.peer_state(&package_id)
    };
    match result {
        Ok(record) => {
            let mut body = serde_json::to_value(record)?;
            if let Some(obj) = body.as_object_mut() {
                obj.insert("schemaVersion".to_owned(), json!(PEER_STATE_SCHEMA));
                obj.insert("isError".to_owned(), json!(false));
            }
            Ok(CliExecution::Json(body))
        }
        Err(failure) => Ok(CliExecution::Json(failure_envelope(&failure))),
    }
}

/// `extension-host resident-status <data-root>` — read persisted resident `startup` plugin state and OS PID liveness.
pub(super) fn handle_resident_status(command: AdmittedCommand) -> Result<CliExecution> {
    let root = PathBuf::from(command.required_text("data-root"));
    let supervisor = match HostBridgeSupervisor::open(&root, IsolationMode::Restricted) {
        Ok(supervisor) => supervisor,
        Err(failure) => return Ok(CliExecution::Json(failure_envelope(&failure))),
    };
    match supervisor.resident_status() {
        Ok(snapshot) => {
            let mut body = serde_json::to_value(snapshot)?;
            if let Some(obj) = body.as_object_mut() {
                obj.insert("schemaVersion".to_owned(), json!(RESIDENT_STATUS_SCHEMA));
                obj.insert("isError".to_owned(), json!(false));
            }
            Ok(CliExecution::Json(body))
        }
        Err(failure) => Ok(CliExecution::Json(failure_envelope(&failure))),
    }
}

fn parse_optional_bool(raw: Option<&str>) -> Result<Option<bool>> {
    match raw {
        None => Ok(None),
        Some("true") => Ok(Some(true)),
        Some("false") => Ok(Some(false)),
        Some(_) => Err(anyhow!("extension_host_bool_invalid")),
    }
}

/// The envelope this surface publishes for a refusal.
///
/// The whole neutral failure travels: its code, its stage, whether a retry is
/// meaningful, the recovery action this interface projects, and whether an effect
/// may already have happened. A caller that only saw the code would have to
/// guess the last two. The recovery is the CLI projection, so "install or retry
/// the runtime" stays distinguishable from an ordinary retry.
fn failure_envelope(failure: &ApplicationFailure) -> Value {
    json!({
        "schemaVersion": ERROR_SCHEMA,
        "reasonCode": &failure.code,
        "stage": &failure.stage,
        "retryable": failure.retryable,
        "recovery": failure.recovery.cli_wire(),
        "effect": effect_name(failure.effect),
        "component": failure.component.as_ref(),
        "isError": true,
    })
}

const fn effect_name(effect: EffectCertainty) -> &'static str {
    match effect {
        EffectCertainty::NotAttempted => "not-attempted",
        EffectCertainty::Uncertain => "uncertain",
        EffectCertainty::Applied => "applied",
    }
}

/// The explicit isolation mode a caller selected, if any.
fn optional_isolation_mode(raw: Option<&str>) -> Result<Option<IsolationMode>> {
    match raw {
        None => Ok(None),
        Some("restricted") => Ok(Some(IsolationMode::Restricted)),
        Some("trusted-local") => Ok(Some(IsolationMode::TrustedLocal)),
        Some(_) => Err(anyhow!("extension_isolation_mode_unknown")),
    }
}

/// The isolation mode a caller selected, with the least privileged default.
fn isolation_mode(raw: Option<&str>) -> Result<IsolationMode> {
    Ok(optional_isolation_mode(raw)?.unwrap_or(IsolationMode::Restricted))
}

/// One bounded millisecond option.
fn millis_option(raw: Option<&str>, name: &str) -> Result<Option<u64>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let value: u64 = raw
        .parse::<u64>()
        .map_err(|_| anyhow!("extension_host_{name}_invalid"))?;
    if value > MAX_WAIT_MS {
        return Err(anyhow!("extension_host_{name}_out_of_range"));
    }
    Ok(Some(value))
}

#[cfg(test)]
mod tests {
    /// An unknown isolation mode is refused before any root is opened, so a
    /// typo cannot silently become the unconfined run.
    #[test]
    fn an_unknown_isolation_mode_is_refused() {
        assert_eq!(
            super::isolation_mode(Some("unconfined"))
                .expect_err("an unknown mode is not a mode")
                .to_string(),
            "extension_isolation_mode_unknown"
        );
        assert_eq!(
            super::isolation_mode(None).expect("the default is restricted"),
            crate::platform::extension_host::isolation::IsolationMode::Restricted
        );
        assert_eq!(
            super::optional_isolation_mode(None).expect("omitted mode stays none"),
            None
        );
        assert_eq!(
            super::optional_isolation_mode(Some("restricted")).expect("explicit restricted"),
            Some(crate::platform::extension_host::isolation::IsolationMode::Restricted)
        );
        assert_eq!(
            super::optional_isolation_mode(Some("trusted-local")).expect("explicit trusted-local"),
            Some(crate::platform::extension_host::isolation::IsolationMode::TrustedLocal)
        );
    }

    /// The bounded wait options are bounds, not suggestions.
    #[test]
    fn a_wait_option_beyond_the_bound_is_refused() {
        assert!(super::millis_option(Some("0"), "await-ms").is_ok());
        assert_eq!(
            super::millis_option(Some("not-a-number"), "await-ms")
                .expect_err("a non-numeric bound is refused")
                .to_string(),
            "extension_host_await-ms_invalid"
        );
        assert!(super::millis_option(Some("600001"), "await-ms").is_err());
    }

    /// A package that was never installed is refused by the store's own record
    /// before anything is derived from the request.
    // The refusal ordering asserted here is macOS-specific: hosts where the
    // extension isolation carrier is unavailable refuse earlier with
    // `extension_isolation_unavailable` instead.
    #[test]
    #[cfg(target_os = "macos")]
    fn a_package_that_is_not_installed_is_refused_without_starting_anything() {
        use super::super::{CliExecution, execute_cli};
        use serde_json::Value;
        use std::path::Path;

        let root =
            std::env::temp_dir().join(format!("licoup-extension-host-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let root_text = root.display().to_string();
        let execution = execute_cli(vec![
            "extension-host".to_owned(),
            "serve".to_owned(),
            root_text.clone(),
            "example.specialist.absent".to_owned(),
            "1.0.0".to_owned(),
        ])
        .expect("the route is admitted");
        let CliExecution::Json(report) = execution else {
            panic!("serve publishes a JSON report");
        };
        assert_eq!(report["isError"], Value::Bool(true));
        assert_eq!(report["reasonCode"], "extension_program_unavailable");
        assert_eq!(report["component"], "extension_host");
        assert_eq!(report["recovery"], "install_or_retry_runtime");
        assert!(Path::new(&root_text).exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
