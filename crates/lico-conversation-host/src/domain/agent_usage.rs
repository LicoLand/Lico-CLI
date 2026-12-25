//! Local-only agent token usage facade.
//!
//! The measurement engine lives in `agent-statistics`; this module keeps the
//! product readers and the host composition that answers the engine's catalog,
//! summary and readiness questions.

mod agent_usage_codex;
mod agent_usage_native;
pub mod host;
mod model_aggregation;

pub use acativa::usage_ledger::{
    WORKFLOW_LEDGER_REPORT_SCHEMA, graph_admission_report, release_graph_command,
    reserve_graph_command, settle_graph_command,
};
pub use agent_statistics::contract::supported_agents;
pub use agent_statistics::incremental::{UsageIncrementalAuthority, UsageWindowProjection};
pub use agent_statistics::journal::{
    EventOutcome, EventSettlement, FactOutcome, FactPage, FactReceipt, IngestReport, MeteringFact,
    MeteringFactPort, PendingObligation, SettlementEligibility, SourceAdmission, UsageJournal,
    UsageSourcePort,
};
pub use agent_statistics::source_host::{
    ReadingSettlement, UsageSourceHost, held_metering, install, source_host,
};
pub(crate) use agent_statistics::variant::model_label as recorded_usage_model;
use serde_json::Value;

pub fn scan(params: &Value) -> anyhow::Result<Value> {
    let mut result = agent_statistics::scan(params)?;
    model_aggregation::project(params, &mut result);
    Ok(result)
}

pub fn report(params: &Value) -> anyhow::Result<Value> {
    let mut result = retained(params)?;
    model_aggregation::project(params, &mut result);
    Ok(result)
}

fn retained(params: &Value) -> anyhow::Result<Value> {
    if !params.is_object()
        || ["agent", "target"]
            .iter()
            .any(|key| params[*key].is_string())
    {
        return agent_statistics::report(params);
    }
    // The engine retains diagnostics in the same bounded collection as full
    // scans. Select workspace reports before applying the caller's limit.
    let limit = params["limit"]
        .as_u64()
        .or_else(|| params["limit"].as_str()?.trim().parse().ok())
        .unwrap_or(10);
    let mut options = params.clone();
    options["limit"] = Value::from(agent_statistics::contract::MAX_REPORTS);
    let mut result = agent_statistics::report(&options)?;
    if let Some(reports) = result["reports"].as_array_mut() {
        let workspace = |report: &Value| {
            report["summary"]["agentCount"]
                .as_u64()
                .is_some_and(|count| count > 1)
                || report["agents"]
                    .as_array()
                    .is_some_and(|agents| agents.len() > 1)
        };
        if reports.iter().any(workspace) {
            reports.retain(workspace);
        }
        reports.truncate(limit as usize);
    }
    Ok(result)
}

#[cfg(test)]
mod tests;
