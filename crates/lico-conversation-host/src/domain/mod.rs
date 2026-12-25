pub mod agent_hub;
pub mod agent_resource_usage;
pub mod agent_usage;
pub mod application_port;
pub mod assistant_continuity;
pub mod client_conversation;
pub mod conversation;
pub mod conversation_archive_jobs;
pub mod conversation_semantic;
pub mod conversation_snapshots;
pub mod conversations;
pub mod history_backup;
pub mod local_recovery;
pub mod native_roles;
pub mod project;
pub mod qualification;
pub mod skill_hub;
pub mod subagents;
pub mod workflow_runtime;

// Direct re-exports from already-extracted L0/L1/L2 workspace crates.
pub use lico_agent_targets::domain::cli_registration;
pub use lico_model_catalog::pricing as provider_model_pricing;
pub use lico_workflow_store as workflow_store;

/// Model registry facade delegating directly to `lico-model-catalog`.
pub mod model_registry {
    pub use lico_model_catalog::identity::{
        CanonicalModel, RegistrySnapshot, model_display_name, read, refresh,
        refresh_cached_snapshot, refresh_cached_snapshot_for_state_root, snapshot,
    };

    #[cfg(test)]
    pub fn with_test_snapshot<T>(
        _snapshot: std::sync::Arc<RegistrySnapshot>,
        f: impl FnOnce() -> T,
    ) -> T {
        f()
    }
}

/// Facade over `crate::ports::catalog_facts()` for `agent_catalog`.
pub mod agent_catalog {
    pub use crate::ports::CatalogEntryDto as AgentCatalogEntry;

    pub fn entries() -> Vec<AgentCatalogEntry> {
        crate::ports::catalog_facts()
            .map(|p| p.agent_catalog_entries())
            .unwrap_or_default()
    }

    pub fn supported_membership(
        extra_ids: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Vec<AgentCatalogEntry> {
        let extras: Vec<String> = extra_ids
            .into_iter()
            .map(|s| s.as_ref().to_owned())
            .collect();
        crate::ports::catalog_facts()
            .map(|p| p.agent_catalog_supported_membership(&extras))
            .unwrap_or_default()
    }

    pub fn extra_ids_from_params(params: &serde_json::Value) -> Vec<String> {
        crate::ports::catalog_facts()
            .map(|p| p.extra_ids_from_params(params))
            .unwrap_or_default()
    }
}

/// Facade over `crate::ports::catalog_facts()` for `agent_intelligence_catalog`.
pub mod agent_intelligence_catalog {
    pub use crate::domain::qualification;

    pub fn agent_model_max_intelligence(agent_id: &str, model_id: &str) -> Option<i64> {
        crate::ports::catalog_facts()?.agent_model_max_intelligence(agent_id, model_id)
    }

    pub fn merged_agent_model_score(agent_id: &str, model_id: &str) -> Option<i64> {
        crate::ports::catalog_facts()?.merged_agent_model_score(agent_id, model_id)
    }

    pub fn project_harness_catalog(agent_id: &str, limit: usize) -> serde_json::Value {
        crate::ports::catalog_facts()
            .map(|p| p.project_harness_catalog(agent_id, limit))
            .unwrap_or_else(|| serde_json::json!({ "models": [] }))
    }

    pub fn project_allowlisted_model(model_id: &str) -> Option<serde_json::Value> {
        crate::ports::catalog_facts()?.project_allowlisted_model(model_id)
    }

    pub fn task_tags_for_model(model_id: &str) -> Vec<String> {
        crate::ports::catalog_facts()
            .map(|p| p.task_tags_for_model(model_id))
            .unwrap_or_default()
    }
}

/// Facade over `crate::ports::provider_quota()` for `provider_quota`.
pub mod provider_quota {
    pub use crate::ports::DepletedWindowDto as DepletedBalanceWindow;

    pub fn cached_snapshots() -> std::collections::BTreeMap<&'static str, serde_json::Value> {
        crate::ports::provider_quota()
            .map(|p| p.cached_snapshots())
            .unwrap_or_default()
    }

    pub fn current_depleted_windows_and_healthy_agents() -> (Vec<DepletedBalanceWindow>, Vec<String>)
    {
        crate::ports::provider_quota()
            .map(|p| p.current_depleted_windows_and_healthy_agents())
            .unwrap_or_default()
    }

    pub fn depleted_window_for_agent(agent_id: &str) -> Option<DepletedBalanceWindow> {
        crate::ports::provider_quota()?.depleted_window_for_agent(agent_id)
    }
}

/// Facade over `crate::ports::dispatch_timeout()` for `dispatch_timeout_policy`.
pub mod dispatch_timeout_policy {
    use anyhow::{Result, anyhow};
    use serde_json::{Value, json};

    pub fn resolve_dispatch_timeout(params: &Value) -> Result<u64> {
        crate::ports::dispatch_timeout()
            .ok_or_else(|| anyhow!("dispatch_timeout_policy_unavailable"))?
            .resolve_dispatch_timeout(params)
    }

    pub fn load_or_default() -> Value {
        crate::ports::dispatch_timeout()
            .map(|p| p.load_or_default_json())
            .unwrap_or_else(|| json!({ "defaultTimeoutMs": 0, "agents": {} }))
    }

    pub fn policy_envelope(policy: &Value) -> Value {
        crate::ports::dispatch_timeout()
            .map(|p| p.policy_envelope_from_json(policy))
            .unwrap_or_else(|| json!({ "policy": policy }))
    }

    pub fn store(policy: &Value) -> Result<Value> {
        crate::ports::dispatch_timeout()
            .ok_or_else(|| anyhow!("dispatch_timeout_policy_unavailable"))?
            .store_policy_json(policy)
    }
}

/// Facade over `lico-agent-targets::domain::targets` + `crate::ports`.
pub mod targets {
    pub use lico_agent_targets::domain::targets::*;

    pub fn model_selection_matrix_document(
        target: &str,
        params: &serde_json::Value,
    ) -> anyhow::Result<serde_json::Value> {
        crate::ports::model_selection_matrix_document(target, params)
    }
}
