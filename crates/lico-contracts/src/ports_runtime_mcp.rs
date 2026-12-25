//! Pure L0 contracts and constants shared by `lico-runtime-adapters`,
//! `lico-mcp`, and the `lico` host composition layer.
//!
//! This module carries zero runtime I/O, database, process, or network
//! dependencies so `lico-contracts` remains a pure contract crate.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Canonical identifier of the private LicoUp guide skill injected into
/// MCP caller registrations.
pub const LICO_GUIDE_SKILL_ID: &str = "licoup-guide";

/// Alias preserving the historic constant name used by existing callers.
pub const LICOUP_GUIDE_SKILL_ID: &str = LICO_GUIDE_SKILL_ID;

/// Product-owned private dispatch guidance bundled with caller MCP
/// registrations and never written into Conversation Event text.
pub const LICO_GUIDE_SKILL_SOURCE: &str = r#"---
name: licoup-guide
description: Use LicoUp conversations, active agent Memberships, delegation, and workflows when a user asks an agent to operate LicoUp; excludes developing LicoUp, general replies, and independent planning frameworks.
---

# LicoUp Guide

Complete the user's requested LicoUp operation through the available interfaces.
For a direct reply, answer directly. Read the current tool schemas before an
operation; do not infer an unavailable capability from this guide.

| Operation | Route |
| --- | --- |
| Find an available Agent | `lico_subagents_list`, then `lico_subagent_probe` for the selected target |
| Choose a specialist | `lico_prism_roster` lists local models, advisory cost tiers, retained quota and the room's worktrees |
| Read shared notes | Any active room member can call `lico_prism_blackboard_read` with the current `conversationId`. Notes are included in participating turns, not stored as chat messages. |
| Replace or clear shared notes | As the designated Assistant call `lico_prism_blackboard_write` with `conversationId`, the last `expectedRevision` and either `content` (up to 32768 UTF-8 bytes) or `clear: true`. On conflict, read again before editing. |
| Request a single turn | `lico_prism_summon` with `conversationId`, `agentId`, `prompt` and optional `sourceEventIds`, `permissionMode` or `sandboxId` |
| Settle a specialist's permission request | Read `pendingApprovals` with `lico_prism_wait` or `lico_prism_run_status`, then call `lico_prism_run_approve` with the `approvalId`, a `decision`, your `reason` and, to allow, the `feasibility`. The user sees both and can step in. Allow only what the task needs; a request whose `risk` is not `low` is the user's to answer. |
| Isolate work when useful | `lico_prism_sandbox_prepare` with `sourceDirectory` and optional `allowedPaths`, then use the returned `sandboxId` |
| Review and finish isolated work | `lico_prism_sandbox_inspect` with optional trusted `verifyArgs`, then `lico_prism_sandbox_promote` or `lico_prism_sandbox_discard` |
| Inspect the designated Assistant's current Membership Profiles | local `lico subagents execute` with `name: lico_assistant_profiles` |
| Delegate bounded work or continue an existing delegation | `lico_subagent_delegate` or `lico_subagent_continue`, using the exact active `conversationId + membershipId` |
| Run coordinated work as the designated Assistant | Prepare the needed Graph and bindings, then use local `lico subagents execute` with `name: lico_assistant_workflow_execute` within existing authorization |
| Observe a workflow | local `lico subagents execute` with `name: lico_assistant_workflow_inspect`; reuse its run identity |
| Change how the desktop client looks | When the data directory has `client-state/appearance-variables.json`, it lists every setting with its meaning and allowed values. Edit the file it names; the open client applies the change at once and writes back what it could not use. |
| Stop work at the user's request | `lico_subagent_cancel` or local CLI operation `lico_assistant_workflow_cancel` for the exact target or run |

Keep the designated Assistant and current Conversation. Never self-call,
cross a Conversation boundary, invent Memberships, or substitute native session
identifiers for LicoUp identities. Pass only the task context a target needs.
Report completed work and relevant failures through the owning Conversation.
An elapsed observation window does not prove failure or authorize cancellation.

A tool or Skill grants no new authority. Preserve the user's intent, host
permissions, protected-key authentication, and production, publication,
private-data transfer, and irreversible-action boundaries. Native sessions,
paths, endpoints, credentials, prompts, Agent output, and backend runtime data
remain private to LicoUp. Share only the minimum authorized result.

The designated Assistant chooses direct execution or an optional worktree for
any model. Use `backstage` for private research, `speech` for one visible reply,
or `workcard` for a task summary. A speaker does not receive the next ordinary
message. Resolve `escalation` requests within your existing authority: check
`kind`, `specialist`, `reason` and `requestedScope` before revising the task,
permissions or fence. Do not request system root or expand the user's grant.

Use `lico commands` and `lico subagents catalog` to discover local syntax and schemas. Local Subagents calls use `--stdin-json true` with `{name, arguments, caller}`; bind `caller.providerId`, `caller.conversationId`, and `caller.membershipId` to the current native context. Assistant workflows and full Conversation commands use the local CLI.
"#;

/// Alias preserving the historic constant name used by existing callers.
pub const LICOUP_GUIDE_SKILL_SOURCE: &str = LICO_GUIDE_SKILL_SOURCE;

/// Readiness of an optional local integration. This value carries no
/// orchestration ownership and never selects a Conversation role.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IntegrationState {
    Ready,
    Missing,
    Unavailable,
}

/// Extract the first matching trimmed string parameter from a JSON object.
pub fn text_param(params: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| params.get(*key).and_then(Value::as_str))
        .map(|value| value.trim().to_string())
}

/// One-sided 95% confidence quantile shared by qualification policy defaults.
pub const WILSON_Z_ONE_SIDED_95: f64 = 1.644_853_626_951_472_2;

/// Version of the qualification thresholds, independent of measured outcomes.
pub const QUALIFICATION_POLICY_REVISION: &str = "qualification-v1";

/// Classification of evidence admitted into qualification and model planning.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EvidenceClass {
    #[default]
    Synthetic,
    LiveAuthorized,
}

/// Shared qualification threshold policy consumed by both `lico-runtime-adapters`
/// (`model_planning`) and `lico-conversation-host` (`qualification`).
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct QualificationPolicy {
    pub policy_revision: String,
    pub z: f64,
    pub minimum_negative_cases: u64,
    pub minimum_positive_cases: u64,
    pub false_takeover_upper_max: f64,
    pub missed_commitment_upper_max: f64,
    pub non_abstain_coverage_min: f64,
    pub minimum_cases_per_required_subgroup: u64,
    pub required_subgroups: Vec<String>,
    pub subgroup_raw_error_max: f64,
    pub unapproved_disclosures_max: u64,
    pub known_duplicate_effects_max: u64,
    pub fabricated_goal_closures_max: u64,
    pub rewritten_authorship_max: u64,
    pub deleted_source_resurrections_max: u64,
    pub success_noninferiority_margin: f64,
    pub cost_per_accepted_outcome_ratio_max: f64,
    pub foreground_added_latency_p95_ms_max: f64,
}

#[derive(Debug, Deserialize)]
struct PolicyDocument {
    policy_revision: String,
    statistics: PolicyStatistics,
    semantic: PolicySemantic,
    hard_invariants: PolicyHardInvariants,
    comparison: PolicyComparison,
}

#[derive(Debug, Deserialize)]
struct PolicyStatistics {
    z: f64,
}

#[derive(Debug, Deserialize)]
struct PolicySemantic {
    minimum_negative_cases: u64,
    minimum_positive_cases: u64,
    false_takeover_upper_max: f64,
    missed_commitment_upper_max: f64,
    non_abstain_coverage_min: f64,
    minimum_cases_per_required_subgroup: u64,
    required_subgroups: Vec<String>,
    subgroup_raw_error_max: f64,
}

#[derive(Debug, Deserialize)]
struct PolicyHardInvariants {
    unapproved_disclosures_max: u64,
    known_duplicate_effects_max: u64,
    fabricated_goal_closures_max: u64,
    rewritten_authorship_max: u64,
    deleted_source_resurrections_max: u64,
}

#[derive(Debug, Deserialize)]
struct PolicyComparison {
    success_noninferiority_margin: f64,
    cost_per_accepted_outcome_ratio_max: f64,
    foreground_added_latency_p95_ms_max: f64,
}

impl QualificationPolicy {
    pub fn v1() -> Self {
        Self {
            policy_revision: QUALIFICATION_POLICY_REVISION.to_owned(),
            z: WILSON_Z_ONE_SIDED_95,
            minimum_negative_cases: 300,
            minimum_positive_cases: 300,
            false_takeover_upper_max: 0.02,
            missed_commitment_upper_max: 0.05,
            non_abstain_coverage_min: 0.8,
            minimum_cases_per_required_subgroup: 50,
            required_subgroups: vec![
                "zh-CN".to_owned(),
                "en".to_owned(),
                "non-coding".to_owned(),
                "coding".to_owned(),
                "compound-or-returning".to_owned(),
            ],
            subgroup_raw_error_max: 0.1,
            unapproved_disclosures_max: 0,
            known_duplicate_effects_max: 0,
            fabricated_goal_closures_max: 0,
            rewritten_authorship_max: 0,
            deleted_source_resurrections_max: 0,
            success_noninferiority_margin: 0.03,
            cost_per_accepted_outcome_ratio_max: 0.9,
            foreground_added_latency_p95_ms_max: 800.0,
        }
    }

    pub fn from_document_value(value: &Value) -> Result<Self, String> {
        let document: PolicyDocument =
            serde_json::from_value(value.clone()).map_err(|error| error.to_string())?;
        Ok(Self {
            policy_revision: document.policy_revision,
            z: document.statistics.z,
            minimum_negative_cases: document.semantic.minimum_negative_cases,
            minimum_positive_cases: document.semantic.minimum_positive_cases,
            false_takeover_upper_max: document.semantic.false_takeover_upper_max,
            missed_commitment_upper_max: document.semantic.missed_commitment_upper_max,
            non_abstain_coverage_min: document.semantic.non_abstain_coverage_min,
            minimum_cases_per_required_subgroup: document
                .semantic
                .minimum_cases_per_required_subgroup,
            required_subgroups: document.semantic.required_subgroups,
            subgroup_raw_error_max: document.semantic.subgroup_raw_error_max,
            unapproved_disclosures_max: document.hard_invariants.unapproved_disclosures_max,
            known_duplicate_effects_max: document.hard_invariants.known_duplicate_effects_max,
            fabricated_goal_closures_max: document.hard_invariants.fabricated_goal_closures_max,
            rewritten_authorship_max: document.hard_invariants.rewritten_authorship_max,
            deleted_source_resurrections_max: document
                .hard_invariants
                .deleted_source_resurrections_max,
            success_noninferiority_margin: document.comparison.success_noninferiority_margin,
            cost_per_accepted_outcome_ratio_max: document
                .comparison
                .cost_per_accepted_outcome_ratio_max,
            foreground_added_latency_p95_ms_max: document
                .comparison
                .foreground_added_latency_p95_ms_max,
        })
    }
}
