use super::{
    ConversationStore, EventPartKind, MembershipStatus, NewEventPart, Principal, PrincipalKind,
    ProfileIntentUpdate,
};
use anyhow::{Result, anyhow};
use serde_json::{Map, Value, json};
mod approval;
pub(super) mod events;
use super::EventKind;
mod sandbox;
pub(super) use sandbox::reconcile_sandboxes;

use crate::domain::assistant_continuity::execution::event_source_ref;
use anyhow::ensure;
use lico_application::room::{RoomCapability, RoomOperation};
use lico_conversation::continuity::source_is_revoked_now;
use lico_conversation::{PrismActor, SectionPatch};
use std::sync::Arc;
pub(super) mod runs;

pub(super) fn execute(
    store: &ConversationStore,
    mut request: Value,
    runtime: Option<&Arc<dyn runs::PrismRuntime>>,
) -> Result<Value> {
    use RoomOperation::*;
    if let Some(raw_room) = request.get("conversationId").and_then(Value::as_str)
        && raw_room.starts_with("prism-")
        && let Ok(resolved) = store.resolve_conversation_id(raw_room)
    {
        request["conversationId"] = Value::String(resolved);
    }
    let actor = if request["action"] == "conversation.room.mcp" {
        ensure!(
            runtime.is_some(),
            "persistent_conversation_transport_required"
        );
        ensure!(
            request.as_object().is_some_and(|o| o.len() == 3),
            "invalid_request"
        );
        let scope = request["caller"]
            .as_object()
            .ok_or_else(|| anyhow!("prism_scope_denied"))?;
        ensure!(
            scope.keys().all(|k| matches!(
                k.as_str(),
                "providerId" | "conversationId" | "membershipId" | "prismRunLineage"
            )),
            "prism_scope_denied"
        );
        let room = required_str(scope, "conversationId")?;
        ensure!(
            request["request"]["conversationId"] == room,
            "prism_scope_denied"
        );
        let actor = PrismActor::Member {
            membership: required_str(scope, "membershipId")?.to_owned(),
            provider: required_str(scope, "providerId")?.to_owned(),
            lineage_digest: scope
                .get("prismRunLineage")
                .map(|_| required_str(scope, "prismRunLineage").map(runs::digest))
                .transpose()?,
        };
        request = request["request"].take();
        actor
    } else {
        if request["action"] == Inspect.capability().action
            && (request.get("verifyCommand").is_some() || request.get("verifyArgs").is_some())
        {
            request["action"] = json!(Verify.capability().action);
        }
        PrismActor::Owner
    };
    let object = request
        .as_object()
        .ok_or_else(|| anyhow!("invalid_request"))?;
    let capability = RoomCapability::by_action(required_str(object, "action")?)
        .ok_or_else(|| anyhow!("invalid_request"))?;
    ensure!(capability.accepts(object, true), "invalid_request");
    let operation = capability.operation;
    if matches!(actor, PrismActor::Owner)
        && (matches!(
            operation,
            Summon | BlackboardWrite | BlackboardPatch | Promote
        ) || object.contains_key("callerAgentId")
            || object.contains_key("callerSessionId")
            || object.contains_key("callerConversationId"))
    {
        let _ = record_owner_caller_handoff(store, object);
    }
    let mut author = None;
    let mut delegated = None;
    if let PrismActor::Member {
        membership,
        provider,
        lineage_digest,
    } = &actor
    {
        let room = required_str(object, "conversationId")?;
        if operation == BlackboardRead && lineage_digest.is_none() {
            ensure!(
                store
                    .get(room)?
                    .memberships
                    .iter()
                    .any(|m| m.id == *membership
                        && m.status == MembershipStatus::Active
                        && m.principal.agent_id.as_ref() == Some(provider)),
                "prism_scope_denied"
            );
        } else {
            let (member, parent) = store.prism_actor_scope(room, &actor)?;
            author = Some(member);
            delegated = parent;
            if delegated.is_some() {
                ensure!(
                    matches!(
                        operation,
                        Summon
                            | RunStatus
                            | RunsList
                            | Wait
                            | BlackboardPatch
                            | ContextSearch
                            | ContextSlice
                    ),
                    "prism_scope_denied"
                );
            }
        }
    }
    match operation {
        Roster => handle_room_roster(object),
        Summon => runs::summon(store, object, &actor, runtime, |params| match runtime {
            Some(rt) => rt.send(params),
            None => crate::agent_port::send(params),
        }),
        RunStatus | ContextSearch | ContextSlice => {
            let result = runs::read(store, operation, object, &actor, runtime)?;
            if operation == ContextSearch
                && matches!(actor, PrismActor::Member { .. })
                && let Some(hub) = runtime.and_then(|rt| rt.event_hub())
            {
                let room = required_str(object, "conversationId")?;
                let run_id = delegated
                    .as_deref()
                    .or_else(|| optional_str(object, "runId"))
                    .unwrap_or_default();
                let provider = match &actor {
                    PrismActor::Member { provider, .. } => provider.as_str(),
                    PrismActor::Owner => "owner",
                };
                hub.record_room_event(
                    room,
                    run_id,
                    provider,
                    None,
                    "mcp.context.search",
                    "running",
                    "context search",
                );
            }
            Ok(result)
        }
        RunsList => runs::list_runs(store, object, &actor, runtime),
        Wait => runs::wait_runs(store, object, &actor, runtime),
        RunCancel => runs::cancel_run(store, object, &actor, delegated.is_some(), runtime),
        RunApprove => runs::approve_run(store, object, &actor),
        Prepare => sandbox::handle_sandbox_prepare(object),
        Inspect => sandbox::inspect(&request),
        Verify => sandbox::verify(&request),
        Promote => sandbox::handle_sandbox_promote(store, object),
        Discard => sandbox::handle_sandbox_discard(object),
        BlackboardRead => Ok(serde_json::to_value(
            store.room_blackboard(required_str(object, "conversationId")?)?,
        )?),
        BlackboardPatch => {
            let mut patch = object.clone();
            patch.remove("action");
            patch.remove("callerAgentId");
            patch.remove("callerSessionId");
            patch.remove("callerConversationId");
            let mut patch: SectionPatch = serde_json::from_value(Value::Object(patch))?;
            patch.author_membership_id = author;
            patch.delegated_run_id = delegated;
            let board = store.patch_room_blackboard(&patch)?;
            if let Some(ref run_id) = patch.delegated_run_id
                && let Some(hub) = runtime.and_then(|rt| rt.event_hub())
            {
                let provider = match &actor {
                    PrismActor::Member { provider, .. } => provider.as_str(),
                    PrismActor::Owner => "owner",
                };
                hub.record_room_event(
                    &patch.conversation_id,
                    run_id,
                    provider,
                    None,
                    "mcp.blackboard.patch",
                    "running",
                    &format!("patched section {}", patch.key),
                );
            }
            let mut result = serde_json::to_value(board)?;
            result["ok"] = json!(true);
            Ok(result)
        }
        BlackboardWrite => {
            let content = if object.get("clear") == Some(&Value::Bool(true)) {
                ""
            } else {
                object
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("invalid_request"))?
            };
            let board = store.write_room_blackboard(
                required_str(object, "conversationId")?,
                content,
                object.get("expectedRevision").and_then(Value::as_u64),
                author
                    .as_deref()
                    .or_else(|| optional_str(object, "authorMembershipId")),
            )?;
            let mut value = serde_json::to_value(board)?;
            value["ok"] = json!(true);
            Ok(value)
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SummonPosture {
    Backstage,
    Workcard,
    Speech,
}

impl SummonPosture {
    pub fn parse(raw: Option<&str>) -> Result<Self> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("workcard") => Ok(Self::Workcard),
            Some("backstage") => Ok(Self::Backstage),
            Some("speech") => Ok(Self::Speech),
            Some(_) => Err(anyhow!("invalid_summon_posture")),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Backstage => "backstage",
            Self::Workcard => "workcard",
            Self::Speech => "speech",
        }
    }
}

pub fn classify_model_tier(agent_id: &str, model: &str) -> &'static str {
    let combined = format!(
        "{}:{}",
        agent_id.to_ascii_lowercase(),
        model.to_ascii_lowercase()
    );
    if combined.contains("astra")
        || combined.contains("opus")
        || combined.contains("pro")
        || combined.contains("-sol")
    {
        "heavy"
    } else if combined.contains("flash")
        || combined.contains("mini")
        || combined.contains("lite")
        || agent_id.eq_ignore_ascii_case("opencode")
        || agent_id.eq_ignore_ascii_case("pi")
    {
        "scout"
    } else {
        "specialist"
    }
}

fn default_display_name(agent_id: &str) -> String {
    match agent_id {
        "codex" => "Codex".to_owned(),
        "claude-code" => "Claude Code".to_owned(),
        "antigravity" => "Antigravity".to_owned(),
        "devin" => "Devin".to_owned(),
        "factory" => "Factory".to_owned(),
        "opencode" => "OpenCode".to_owned(),
        "pi" => "Pi Agent".to_owned(),
        "kimi-code" => "Kimi Code".to_owned(),
        "kilo-code" => "Kilo Code".to_owned(),
        other => other.to_owned(),
    }
}

pub(super) fn probe_external_caller_session(
    store: &ConversationStore,
    agent_id: &str,
    session_id: &str,
) -> lico_a4aa_bridge::prism_artifacts::NativeSessionFacts {
    if let Some(facts) =
        lico_a4aa_bridge::prism_artifacts::inspect_native_session_facts(agent_id, session_id, None)
    {
        return facts;
    }
    // Also check if this exact (agent_id, session_id) is already a known native session
    // recorded by LicoUp's own runtime dispatch for an A4AA-backed adapter.
    if lico_a4aa_bridge::card_for(agent_id).is_some()
        && let Ok(refs) = store.list(true)
    {
        for summary in refs {
            if let Ok(native_refs) = store.native_session_references(&summary.id)
                && native_refs
                    .iter()
                    .any(|r| r.agent_id == agent_id && r.native_session_id == session_id)
            {
                return lico_a4aa_bridge::prism_artifacts::NativeSessionFacts {
                    exists: true,
                    resumable: true,
                    ..Default::default()
                };
            }
        }
    }
    lico_a4aa_bridge::prism_artifacts::NativeSessionFacts::default()
}

pub(super) fn record_owner_caller_handoff(
    store: &ConversationStore,
    object: &Map<String, Value>,
) -> Result<Option<Value>> {
    let Some(room) = optional_str(object, "conversationId") else {
        return Ok(None);
    };
    let caller_agent = optional_str(object, "callerAgentId");
    let caller_session = optional_str(object, "callerSessionId")
        .or_else(|| optional_str(object, "callerConversationId"));
    if let (Some(agent_id), Some(session_id)) = (caller_agent, caller_session) {
        let facts = probe_external_caller_session(store, agent_id, session_id);
        let display = default_display_name(agent_id);
        let outcome = store.record_prism_external_caller(
            room,
            Some((agent_id, &display)),
            Some(session_id),
            facts.source_path.as_deref(),
            facts
                .working_directory
                .as_deref()
                .or_else(|| optional_str(object, "workingDirectory")),
            facts.model.as_deref(),
            facts.reasoning_effort.as_deref(),
            None,
            facts.exists && facts.resumable,
        )?;
        return Ok(Some(outcome));
    }
    let display_pair = caller_agent.map(|id| (id, default_display_name(id)));
    let outcome = store.record_prism_external_caller(
        room,
        display_pair.as_ref().map(|(id, name)| (*id, name.as_str())),
        None,
        None,
        optional_str(object, "workingDirectory"),
        None,
        None,
        None,
        false,
    )?;
    Ok(Some(outcome))
}

pub(super) fn reconcile_prism_assistant_turn(
    store: &ConversationStore,
    conversation_id: &str,
    membership_id: &str,
    agent_id: &str,
) -> Result<Option<String>> {
    let conv = store.get(conversation_id)?;
    if !conv.is_group {
        return Ok(None);
    }
    let handoff = store.prism_handoff_state(conversation_id)?;
    if let Some(ref state) = handoff {
        match state.mode.as_deref() {
            Some("bound") => {
                let target_agent = state.agent_id.as_deref().unwrap_or(agent_id);
                let target_session = state.session_id.as_deref().unwrap_or_default();
                let probed = if target_agent.eq_ignore_ascii_case(agent_id)
                    && !target_session.trim().is_empty()
                {
                    probe_external_caller_session(store, agent_id, target_session)
                } else {
                    Default::default()
                };
                if probed.exists && probed.resumable {
                    let delta = compose_prism_prior_context(
                        store,
                        conversation_id,
                        state.seq,
                        PriorContext::Handoff,
                    )?;
                    let _ = store.mark_prism_handoff_bridged(conversation_id);
                    return Ok(delta);
                }
                // Probe failed or Assistant switched to a different Agent: start a clean
                // native conversation and carry prior room context forward.
                store.clear_prism_assistant_binding(conversation_id, membership_id)?;
                let full =
                    compose_prism_prior_context(store, conversation_id, 0, PriorContext::Handoff)?;
                let _ = store.mark_prism_handoff_bridged(conversation_id);
                return Ok(full);
            }
            Some("bridged") => {
                let target_agent = state.agent_id.as_deref().unwrap_or(agent_id);
                let target_session = state.session_id.as_deref().unwrap_or_default();
                if !target_session.trim().is_empty() {
                    let probed = if target_agent.eq_ignore_ascii_case(agent_id) {
                        probe_external_caller_session(store, agent_id, target_session)
                    } else {
                        Default::default()
                    };
                    if !probed.exists || !probed.resumable {
                        store.clear_prism_assistant_binding(conversation_id, membership_id)?;
                        return compose_prism_prior_context(
                            store,
                            conversation_id,
                            0,
                            PriorContext::Handoff,
                        );
                    }
                }
            }
            Some("anonymous") => {
                store.clear_prism_assistant_binding(conversation_id, membership_id)?;
                let full =
                    compose_prism_prior_context(store, conversation_id, 0, PriorContext::Handoff)?;
                let _ = store.mark_prism_handoff_bridged(conversation_id);
                return Ok(full);
            }
            _ => {}
        }
    }
    // Even without an explicit handoff marker, include any specialist workcards
    // settled after this Assistant membership's most recent message in the room.
    let events = store.page_events(conversation_id, None, 100)?.events;
    let last_assistant_seq = events
        .iter()
        .rev()
        .find(|e| {
            e.kind == EventKind::Message
                && e.author_membership_id.as_deref() == Some(membership_id)
                && e.finalized
        })
        .map(|e| e.sequence)
        .unwrap_or(0);
    compose_prism_prior_context(
        store,
        conversation_id,
        last_assistant_seq,
        PriorContext::SpecialistTurns,
    )
}

enum PriorContext {
    Handoff,
    SpecialistTurns,
}

fn compose_prism_prior_context(
    store: &ConversationStore,
    conversation_id: &str,
    after_seq: i64,
    scope: PriorContext,
) -> Result<Option<String>> {
    let conv = store.get(conversation_id)?;
    let member_names: std::collections::HashMap<String, String> = conv
        .memberships
        .into_iter()
        .map(|m| (m.id, m.principal.display_name))
        .collect();
    let page = store.page_events(conversation_id, (after_seq > 0).then_some(after_seq), 60)?;
    let mut lines = Vec::new();
    let mut total_bytes = 0usize;
    for ev in page.events {
        if !ev.finalized || ev.kind != EventKind::Message {
            continue;
        }
        // Ordinary group turns rely on continuity selection for participant messages.
        if matches!(scope, PriorContext::SpecialistTurns)
            && ev.causation_id.as_deref() != Some("dynamic-room.turn")
        {
            continue;
        }
        let source = event_source_ref(&ev.id, None, ev.sequence);
        if source_is_revoked_now(store, conversation_id, &source).unwrap_or(true) {
            continue;
        }
        let mut meta_obj = None;
        let mut text_buf = String::new();
        for p in &ev.parts {
            match p.kind {
                EventPartKind::Metadata => {
                    if meta_obj.is_none()
                        && let Ok(v) = serde_json::from_str::<Value>(&p.content)
                        && v.get("kind")
                            .and_then(Value::as_str)
                            .is_some_and(|k| k.starts_with("dynamic-room."))
                    {
                        meta_obj = Some(v);
                    }
                }
                EventPartKind::Text => {
                    text_buf.push_str(&p.content);
                }
                _ => {}
            }
        }
        let trimmed = text_buf.trim();
        if trimmed.is_empty() {
            continue;
        }
        let speaker = if let Some(ref m) = meta_obj {
            let label = m
                .get("displayName")
                .or_else(|| m.get("agentId"))
                .and_then(Value::as_str)
                .unwrap_or("Specialist");
            let model = m
                .get("model")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            match model {
                Some(mod_name) => format!("[Specialist {label} ({mod_name})]"),
                None => format!("[Specialist {label}]"),
            }
        } else if let Some(ref author_id) = ev.author_membership_id {
            let name = member_names
                .get(author_id)
                .map(String::as_str)
                .unwrap_or("Participant");
            format!("[{name}]")
        } else {
            "[Room]".to_owned()
        };
        let excerpt: String = if trimmed.len() <= 1600 {
            trimmed.to_owned()
        } else {
            let cut = trimmed.floor_char_boundary(1600);
            format!("{}…", &trimmed[..cut])
        };
        let entry = format!("{speaker}: {excerpt}");
        total_bytes = total_bytes.saturating_add(entry.len());
        lines.push(entry);
        if total_bytes >= 16_000 {
            break;
        }
    }
    if lines.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!(
        "## Prior Prism Room Context\nThe following room activity occurred prior to this turn:\n\n{}",
        lines.join("\n\n")
    )))
}

pub(super) fn post_targets(raw: Option<&Value>) -> Result<Vec<(Principal, ProfileIntentUpdate)>> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let items = raw.as_array().ok_or_else(|| anyhow!("invalid_request"))?;
    if items.len() > 100 {
        return Err(anyhow!("mention_limit_exceeded"));
    }
    items
        .iter()
        .map(|value| {
            let object = value
                .as_object()
                .ok_or_else(|| anyhow!("invalid_request"))?;
            if object.iter().any(|(key, value)| {
                !matches!(
                    key.as_str(),
                    "agentId"
                        | "displayName"
                        | "model"
                        | "reasoningEffort"
                        | "sourceId"
                        | "posture"
                ) || !(value.is_string() || value.is_null())
                    || value.as_str().is_some_and(|s| s.contains('\0'))
            }) || optional_str(object, "posture").is_some_and(|posture| posture != "speech")
            {
                return Err(anyhow!("invalid_request"));
            }
            let id = required_str(object, "agentId")?;
            let name = optional_str(object, "displayName")
                .map(str::to_owned)
                .unwrap_or_else(|| default_display_name(id));
            Ok((
                principal(id, &name),
                ProfileIntentUpdate {
                    preferred_model: optional_str(object, "model").map(str::to_owned),
                    preferred_reasoning_effort: optional_str(object, "reasoningEffort")
                        .map(str::to_owned),
                    preferred_source_id: optional_str(object, "sourceId").map(str::to_owned),
                    ..Default::default()
                },
            ))
        })
        .collect()
}

fn principal(agent_id: &str, display_name: &str) -> Principal {
    Principal {
        id: format!("agent:{agent_id}"),
        kind: PrincipalKind::Agent,
        display_name: display_name.to_owned(),
        agent_id: Some(agent_id.to_owned()),
        created_at_unix_ms: 0,
    }
}

pub(super) fn handle_subagent_admit(
    store: &ConversationStore,
    object: &Map<String, Value>,
) -> Result<Value> {
    let conversation_id = required_str(object, "conversationId")?;
    let caller_id = required_str(object, "callerMembershipId")?;
    let agent_id = required_str(object, "agentId")?;
    let model = optional_str(object, "preferredModel");
    let conversation = store.get(conversation_id)?;
    let caller = conversation
        .memberships
        .iter()
        .find(|m| m.id == caller_id && m.status == MembershipStatus::Active)
        .and_then(|m| m.principal.agent_id.as_deref())
        .ok_or_else(|| anyhow!("subagent_caller_membership_inactive"))?;
    let registry = crate::platform::runtime_adapters::production_subagent_registry(
        crate::target_port::agent_target_port(),
    );
    if !registry.caller_providers().any(|p| p.as_str() == caller) {
        return Err(anyhow!("subagent_caller_invalid"));
    }
    if !registry.providers().any(|p| p.as_str() == agent_id) {
        return Err(anyhow!("subagent_target_invalid"));
    }
    let membership_id = store.admit_specialist(
        conversation_id,
        Some((caller_id, caller)),
        principal(agent_id, &default_display_name(agent_id)),
        &ProfileIntentUpdate {
            preferred_model: model.map(str::to_owned),
            preferred_reasoning_effort: optional_str(object, "preferredReasoningEffort")
                .map(str::to_owned),
            preferred_permission_mode: optional_str(object, "preferredPermissionMode")
                .map(str::to_owned),
            ..Default::default()
        },
        optional_str(object, "workingDirectory"),
    )?;
    Ok(json!({"membershipId":membership_id}))
}

pub(super) fn handle_subagent_binding_set(
    store: &ConversationStore,
    object: &Map<String, Value>,
) -> Result<Value> {
    let session_id = optional_str(object, "runtimeSessionId");
    let working_directory = optional_str(object, "workingDirectory");
    if session_id.is_none() && working_directory.is_none() {
        return Err(anyhow!("invalid_request"));
    }
    store.set_subagent_binding(
        required_str(object, "conversationId")?,
        required_str(object, "membershipId")?,
        session_id,
        working_directory,
    )?;
    Ok(json!({"ok":true}))
}

fn roster_models(agent_id: &str, catalog: Option<&Value>) -> Vec<Value> {
    catalog
        .and_then(|v| v["models"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let id = entry
                .as_str()
                .or_else(|| entry["name"].as_str())
                .or_else(|| entry["id"].as_str())
                .filter(|id| !id.is_empty())?;
            let mut model =
                json!({"id":id,"tier":classify_model_tier(agent_id,id),"sandboxOptional":true});
            if let Some(efforts) = entry["reasoningEfforts"]
                .as_array()
                .filter(|items| !items.is_empty())
            {
                model["reasoningEfforts"] = json!(efforts);
            }
            Some(model)
        })
        .collect()
}

pub(super) fn handle_room_roster(object: &Map<String, Value>) -> Result<Value> {
    crate::agent_port::install();
    let quota = crate::domain::provider_quota::cached_snapshots();
    let targets = lico_agent_targets::domain::targets::conversation_targets_with_models_filtered(
        &crate::target_port::agent_target_port(),
        object
            .get("refreshModels")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        optional_str(object, "agentId"),
    )
    .unwrap_or_default();
    let specialists: Vec<_> = targets
        .into_iter()
        .map(|entry| {
            let id = entry.target.as_str();
            let models = roster_models(id, entry.model_catalog.as_ref());
            let default_tier = models
                .first()
                .and_then(|model| model["tier"].as_str())
                .unwrap_or_else(|| classify_model_tier(id, ""));
            json!({
                "agentId": id,
                "displayName": entry.label,
                "status": entry.status,
                "configured": entry.configured,
                "roleTier": default_tier,
                "sandboxOptional": true,
                "models": models,
                "quotaSnapshot": quota.get(id),
            })
        })
        .collect();
    Ok(json!({
        "schemaVersion":"licoup.dynamic-room.roster.v1", "specialists":specialists,
        "quotaSnapshots":quota.values().collect::<Vec<_>>(),
        "sandboxes":sandbox::list_sandboxes(optional_str(object,"conversationId")).unwrap_or_default()
    }))
}

fn part(kind: EventPartKind, content: String) -> NewEventPart {
    NewEventPart {
        id: String::new(),
        kind,
        content,
    }
}
const SUMMON_TIMEOUT_MS: u64 = 600_000;
const READ_ONLY_BOUNDARY: &str = "[READ-ONLY SPECIALIST TURN: Inspect and report only. Do not create, modify, or delete any files or run mutating commands.]";

fn apply_turn_policy(
    params: &mut Value,
    agent: &str,
    object: &Map<String, Value>,
    read_only: bool,
) {
    let timeout = object
        .get("timeoutMs")
        .and_then(Value::as_u64)
        .unwrap_or(SUMMON_TIMEOUT_MS);
    params["timeoutMs"] = json!(timeout);
    if timeout == 0 {
        params["timeoutUnbounded"] = json!(true);
    }
    let permission = optional_str(object, "permissionMode");
    let interactive = matches!(permission, Some("ask" | "normal" | "plan"));
    if !interactive {
        params["allowAll"] = json!(true);
        params["approvalScope"] = json!("turn");
    }
    if agent.eq_ignore_ascii_case("codex") {
        if read_only || permission == Some("plan") {
            params["sandbox"] = json!("read-only");
            params["approvalPolicy"] = json!("never");
        } else if !interactive {
            let sandbox = match permission {
                None
                | Some("auto" | "autonomous" | "workspace-write" | "accept-edits" | "smart") => {
                    "workspace-write"
                }
                Some("bypass" | "danger-full-access" | "dangerous") => "danger-full-access",
                Some(mode) => mode,
            };
            params["sandbox"] = json!(sandbox);
            params["approvalPolicy"] = json!("never");
        }
    } else if agent == "devin" {
        params["permissionMode"] = json!(match permission {
            Some("ask" | "plan" | "normal") => "normal",
            Some("workspace-write" | "accept-edits") => "accept-edits",
            None | Some("auto" | "autonomous" | "bypass") => "autonomous",
            Some("smart") => "smart",
            Some("dangerous" | "danger-full-access") => "dangerous",
            _ => "normal",
        });
    } else if let Some(mode) = permission {
        params["permissionMode"] = json!(mode);
    }
}

#[cfg(test)]
fn summon_with(
    store: &ConversationStore,
    object: &Map<String, Value>,
    send: impl FnOnce(&Value) -> Result<Value, crate::platform::runtime_adapters::RuntimeAdapterError>,
) -> Result<Value> {
    runs::summon(store, object, &PrismActor::Owner, None, send)
}

/// Provider diagnostics are not assistant content. Keep a short first sentence,
/// never an attached response, URL, header, credential or request context.
pub fn diagnostic_summary(raw: &str) -> Option<&str> {
    let first = raw.lines().next()?.trim();
    let text = first
        .split_once(". ")
        .map(|(prefix, _)| &first[..=prefix.len()])
        .unwrap_or(first);
    let lower = text.to_ascii_lowercase();
    if text.is_empty()
        || text.len() > 240
        || text.contains([
            '@', '/', '\\', '{', '}', '[', ']', '<', '>', '=', '?', '&', '`', '"',
        ])
        || text.chars().any(char::is_control)
        || [
            "bearer",
            "token",
            "credential",
            "authorization",
            "secret",
            "cookie",
            "password",
            "api key",
            "api_key",
            "api-key",
            "request id",
            "request-id",
            "request_id",
            "requestid",
            "sessionid",
            "access key",
            "authentication header",
            "billing.",
            "account.",
            "sk-",
            "ghp_",
            "http:",
            "https:",
            "www.",
            "response.body",
        ]
        .iter()
        .any(|key| lower.contains(key))
        || text
            .split_whitespace()
            .any(|word| word.len() > 42 || word.chars().filter(char::is_ascii_digit).count() > 6)
    {
        return None;
    }
    Some(text)
}

fn scope_summary(scope: &Value) -> Option<Value> {
    let safe = |text: &str| {
        (!text.starts_with('/')
            && !text.contains("..")
            && text.len() <= 160
            && text
                .split('/')
                .all(|segment| diagnostic_summary(segment) == Some(segment)))
        .then(|| json!(text))
    };
    if let Some(text) = scope.as_str() {
        return safe(text);
    }
    let items = scope
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .filter_map(safe)
        .collect::<Vec<_>>();
    (!items.is_empty()).then_some(Value::Array(items))
}
fn specialist_escalation(agent: &str, response: &Value) -> Option<Value> {
    let reported = response["output"]
        .as_str()
        .filter(|s| s.trim_start().starts_with('{'))
        .and_then(|text| serde_json::from_str::<Value>(text).ok());
    let request = response
        .get("escalation")
        .filter(|v| v.is_object())
        .or_else(|| {
            reported
                .as_ref()?
                .get("escalation")
                .filter(|v| v.is_object())
        });
    let error = &response["error"];
    let code = error["code"].as_str().unwrap_or_default();
    let kind = if let Some(kind) = request
        .and_then(|v| v["kind"].as_str())
        .filter(|s| matches!(*s, "scope" | "permission" | "blocked"))
    {
        kind
    } else if error["userInteractionRequired"] == true
        || code.contains("permission")
        || code.contains("approval")
    {
        "permission"
    } else if code.contains("scope") {
        "scope"
    } else if response["turnStatus"] == "blocked"
        || error["turnStatus"] == "blocked"
        || code.contains("blocked")
    {
        "blocked"
    } else {
        return None;
    };
    let reason = request
        .and_then(|v| v["reason"].as_str())
        .or_else(|| error["message"].as_str())
        .and_then(diagnostic_summary)
        .unwrap_or("The specialist needs an Assistant decision.");
    let scope = request
        .and_then(|v| v.get("requestedScope"))
        .or_else(|| error.get("requestedScope"))
        .or_else(|| error.get("toolName"))
        .or_else(|| error.get("requestMethod"))
        .and_then(scope_summary);
    Some(json!({"kind":kind,"specialist":agent,"reason":reason,"requestedScope":scope}))
}

fn scope_escalation(agent: &str, inspection: Option<&Value>) -> Option<Value> {
    let violations = inspection?["scopeViolations"].as_array()?;
    if violations.is_empty() {
        return None;
    }
    let paths: Vec<_> = violations
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|v| v.split_once(':').map(|(_, path)| path))
        .collect();
    Some(json!({"kind":"scope","specialist":agent,
        "reason":"The workspace contains changes outside the permitted scope.","requestedScope":paths}))
}

pub(super) fn format_blackboard_context(
    store: &ConversationStore,
    conversation_id: &str,
) -> Result<Option<String>> {
    store
        .room_blackboard(conversation_id)?
        .format_blackboard_context()
}

fn assemble_context_packet(
    store: &ConversationStore,
    conversation_id: &str,
    source_event_ids: &[String],
    instruction: &str,
) -> Result<String> {
    let mut packet = String::new();
    if let Some(anchor) = store
        .governance()
        .ok()
        .and_then(|gov| gov.format_anchor_context(conversation_id).ok().flatten())
    {
        packet.push_str(&anchor);
        packet.push_str("\n\n");
    }
    if let Some(board) = format_blackboard_context(store, conversation_id)? {
        packet.push_str(&board);
        packet.push_str("\n\n");
    }
    if source_event_ids.is_empty() {
        packet.push_str(instruction);
        return Ok(packet);
    }
    packet.push_str("[Room Context Packet — Original Referenced Events]\n");
    for event_id in source_event_ids {
        let event = store
            .event(conversation_id, event_id)?
            .ok_or_else(|| anyhow!("conversation_event_not_found"))?;
        let excerpt = event
            .parts
            .iter()
            .filter(|part| part.kind == EventPartKind::Text)
            .map(|part| part.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if excerpt.trim().is_empty() {
            return Err(anyhow!("conversation_event_not_found"));
        }
        packet.push_str(&format!("--- Event {event_id} ---\n{excerpt}\n"));
    }
    packet.push_str("--- End Room Context Packet ---\n\n");
    packet.push_str(instruction);
    Ok(packet)
}

fn required_str<'a>(object: &'a Map<String, Value>, key: &str) -> Result<&'a str> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("invalid_request"))
}

/// The driver's sanitized terminal failure, reduced to the fields an Assistant
/// needs to decide between retry, re-route, and escalation.
fn summon_failure_from_response(response: &Value) -> Value {
    let error = &response["error"];
    let field = |key: &str| error[key].as_str().and_then(diagnostic_summary);
    json!({
        "code":field("code").unwrap_or("specialist_turn_failed"),
        "name":field("component").or_else(||field("name")),
        "stage":error["stage"].as_str().and_then(|v|scope_summary(&json!(v))),
        "message":field("message").unwrap_or("The specialist could not complete the turn."),
        "rootCause":field("rootCause"),
        "recovery":field("recovery"),
        "turnStatus":response["turnStatus"].as_str().and_then(diagnostic_summary),
        "statusCode":response["statusCode"].as_i64(),
        "retryAfterMs":error["retryAfterMs"].as_u64(),
        "isRetryable":error["isRetryable"].as_bool().or_else(||error["retryable"].as_bool()),
    })
}

fn optional_str<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(super) fn execute_room_telos(
    store: &ConversationStore,
    action: &str,
    object: &Map<String, Value>,
) -> Result<Value> {
    use lico_conversation::governance::{
        AdvanceEpochRequest, ConditionInput, CreateTriadRequest, EvidenceRef, PatchWorkingRequest,
        RecordEvidenceRequest, RewindRequest, TelosTrajectoryObservationSource,
    };
    use std::collections::BTreeMap;

    let conversation_id = required_str(object, "conversationId")?;
    let _ = store.get(conversation_id)?;
    let gov = store.governance()?;
    let telos_id = optional_str(object, "telosId").unwrap_or(conversation_id);

    let parse_conditions = |raw: Option<&Value>| -> Result<Vec<ConditionInput>> {
        let items = raw
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("invalid_request"))?;
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let obj = item.as_object().ok_or_else(|| anyhow!("invalid_request"))?;
            let cid = obj
                .get("conditionId")
                .or_else(|| obj.get("condition_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("invalid_request"))?;
            let desc = obj
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("invalid_request"))?;
            out.push(ConditionInput {
                condition_id: cid.to_owned(),
                description: desc.to_owned(),
            });
        }
        Ok(out)
    };

    match action {
        "conversation.room.telos.init" => {
            let invariants = match object.get("invariants") {
                Some(v) => serde_json::from_value::<Vec<String>>(v.clone())
                    .map_err(|_| anyhow!("invalid_request"))?,
                None => Vec::new(),
            };
            let triad = gov.create_triad(CreateTriadRequest {
                telos_id: telos_id.to_owned(),
                origin_summary: required_str(object, "originSummary")?.to_owned(),
                baseline_ref: optional_str(object, "baselineRef").map(str::to_owned),
                invariants,
                objective: required_str(object, "objective")?.to_owned(),
                conditions: parse_conditions(object.get("conditions"))?,
                initial_focus: optional_str(object, "initialFocus").map(str::to_owned),
                max_working_slots: object
                    .get("maxWorkingSlots")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize),
            })?;
            Ok(json!({ "ok": true, "triad": triad }))
        }
        "conversation.room.telos.read" => {
            let triad = gov.get_triad(telos_id)?;
            let anchor = gov.export_anchor(telos_id)?;
            Ok(json!({
                "ok": true,
                "conversationId": conversation_id,
                "telosId": telos_id,
                "triad": triad,
                "anchor": anchor,
            }))
        }
        "conversation.room.telos.patch" => {
            let mut put_slots = BTreeMap::new();
            if let Some(map) = object.get("putSlots").and_then(Value::as_object) {
                for (k, v) in map {
                    let text = v.as_str().ok_or_else(|| anyhow!("invalid_request"))?;
                    put_slots.insert(k.clone(), text.to_owned());
                }
            }
            let drop_slots = match object.get("dropSlots") {
                Some(v) => serde_json::from_value::<Vec<String>>(v.clone())
                    .map_err(|_| anyhow!("invalid_request"))?,
                None => Vec::new(),
            };
            let set_blocker = if object.get("clearBlocker") == Some(&Value::Bool(true)) {
                Some(None)
            } else {
                optional_str(object, "blocker").map(|b| Some(b.to_owned()))
            };
            let triad = gov.patch_working(PatchWorkingRequest {
                telos_id: telos_id.to_owned(),
                focus: optional_str(object, "focus").map(str::to_owned),
                set_blocker,
                put_slots,
                drop_slots,
            })?;
            Ok(json!({ "ok": true, "triad": triad }))
        }
        "conversation.room.telos.evidence" => {
            let condition_id = required_str(object, "conditionId")?;
            let mut verification = None;
            let (evidence_ref, evidence_digest) =
                if let Some(cmd) = optional_str(object, "verifyCommand") {
                    let head = required_str(object, "headSha")?;
                    let res = optional_str(object, "verifyResult").unwrap_or("pass");
                    let out =
                        gov.record_verification(telos_id, cmd, head, res, Some(conversation_id))?;
                    let art = out
                        .artifact
                        .clone()
                        .ok_or_else(|| anyhow!("aor_close_refused:verify_evidence_unbound"))?;
                    let sha = out.sha256.clone();
                    verification = Some(out);
                    (art, sha)
                } else {
                    (
                        required_str(object, "evidenceRef")?.to_owned(),
                        optional_str(object, "evidenceDigest").map(str::to_owned),
                    )
                };
            let triad = gov.record_evidence(RecordEvidenceRequest {
                telos_id: telos_id.to_owned(),
                condition_id: condition_id.to_owned(),
                evidence_ref,
                evidence_digest,
            })?;
            Ok(json!({
                "ok": true,
                "triad": triad,
                "verification": verification,
            }))
        }
        "conversation.room.telos.rewind" => {
            let triad = gov.rewind_to_origin(RewindRequest {
                telos_id: telos_id.to_owned(),
                reason: required_str(object, "reason")?.to_owned(),
                clear_condition_evidence: object
                    .get("clearConditionEvidence")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })?;
            Ok(json!({ "ok": true, "triad": triad }))
        }
        "conversation.room.telos.advance" => {
            let new_invariants = match object.get("newInvariants") {
                Some(v) => Some(
                    serde_json::from_value::<Vec<String>>(v.clone())
                        .map_err(|_| anyhow!("invalid_request"))?,
                ),
                None => None,
            };
            let replace_conditions = match object.get("replaceConditions") {
                Some(v) => Some(parse_conditions(Some(v))?),
                None => None,
            };
            let carry_slot_keys = match object.get("carrySlotKeys") {
                Some(v) => serde_json::from_value::<Vec<String>>(v.clone())
                    .map_err(|_| anyhow!("invalid_request"))?,
                None => Vec::new(),
            };
            let triad = gov.advance_epoch(AdvanceEpochRequest {
                telos_id: telos_id.to_owned(),
                new_origin_summary: required_str(object, "newOriginSummary")?.to_owned(),
                new_baseline_ref: optional_str(object, "newBaselineRef").map(str::to_owned),
                new_invariants,
                updated_objective: optional_str(object, "updatedObjective").map(str::to_owned),
                replace_conditions,
                carry_slot_keys,
            })?;
            Ok(json!({ "ok": true, "triad": triad }))
        }
        "conversation.room.telos.close" => {
            let explicit_ev = optional_str(object, "verifyArtifact").map(|art| {
                EvidenceRef::new(
                    art.to_owned(),
                    optional_str(object, "verifySha256").map(str::to_owned),
                )
            });
            let head_sha = optional_str(object, "headSha");
            let regressed = object
                .get("baselineRegressed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let triad = gov.try_close_governed_triad(
                telos_id,
                explicit_ev.as_ref(),
                head_sha,
                regressed,
                Some(conversation_id),
            )?;
            Ok(json!({ "ok": true, "triad": triad }))
        }
        "conversation.room.telos.project" => {
            let trace_id = optional_str(object, "traceId").or(Some(conversation_id));
            let limit = object
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(64);
            let projection = gov.project_telos_trajectory(telos_id, trace_id, limit)?;
            Ok(json!({
                "ok": true,
                "conversationId": conversation_id,
                "telosId": telos_id,
                "projection": projection,
            }))
        }
        _ => Err(anyhow!("unsupported_action")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn specialist_policy_keeps_interactive_requests_explicit_and_zero_unbounded() {
        let policy = |agent: &str, object: Value| {
            let mut params = json!({});
            apply_turn_policy(&mut params, agent, object.as_object().unwrap(), false);
            params
        };
        assert_eq!(
            policy("codex", json!({})),
            json!({"allowAll":true,"approvalScope":"turn","approvalPolicy":"never","sandbox":"workspace-write","timeoutMs":600000})
        );
        for mode in ["ask", "plan", "normal"] {
            let request = policy("devin", json!({"permissionMode":mode,"timeoutMs":0}));
            assert_eq!(
                request,
                json!({"permissionMode":"normal","timeoutMs":0,"timeoutUnbounded":true})
            );
        }
        for mode in ["auto", "autonomous", "bypass", "workspace-write"] {
            let request = policy("devin", json!({"permissionMode":mode}));
            assert_eq!(request["allowAll"], true);
            assert_eq!(
                request["permissionMode"],
                if mode == "workspace-write" {
                    "accept-edits"
                } else {
                    "autonomous"
                }
            );
            let codex = policy("codex", json!({"permissionMode":mode}));
            assert_eq!(
                codex["sandbox"],
                if mode == "bypass" {
                    "danger-full-access"
                } else {
                    "workspace-write"
                }
            );
            assert_eq!(codex["approvalPolicy"], "never");
        }
        for mode in ["normal", "ask"] {
            assert!(
                policy("codex", json!({"permissionMode":mode}))
                    .get("approvalPolicy")
                    .is_none()
            );
        }
        for mode in ["smart", "dangerous", "accept-edits"] {
            let request = policy("devin", json!({"permissionMode":mode}));
            assert_eq!(request["permissionMode"], mode);
            assert_eq!(request["approvalScope"], "turn");
        }
    }

    #[test]
    fn provider_diagnostics_drop_unstructured_details_without_hiding_retry_advice() {
        let outcome = json!({"statusCode":429,"error":{"code":"rate_limited","component":"RateLimit",
            "message":"Too many requests. Extra provider details","retryAfterMs":250,"retryable":true,
            "recovery":{"private":"not allowed"},"context":"not allowed"}});
        let failure = summon_failure_from_response(&outcome);
        assert_eq!(failure["name"], "RateLimit");
        assert_eq!(failure["message"], "Too many requests.");
        assert_eq!(failure["retryAfterMs"], 250);
        assert_eq!(failure["isRetryable"], true);
        assert_eq!(failure["statusCode"], 429);
        assert!(!failure.to_string().contains("not allowed"));
        for text in [
            "hidden/metadata",
            "request ID omitted",
            "credential material",
            "key=value",
        ] {
            assert_eq!(diagnostic_summary(text), None);
        }
    }

    #[test]
    fn fresh_specialists_rotate_only_successful_bindings_and_read_only_never_resumes() {
        let store = ConversationStore::open_in_memory().unwrap();
        let conversation = store
            .create_conversation(
                "Room",
                Principal {
                    id: "human:owner".into(),
                    kind: PrincipalKind::Human,
                    display_name: "Owner".into(),
                    agent_id: None,
                    created_at_unix_ms: 0,
                },
            )
            .unwrap();
        let mut args =
            json!({"conversationId":conversation.id,"agentId":"devin","prompt":"Review"});
        let first = summon_with(&store, args.as_object().unwrap(), |params| {
            assert_eq!(params["permissionMode"], "autonomous");
            assert_eq!(params["allowAll"], true);
            Ok(json!({"ok":true,"sessionId":"session-one","output":"first"}))
        })
        .unwrap();
        args["freshSession"] = json!(true);
        for ok in [false, true] {
            summon_with(&store, args.as_object().unwrap(), |params| {
                assert!(params.get("sessionId").is_none());
                Ok(json!({"ok":ok,"sessionId":"session-two","output":"second"}))
            })
            .unwrap();
            let binding = store
                .private_runtime_binding(&conversation.id, first["membershipId"].as_str().unwrap())
                .unwrap()
                .unwrap();
            assert_eq!(
                binding.runtime_session_id,
                if ok { "session-two" } else { "session-one" }
            );
        }
        args["freshSession"] = json!(false);
        args["readOnly"] = json!(true);
        for agent in ["devin", "opencode", "codex"] {
            args["agentId"] = json!(agent);
            let result = summon_with(&store, args.as_object().unwrap(), |params| {
                assert!(params.get("sessionId").is_none());
                if agent == "codex" {
                    assert_eq!(params["sandbox"], "read-only");
                    assert_eq!(params["text"], "Review");
                } else {
                    assert_eq!(params["text"], format!("{READ_ONLY_BOUNDARY}\n\nReview"));
                }
                Ok(json!({"ok":true,"sessionId":"read-only","output":"inspection"}))
            })
            .unwrap();
            let expected = if agent == "codex" {
                "native"
            } else {
                "advisory"
            };
            assert_eq!(result["readOnlyMode"], expected);
            let event = store
                .event(&conversation.id, result["eventId"].as_str().unwrap())
                .unwrap()
                .unwrap();
            let meta: Value = serde_json::from_str(&event.parts[0].content).unwrap();
            assert_eq!(meta["readOnlyMode"], expected);
        }
        args["agentId"] = json!("devin");
        args["readOnly"] = json!(false);
        summon_with(&store, args.as_object().unwrap(), |params| {
            assert_eq!(params["sessionId"], "session-two");
            Ok(json!({"ok":true,"output":"resumed"}))
        })
        .unwrap();
    }

    #[test]
    fn blackboard_precedes_selected_context_for_every_summon_and_never_becomes_chat_text() {
        let store = ConversationStore::open_in_memory().unwrap();
        let room = store.ensure_default_local_group().unwrap();
        let (source, _) = store
            .post_message_with_mentions(&room.id, None, "source", None, &[])
            .unwrap();
        store
            .write_room_blackboard(&room.id, "shared facts", Some(0), None)
            .unwrap();
        let block =
            "[Room Shared Blackboard — revision 1]\nshared facts\n[End Room Shared Blackboard]\n\n";
        for posture in ["speech", "backstage", "workcard"] {
            for ids in [vec![], vec![source.id.clone()]] {
                let args = json!({"conversationId":room.id,"agentId":"pi","prompt":"instruction","sourceEventIds":ids,"posture":posture});
                summon_with(&store, args.as_object().unwrap(), |params| {
                    let prompt = params["text"].as_str().unwrap();
                    assert!(prompt.starts_with(block));
                    assert_eq!(
                        prompt.contains("Original Referenced Events"),
                        !ids.is_empty()
                    );
                    assert!(prompt.ends_with("instruction"));
                    Ok(json!({"ok":true,"output":"done"}))
                })
                .unwrap();
            }
        }
        let events = store.page_events(&room.id, None, 50).unwrap().events;
        assert!(
            !serde_json::to_string(&events)
                .unwrap()
                .contains("shared facts")
        );
        store
            .write_room_blackboard(&room.id, "   ", Some(1), None)
            .unwrap();
        assert_eq!(
            assemble_context_packet(&store, &room.id, &[], "plain").unwrap(),
            "plain"
        );
    }

    #[test]
    fn context_uses_only_selected_text_parts_in_requested_order() {
        let store = ConversationStore::open_in_memory().unwrap();
        let create = |title| {
            store
                .create_conversation(
                    title,
                    Principal {
                        id: "human:local".into(),
                        kind: PrincipalKind::Human,
                        display_name: "Owner".into(),
                        agent_id: None,
                        created_at_unix_ms: 0,
                    },
                )
                .unwrap()
                .id
        };
        let room = create("Room");
        let other = create("Other");
        let post = |parts: &[NewEventPart]| {
            store
                .append_event(&room, None, EventKind::Message, parts, None, None, true)
                .unwrap()
                .id
        };
        let first = post(&[
            part(EventPartKind::Text, "first".into()),
            part(EventPartKind::Metadata, "private".into()),
            part(EventPartKind::Text, "second".into()),
        ]);
        post(&[part(EventPartKind::Text, "not requested".into())]);
        let last = post(&[part(EventPartKind::Text, "last".into())]);
        let packet =
            assemble_context_packet(&store, &room, &[last.clone(), first.clone()], "review")
                .unwrap();
        assert_eq!(
            packet,
            format!(
                "[Room Context Packet — Original Referenced Events]\n--- Event {last} ---\nlast\n--- Event {first} ---\nfirst\nsecond\n--- End Room Context Packet ---\n\nreview"
            )
        );
        assert!(assemble_context_packet(&store, &other, &[first], "review").is_err());
    }

    #[test]
    fn specialist_permission_and_blocked_conditions_go_to_the_assistant() {
        let permission=specialist_escalation("codex",&json!({"error":{
            "code":"native_prompt","message":"Please allow this edit.","userInteractionRequired":true,
            "requestMethod":"edit", "sessionId":"private"
        }})).unwrap();
        assert_eq!(
            permission,
            json!({"kind":"permission","specialist":"codex","reason":"Please allow this edit.","requestedScope":"edit"})
        );
        let report = json!({"escalation":{"kind":"blocked","reason":"Needs a decision","requestedScope":["src"]}});
        assert_eq!(
            specialist_escalation("pi", &json!({"output":report.to_string()})).unwrap(),
            json!({"kind":"blocked","specialist":"pi","reason":"Needs a decision","requestedScope":["src"]})
        );
        assert!(specialist_escalation("codex", &json!({"output":"A normal reply"})).is_none());
    }

    #[test]
    fn model_cost_is_advisory_even_for_astra() {
        assert_eq!(classify_model_tier("opencode", "flash"), "scout");
        assert_eq!(classify_model_tier("codex", "GPT-6.3-ASTRA"), "heavy");
        assert_eq!(
            roster_models("codex", Some(&json!({"models":["astra"]})))[0]["sandboxOptional"],
            true
        );
    }
}
