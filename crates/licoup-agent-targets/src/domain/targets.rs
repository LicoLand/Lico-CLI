//! The Agent inventory: the target declarations and the discovery that decides
//! which of them exist on this machine and where they live.

mod binaries;
mod catalog;
mod discovery;
mod manual;
mod model_catalog;
mod parameters;
mod platform_paths;
mod probe_pool;
mod processes;
mod runtime_binding;
mod scan_merge;
pub mod scan_paths;
mod support;
mod target_cache;
mod virtual_machine_discovery;

use crate::port::AgentTargetPort;
use anyhow::Result;
use serde_json::Value;
use std::path::PathBuf;

pub use binaries::find_binary;
#[cfg(target_os = "macos")]
pub use binaries::native_codex_executable;
pub use catalog::{AdapterCapabilities, TargetCandidate, TargetDef};
pub use catalog::{normalize_target, target_def, target_defs};

pub fn scan_targets(port: &AgentTargetPort) -> Result<Value> {
    discovery::scan_targets(port)
}

/// Local inventory only. Never execute an Agent, discover VMs, or refresh catalogs.
pub fn local_conversation_targets(port: &AgentTargetPort) -> Result<Vec<TargetCandidate>> {
    conversation_targets_with_models(port, false)
}

pub fn conversation_targets_with_models(
    port: &AgentTargetPort,
    refresh_models: bool,
) -> Result<Vec<TargetCandidate>> {
    conversation_targets_with_models_filtered(port, refresh_models, None)
}

pub fn conversation_targets_with_models_filtered(
    port: &AgentTargetPort,
    refresh_models: bool,
    agent_id_filter: Option<&str>,
) -> Result<Vec<TargetCandidate>> {
    let store = licoup_client_state::ClientStateStore::portable_read_only()?;
    let manual = manual::manual_targets_read_only(&store).unwrap_or_default();
    let params = serde_json::json!({"includeAccessibleEnvironments": false,"includeHistoryModelCatalog":false,"agentCliModelLookupTimeoutMs":8000,"nativeModelIds":true});
    let mut context = processes::ScanContext::snapshot_from_params(&params);
    let normalized_filter = agent_id_filter
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(normalize_target);
    let mut targets = Vec::new();
    for def in target_defs() {
        if let Some(ref filter) = normalized_filter
            && !def.id.eq_ignore_ascii_case(filter)
        {
            continue;
        }
        let entry = manual
            .iter()
            .find(|entry| entry.target == def.id && entry.location == "local");
        let Ok(mut candidate) = scan_merge::scan_target_read_only_with_manual(
            port,
            &def,
            entry,
            None,
            &mut context,
            &params,
        ) else {
            continue;
        };
        if candidate.status == "not-detected"
            || matches!(
                candidate.adapter_capabilities.conversation_driver.as_str(),
                "" | "unsupported" | "unavailable"
            )
        {
            continue;
        }
        if refresh_models
            || matches!(
                def.id,
                "codex" | "opencode" | "devin" | "factory" | "claude-code"
            )
        {
            let mut lookup = scan_merge::model_catalog_params(
                def.id,
                candidate.binary_path.as_deref().map(std::path::Path::new),
                &params,
            );
            lookup["enableAgentCliModelLookup"] =
                Value::Bool(refresh_models && matches!(def.id, "opencode" | "devin" | "factory"));
            let config = scan_merge::model_config_path(
                def.id,
                candidate.config_path.as_deref().map(std::path::Path::new),
            );
            let catalog = model_catalog::model_catalog_for_target(port, def.id, config, &lookup);
            candidate.model_catalog = Some(catalog);
        }
        if !refresh_models || candidate.model_catalog.is_none() {
            target_cache::hydrate_model_catalog(port, &store, &mut candidate);
        }
        targets.push(candidate);
    }
    Ok(targets)
}

pub fn scan_targets_with_params(port: &AgentTargetPort, params: &Value) -> Result<Value> {
    discovery::scan_targets_with_params(port, params)
}

pub fn available_runtime_executable(port: &AgentTargetPort, target: &str) -> Option<PathBuf> {
    runtime_binding::available_runtime_executable(port, target)
}

/// The executable of one declared runtime source; missing or stale bindings
/// fall back to the default highest-priority healthy source.
pub fn available_runtime_executable_for_source(
    port: &AgentTargetPort,
    target: &str,
    source_id: &str,
) -> Option<PathBuf> {
    runtime_binding::available_runtime_executable_for_source(port, target, source_id)
}

/// The local executable a user saved for one Agent, read from the portable
/// client-state store. This is the manual override the launcher validates
/// before any automatic route is considered.
pub fn manual_runtime_executable(
    target: &str,
) -> Result<Option<PathBuf>, runtime_binding::ManualRuntimeError> {
    runtime_binding::manual_runtime_executable(target)
}

/// The saved local executable read from a caller-supplied store, so the
/// launcher and the crate's tests read the same records the scan wrote.
pub fn manual_runtime_executable_from_store(
    store: &licoup_client_state::ClientStateStore,
    target: &str,
) -> Result<Option<PathBuf>, runtime_binding::ManualRuntimeError> {
    runtime_binding::manual_runtime_executable_from_store(store, target)
}

pub use runtime_binding::ManualRuntimeError;

/// CLI/runtime executable presence for the adapter management catalog: the
/// agent's official binary names on the automatic search dirs, or a verified
/// product-bundled executable (editor extension or desktop bundle).
///
/// Presence is discovery only: it runs no conversation probe, so it reads no
/// fact owned above this crate and takes no port.
pub fn agent_cli_executable(agent_id: &str) -> Option<PathBuf> {
    let def = catalog::target_def(agent_id).ok()?;
    binaries::find_target_binary(&def, &Value::Null)
        .or_else(|| binaries::find_extension_bundled_binary(&def))
}

/// Desktop application presence for the adapter management catalog. Only
/// agents with a verified desktop bundle mapping can report detection.
pub fn agent_desktop_app_detected(agent_id: &str) -> bool {
    binaries::desktop_app_executable(agent_id).is_some()
}

pub fn add_target(port: &AgentTargetPort, params: &Value) -> Result<Value> {
    manual::add_target(port, params)
}

pub fn inspect_target(port: &AgentTargetPort, target: &str) -> Result<Value> {
    discovery::inspect_target(port, target)
}

/// Inspect one target without executing its binary, reading its model or
/// history stores, or refreshing persisted discovery state.
pub fn inspect_target_read_only(port: &AgentTargetPort, target: &str) -> Result<Value> {
    discovery::inspect_target_read_only(port, target)
}

pub fn inspect_target_with_params(port: &AgentTargetPort, params: &Value) -> Result<Value> {
    discovery::inspect_target_with_params(port, params)
}

#[cfg(test)]
mod tests;
