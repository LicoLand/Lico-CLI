//! One admitted operator throughout planning, evaluation and recovery. The
//! lifecycle port is for an operator-aware AHE, not an alternate installer.

use crate::OperatorError;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Evidence {
    Supported,
    Unsupported,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookDescriptor {
    pub provider: String,
    pub revision: String,
    pub private_overlay: Evidence,
    pub descendant_events: Evidence,
    pub tool_approval: Evidence,
    pub stop_veto: Evidence,
    pub observation: Evidence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookRequest {
    ToolApproval,
    StopVeto,
    Observe,
}

pub struct PrismHookInput {
    pub room_digest: [u8; 32],
    pub run_id: [u8; 16],
    pub callback_handle: u64,
    pub requests: Vec<HookRequest>,
}

pub struct HookEventData {
    pub verified_run: Option<[u8; 16]>,
    pub event: HookRequest,
    pub payload: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookReply {
    AllowOnce,
    Deny,
    NoOp,
}

pub trait HookOps: Send + Sync {
    fn descriptor(&self) -> &HookDescriptor;
    fn lower(&self, input: &PrismHookInput) -> Result<Vec<u8>, OperatorError>;
    fn normalize(&self, input: &[u8]) -> Result<HookEventData, OperatorError>;
    fn encode(&self, reply: HookReply) -> Result<Vec<u8>, OperatorError>;
}

#[derive(Clone, PartialEq, Eq)]
pub struct CleanupIntent {
    pub descriptor: HookDescriptor,
    pub bundle: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct CleanupReport {
    pub conflicts: usize,
    pub ledger_removed: bool,
    pub all_targets_restored: bool,
}

pub trait HookLifecycle: Send + Sync {
    /// Require evidence for every requested control, including actual launch
    /// overlay consumption, before lowering through this operator.
    fn plan_with(
        &self,
        ops: &dyn HookOps,
        input: &PrismHookInput,
    ) -> Result<Vec<u8>, OperatorError>;
    fn install_with(
        &self,
        ops: &dyn HookOps,
        root: &Path,
        intent: &CleanupIntent,
        plan: &[u8],
    ) -> Result<(), OperatorError>;
    fn evaluate(
        &self,
        ops: &dyn HookOps,
        event: &HookEventData,
    ) -> Result<HookReply, OperatorError>;
    fn uninstall_with(
        &self,
        ops: &dyn HookOps,
        root: &Path,
        intent: &CleanupIntent,
    ) -> Result<CleanupReport, OperatorError>;
}

#[derive(Clone, Copy)]
pub struct HookHost<'a> {
    pub ops: &'a dyn HookOps,
    pub lifecycle: &'a dyn HookLifecycle,
}

const TOOL_APPROVAL_EVENTS: &[a4aa::hooks::HookEvent] = &[
    a4aa::hooks::HookEvent::PermissionRequest,
    a4aa::hooks::HookEvent::PreToolUse,
];
const STOP_VETO_EVENTS: &[a4aa::hooks::HookEvent] = &[a4aa::hooks::HookEvent::Stop];
const OBSERVE_EVENTS: &[a4aa::hooks::HookEvent] = &[
    a4aa::hooks::HookEvent::SessionEnd,
    a4aa::hooks::HookEvent::Idle,
    a4aa::hooks::HookEvent::PostToolUse,
    a4aa::hooks::HookEvent::Notification,
    a4aa::hooks::HookEvent::PostAgentResponse,
];
const HOOK_TIMEOUT_SECS: u64 = 10;
const MAX_CALLBACK_PAYLOAD_BYTES: usize = 256 * 1024;
const HOST_DECISION_FIELD: &str = "prismHostDecision";

thread_local! {
    static NORMALIZED_EVENT: std::cell::RefCell<Option<(&'static str, a4aa::hooks::HookEvent)>> =
        const { std::cell::RefCell::new(None) };
}

fn enforce_evidence(
    upstream: &'static dyn a4aa::hooks::HookOps,
    event: a4aa::hooks::HookEvent,
) -> Evidence {
    if upstream.support(event, a4aa::hooks::HookIntent::Enforce)
        == a4aa::hooks::Support::Unsupported
    {
        return Evidence::Unsupported;
    }
    let blocked = a4aa::hooks::runtime::Response {
        decision: a4aa::hooks::runtime::Decision::Block,
        ..Default::default()
    };
    match upstream.encode(event.into(), &blocked) {
        Ok(contract) if upstream.establishes_decision(event, &contract) => Evidence::Supported,
        _ => Evidence::Unknown,
    }
}

fn probe_enforce(
    upstream: &'static dyn a4aa::hooks::HookOps,
    candidates: &[a4aa::hooks::HookEvent],
) -> (Evidence, Option<a4aa::hooks::HookEvent>) {
    let mut uncertain = false;
    for &event in candidates {
        match enforce_evidence(upstream, event) {
            Evidence::Supported => return (Evidence::Supported, Some(event)),
            Evidence::Unknown => uncertain = true,
            Evidence::Unsupported => {}
        }
    }
    if uncertain {
        (Evidence::Unknown, None)
    } else {
        (Evidence::Unsupported, None)
    }
}

fn probe_observe(
    upstream: &'static dyn a4aa::hooks::HookOps,
    candidates: &[a4aa::hooks::HookEvent],
) -> (Evidence, Vec<a4aa::hooks::HookEvent>) {
    let mut supported = Vec::new();
    let mut uncertain = false;
    for &event in candidates {
        if upstream.support(event, a4aa::hooks::HookIntent::Notify)
            == a4aa::hooks::Support::Unsupported
        {
            continue;
        }
        let quiet = a4aa::hooks::runtime::Response::default();
        if upstream.encode(event.into(), &quiet).is_ok() {
            supported.push(event);
        } else {
            uncertain = true;
        }
    }
    let evidence = if !supported.is_empty() {
        Evidence::Supported
    } else if uncertain {
        Evidence::Unknown
    } else {
        Evidence::Unsupported
    };
    (evidence, supported)
}

fn install_support_tag(support: a4aa::hooks::Support) -> &'static str {
    use a4aa::hooks::Support;
    match support {
        Support::Native => "n",
        Support::Adapted => "a",
        Support::Unsupported => "x",
    }
}

fn runtime_support_tag(support: a4aa::hooks::runtime::Support) -> &'static str {
    use a4aa::hooks::runtime::Support;
    match support {
        Support::Supported => "s",
        Support::Partial => "p",
        Support::Unsupported => "x",
        Support::Unknown => "u",
    }
}

fn operator_revision(upstream: &'static dyn a4aa::hooks::HookOps) -> String {
    use sha2::{Digest, Sha256};
    let descriptor = upstream.descriptor();
    let mut hasher = Sha256::new();
    hasher.update(b"licoup.prism.hook-operator.v1");
    hasher.update([0u8]);
    hasher.update(descriptor.id.as_bytes());
    hasher.update([0u8]);
    hasher.update(descriptor.config_path.as_bytes());
    hasher.update([0u8]);
    hasher.update(descriptor.native_note.as_bytes());
    hasher.update([0u8]);
    hasher.update(format!("{:?}", descriptor.native_status).as_bytes());
    hasher.update([0u8]);
    hasher.update(runtime_support_tag(descriptor.inheritance).as_bytes());
    for event in a4aa::hooks::HookEvent::ALL {
        hasher.update([0u8]);
        hasher.update(event.kebab_name().as_bytes());
        hasher.update([1u8]);
        hasher.update(upstream.native_key(*event).unwrap_or_default().as_bytes());
        for intent in [
            a4aa::hooks::HookIntent::Enforce,
            a4aa::hooks::HookIntent::Inject,
            a4aa::hooks::HookIntent::Rewrite,
            a4aa::hooks::HookIntent::Notify,
        ] {
            hasher.update(install_support_tag(upstream.support(*event, intent)).as_bytes());
        }
    }
    if let Some(caps) = upstream.capabilities() {
        hasher.update([0u8]);
        hasher.update(caps.family.as_bytes());
        for (event, support) in caps.events {
            hasher.update([0u8]);
            hasher.update(event.dsl_name().as_bytes());
            hasher.update(runtime_support_tag(*support).as_bytes());
        }
        for (kind, support) in caps.actions {
            hasher.update([0u8]);
            hasher.update(format!("{kind:?}").as_bytes());
            hasher.update(runtime_support_tag(*support).as_bytes());
        }
        for (event, support) in caps.verdict_events {
            hasher.update([0u8]);
            hasher.update(event.dsl_name().as_bytes());
            hasher.update(runtime_support_tag(*support).as_bytes());
        }
        for (event, support) in caps.context_events {
            hasher.update([0u8]);
            hasher.update(event.dsl_name().as_bytes());
            hasher.update(runtime_support_tag(*support).as_bytes());
        }
        for (event, name) in caps.event_names {
            hasher.update([0u8]);
            hasher.update(event.dsl_name().as_bytes());
            hasher.update([0u8]);
            hasher.update(name.as_bytes());
        }
        for field in caps.payload_fields {
            hasher.update([0u8]);
            hasher.update(field.as_bytes());
        }
        hasher.update(runtime_support_tag(caps.scope.tool).as_bytes());
        hasher.update(runtime_support_tag(caps.scope.args).as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

fn bridge_descriptor(upstream: &'static dyn a4aa::hooks::HookOps) -> HookDescriptor {
    let descriptor = upstream.descriptor();
    let (tool_approval, _) = probe_enforce(upstream, TOOL_APPROVAL_EVENTS);
    let (stop_veto, _) = probe_enforce(upstream, STOP_VETO_EVENTS);
    let (observation, _) = probe_observe(upstream, OBSERVE_EVENTS);
    let descendant_events = match descriptor.inheritance {
        a4aa::hooks::runtime::Support::Supported => Evidence::Supported,
        a4aa::hooks::runtime::Support::Unsupported => Evidence::Unsupported,
        a4aa::hooks::runtime::Support::Partial | a4aa::hooks::runtime::Support::Unknown => {
            Evidence::Unknown
        }
    };
    HookDescriptor {
        provider: descriptor.id.to_owned(),
        revision: operator_revision(upstream),
        // No upstream operator descriptor proves a private per-run overlay or
        // launch-side consumption of a host-supplied root, so claim neither.
        private_overlay: Evidence::Unknown,
        descendant_events,
        tool_approval,
        stop_veto,
        observation,
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().fold(
        String::with_capacity(bytes.len() * 2),
        |mut output, byte| {
            use std::fmt::Write;
            write!(output, "{byte:02x}").expect("string writer");
            output
        },
    )
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_run_hex(text: &str) -> Option<[u8; 16]> {
    let bytes = text.as_bytes();
    if bytes.len() != 32 {
        return None;
    }
    let mut run = [0_u8; 16];
    let (pairs, _) = bytes.as_chunks::<2>();
    for (index, [hi, lo]) in pairs.iter().enumerate() {
        run[index] = (hex_nibble(*hi)? << 4) | hex_nibble(*lo)?;
    }
    Some(run)
}

fn install_event_for_label(
    upstream: &'static dyn a4aa::hooks::HookOps,
    label: &str,
) -> Option<a4aa::hooks::HookEvent> {
    let caps = upstream.capabilities();
    a4aa::hooks::HookEvent::ALL.iter().copied().find(|&event| {
        let runtime: a4aa::hooks::runtime::HookEvent = event.into();
        upstream.native_key(event) == Some(label)
            || runtime.dsl_name() == label
            || runtime.pascal_name() == label
            || caps
                .as_ref()
                .is_some_and(|caps| caps.event_name(runtime) == label)
    })
}

fn request_for_event(event: a4aa::hooks::HookEvent) -> Option<HookRequest> {
    if TOOL_APPROVAL_EVENTS.contains(&event) {
        Some(HookRequest::ToolApproval)
    } else if STOP_VETO_EVENTS.contains(&event) {
        Some(HookRequest::StopVeto)
    } else if OBSERVE_EVENTS.contains(&event) {
        Some(HookRequest::Observe)
    } else {
        None
    }
}

fn request_for_wire(label: &str) -> Option<HookRequest> {
    match label {
        "tool-approval" => Some(HookRequest::ToolApproval),
        "stop-veto" => Some(HookRequest::StopVeto),
        "observe" => Some(HookRequest::Observe),
        _ => None,
    }
}

fn default_event_for(
    upstream: &'static dyn a4aa::hooks::HookOps,
    request: HookRequest,
) -> Option<a4aa::hooks::HookEvent> {
    match request {
        HookRequest::ToolApproval => probe_enforce(upstream, TOOL_APPROVAL_EVENTS).1,
        HookRequest::StopVeto => probe_enforce(upstream, STOP_VETO_EVENTS).1,
        HookRequest::Observe => probe_observe(upstream, OBSERVE_EVENTS).1.into_iter().next(),
    }
}

fn declared_event_label(value: &Value) -> Result<Option<&str>, OperatorError> {
    for key in ["hook_event_name", "hookEventName"] {
        match value.get(key) {
            Some(Value::String(label)) => return Ok(Some(label.as_str())),
            Some(Value::Null) | None => {}
            Some(_) => return Err(OperatorError::ScopeDenied),
        }
    }
    Ok(None)
}

fn command_binding(
    name: &str,
    event: a4aa::hooks::HookEvent,
    wire_event: &str,
    intent: a4aa::hooks::HookIntent,
    run_hex: &str,
) -> ahe::lifecycle::Binding {
    ahe::lifecycle::Binding {
        name: name.to_owned(),
        event,
        reaction: ahe::lifecycle::Reaction::Command {
            command: format!(
                "licoup prism hook --stdin-json true --json --event {wire_event} --run-id {run_hex}"
            ),
        },
        guard: ahe::lifecycle::Guard::Every,
        condition: None,
        matcher: None,
        timeout: Some(HOOK_TIMEOUT_SECS),
        intent: Some(intent),
    }
}

fn lower_plan(
    upstream: &'static dyn a4aa::hooks::HookOps,
    input: &PrismHookInput,
) -> Result<Vec<u8>, OperatorError> {
    if input.requests.is_empty() {
        return Err(OperatorError::Unavailable);
    }
    let room = hex_encode(&input.room_digest);
    let run = hex_encode(&input.run_id);
    let bundle = format!("prism-{room}-{run}");
    let mut bindings = Vec::new();
    let mut handled: Vec<HookRequest> = Vec::new();
    for request in &input.requests {
        if handled.contains(request) {
            continue;
        }
        handled.push(*request);
        match request {
            HookRequest::ToolApproval => {
                let (_, event) = probe_enforce(upstream, TOOL_APPROVAL_EVENTS);
                let event = event.ok_or(OperatorError::Unavailable)?;
                bindings.push(command_binding(
                    "tool-approval",
                    event,
                    "tool-approval",
                    a4aa::hooks::HookIntent::Enforce,
                    &run,
                ));
            }
            HookRequest::StopVeto => {
                let (_, event) = probe_enforce(upstream, STOP_VETO_EVENTS);
                let event = event.ok_or(OperatorError::Unavailable)?;
                bindings.push(command_binding(
                    "stop-veto",
                    event,
                    "stop-veto",
                    a4aa::hooks::HookIntent::Enforce,
                    &run,
                ));
            }
            HookRequest::Observe => {
                let (_, events) = probe_observe(upstream, OBSERVE_EVENTS);
                if events.is_empty() {
                    return Err(OperatorError::Unavailable);
                }
                for event in events {
                    bindings.push(command_binding(
                        &format!("observe-{}", event.kebab_name()),
                        event,
                        "observe",
                        a4aa::hooks::HookIntent::Notify,
                        &run,
                    ));
                }
            }
        }
    }
    let plan = serde_json::json!({
        "bundle": bundle,
        "provider": upstream.descriptor().id,
        "callbackHandle": input.callback_handle,
        "bindings": bindings,
    });
    serde_json::to_vec(&plan).map_err(|_| OperatorError::Unavailable)
}

fn normalize_event(
    upstream: &'static dyn a4aa::hooks::HookOps,
    input: &[u8],
) -> Result<HookEventData, OperatorError> {
    NORMALIZED_EVENT.with(|slot| slot.replace(None));
    if input.is_empty() || input.len() > MAX_CALLBACK_PAYLOAD_BYTES {
        return Err(OperatorError::ScopeDenied);
    }
    let value: Value = serde_json::from_slice(input).map_err(|_| OperatorError::ScopeDenied)?;
    let object = value.as_object().ok_or(OperatorError::ScopeDenied)?;
    let envelope = object.contains_key("payload");
    let native_payload = if envelope {
        object
            .get("payload")
            .filter(|payload| payload.is_object())
            .cloned()
            .ok_or(OperatorError::ScopeDenied)?
    } else {
        value.clone()
    };
    let explicit_request = ["prismEvent", "hookEvent", "event"]
        .iter()
        .filter_map(|key| object.get(*key).and_then(Value::as_str))
        .find_map(request_for_wire);
    let fallback_label = match object.get("event") {
        Some(Value::String(label)) if request_for_wire(label).is_none() => Some(label.as_str()),
        Some(Value::String(_)) | Some(Value::Null) | None => None,
        Some(_) => return Err(OperatorError::ScopeDenied),
    };
    let native_label = declared_event_label(&native_payload)?;
    let meta_label = if native_label.is_none() {
        declared_event_label(&value)?
    } else {
        None
    };
    let label = native_label.or(meta_label).or(fallback_label);
    let (request, install_event) = match (explicit_request, label) {
        (Some(explicit), Some(label)) => {
            let event =
                install_event_for_label(upstream, label).ok_or(OperatorError::ScopeDenied)?;
            let inferred = request_for_event(event).ok_or(OperatorError::ScopeDenied)?;
            if inferred != explicit {
                return Err(OperatorError::ScopeDenied);
            }
            (explicit, event)
        }
        (Some(explicit), None) => {
            let event = default_event_for(upstream, explicit).ok_or(OperatorError::Unavailable)?;
            (explicit, event)
        }
        (None, Some(label)) => {
            let event =
                install_event_for_label(upstream, label).ok_or(OperatorError::ScopeDenied)?;
            let request = request_for_event(event).ok_or(OperatorError::ScopeDenied)?;
            (request, event)
        }
        (None, None) => return Err(OperatorError::ScopeDenied),
    };
    let host_decision = if envelope {
        match object.get("decision") {
            Some(Value::String(decision))
                if matches!(decision.as_str(), "allow-once" | "deny" | "noop") =>
            {
                Some(decision.clone())
            }
            Some(Value::String(_)) | Some(Value::Null) | None => None,
            Some(_) => return Err(OperatorError::ScopeDenied),
        }
    } else {
        None
    };
    let run_value = ["runId", "run_id"]
        .iter()
        .find_map(|key| object.get(*key))
        .or_else(|| {
            ["runId", "run_id"]
                .iter()
                .find_map(|key| native_payload.get(*key))
        });
    let verified_run = run_value.and_then(Value::as_str).and_then(decode_run_hex);
    let mut normalized = upstream
        .normalize(install_event, &native_payload)
        .map_err(|_| OperatorError::ScopeDenied)?;
    let normalized_object = normalized
        .as_object_mut()
        .ok_or(OperatorError::ScopeDenied)?;
    normalized_object.remove(HOST_DECISION_FIELD);
    if let Some(decision) = host_decision {
        normalized_object.insert(HOST_DECISION_FIELD.to_owned(), Value::String(decision));
    }
    NORMALIZED_EVENT.with(|slot| {
        slot.replace(Some((upstream.descriptor().id, install_event)));
    });
    Ok(HookEventData {
        verified_run,
        event: request,
        payload: normalized,
    })
}

fn encode_reply(
    upstream: &'static dyn a4aa::hooks::HookOps,
    reply: HookReply,
) -> Result<Vec<u8>, OperatorError> {
    // The port signature carries no event, while upstream encoding is
    // event-specific; normalize records the event for the synchronous fire
    // path and encode fails closed without it.
    let (provider, event) = NORMALIZED_EVENT
        .with(|slot| slot.replace(None))
        .ok_or(OperatorError::Unavailable)?;
    if provider != upstream.descriptor().id {
        return Err(OperatorError::Unavailable);
    }
    let response = a4aa::hooks::runtime::Response {
        decision: match reply {
            HookReply::AllowOnce => a4aa::hooks::runtime::Decision::Approve,
            HookReply::Deny => a4aa::hooks::runtime::Decision::Block,
            HookReply::NoOp => a4aa::hooks::runtime::Decision::None,
        },
        ..Default::default()
    };
    let contract = upstream
        .encode(event.into(), &response)
        .map_err(|_| OperatorError::Unavailable)?;
    match reply {
        HookReply::Deny if !upstream.denies(event, &contract) => {
            return Err(OperatorError::Unavailable);
        }
        HookReply::AllowOnce if !upstream.establishes_decision(event, &contract) => {
            return Err(OperatorError::Unavailable);
        }
        _ => {}
    }
    serde_json::to_vec(&contract).map_err(|_| OperatorError::Unavailable)
}

fn evaluate_event(event: &HookEventData) -> Result<HookReply, OperatorError> {
    match event.event {
        HookRequest::Observe => Ok(HookReply::NoOp),
        HookRequest::ToolApproval | HookRequest::StopVeto => {
            let decision = event
                .payload
                .get(HOST_DECISION_FIELD)
                .and_then(Value::as_str);
            Ok(match decision {
                Some("allow-once") => HookReply::AllowOnce,
                Some("noop") => HookReply::NoOp,
                Some("deny") | None => HookReply::Deny,
                Some(_) => HookReply::Deny,
            })
        }
    }
}

struct BridgeOperator {
    upstream: &'static dyn a4aa::hooks::HookOps,
    descriptor: HookDescriptor,
}

impl HookOps for BridgeOperator {
    fn descriptor(&self) -> &HookDescriptor {
        &self.descriptor
    }

    fn lower(&self, input: &PrismHookInput) -> Result<Vec<u8>, OperatorError> {
        lower_plan(self.upstream, input)
    }

    fn normalize(&self, input: &[u8]) -> Result<HookEventData, OperatorError> {
        normalize_event(self.upstream, input)
    }

    fn encode(&self, reply: HookReply) -> Result<Vec<u8>, OperatorError> {
        encode_reply(self.upstream, reply)
    }
}

impl HookLifecycle for BridgeOperator {
    fn plan_with(
        &self,
        ops: &dyn HookOps,
        input: &PrismHookInput,
    ) -> Result<Vec<u8>, OperatorError> {
        if ops.descriptor() != &self.descriptor {
            return Err(OperatorError::RevisionMismatch);
        }
        if input.requests.is_empty() {
            return Err(OperatorError::Unavailable);
        }
        for request in &input.requests {
            let evidence = match request {
                HookRequest::ToolApproval => self.descriptor.tool_approval,
                HookRequest::StopVeto => self.descriptor.stop_veto,
                HookRequest::Observe => self.descriptor.observation,
            };
            if evidence != Evidence::Supported {
                return Err(OperatorError::Unavailable);
            }
        }
        ops.lower(input)
    }

    fn install_with(
        &self,
        ops: &dyn HookOps,
        root: &Path,
        intent: &CleanupIntent,
        plan: &[u8],
    ) -> Result<(), OperatorError> {
        if ops.descriptor() != &intent.descriptor || self.descriptor != intent.descriptor {
            return Err(OperatorError::RevisionMismatch);
        }
        let plan_value: Value =
            serde_json::from_slice(plan).map_err(|_| OperatorError::Unavailable)?;
        if plan_value.get("bundle").and_then(Value::as_str) != Some(intent.bundle.as_str()) {
            return Err(OperatorError::ScopeDenied);
        }
        if plan_value.get("provider").and_then(Value::as_str)
            != Some(self.descriptor.provider.as_str())
        {
            return Err(OperatorError::RevisionMismatch);
        }
        let bindings: Vec<ahe::lifecycle::Binding> = serde_json::from_value(
            plan_value
                .get("bindings")
                .cloned()
                .ok_or(OperatorError::Unavailable)?,
        )
        .map_err(|_| OperatorError::Unavailable)?;
        let state_dir = root
            .join(".ahe")
            .join("prism-state")
            .join(&intent.bundle)
            .to_string_lossy()
            .into_owned();
        let bundle =
            ahe::lifecycle::bundle_with(self.upstream, &intent.bundle, &bindings, &state_dir)
                .map_err(|_| OperatorError::Unavailable)?;
        let operators: [&dyn a4aa::hooks::HookOps; 1] = [self.upstream];
        ahe::install::install_bundle_with(root, &bundle, &operators)
            .map(|_| ())
            .map_err(|_| OperatorError::Unavailable)
    }

    fn evaluate(
        &self,
        ops: &dyn HookOps,
        event: &HookEventData,
    ) -> Result<HookReply, OperatorError> {
        if ops.descriptor() != &self.descriptor {
            return Err(OperatorError::RevisionMismatch);
        }
        evaluate_event(event)
    }

    fn uninstall_with(
        &self,
        ops: &dyn HookOps,
        root: &Path,
        intent: &CleanupIntent,
    ) -> Result<CleanupReport, OperatorError> {
        if ops.descriptor() != &intent.descriptor || self.descriptor != intent.descriptor {
            return Err(OperatorError::RevisionMismatch);
        }
        let operators: [&dyn a4aa::hooks::HookOps; 1] = [self.upstream];
        let report = ahe::install::uninstall_bundle_with(root, &intent.bundle, &operators)
            .map_err(|error| match error {
                ahe::install::UninstallError::InvalidName { .. } => OperatorError::ScopeDenied,
                _ => OperatorError::CleanupPending,
            })?;
        let conflicts = report.conflicts.len();
        let untouched = conflicts == 0
            && report.restored.is_empty()
            && report.removed.is_empty()
            && report.rewritten.is_empty()
            && report.unchanged.is_empty();
        Ok(CleanupReport {
            conflicts,
            ledger_removed: report.ledger_removed || untouched,
            all_targets_restored: conflicts == 0,
        })
    }
}

fn host_table() -> &'static HashMap<&'static str, HookHost<'static>> {
    static TABLE: OnceLock<HashMap<&'static str, HookHost<'static>>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = HashMap::new();
        for upstream in a4aa::hooks::operators() {
            let provider = upstream.descriptor().id;
            let operator: &'static BridgeOperator = Box::leak(Box::new(BridgeOperator {
                upstream,
                descriptor: bridge_descriptor(upstream),
            }));
            let ops: &'static dyn HookOps = operator;
            let lifecycle: &'static dyn HookLifecycle = operator;
            table.insert(provider, HookHost { ops, lifecycle });
        }
        table
    })
}

pub fn hooks_for(agent_id: &str) -> Option<HookHost<'static>> {
    let card = crate::card_for(agent_id)?;
    let harness = a4aa::hooks::operator(card.id)?;
    host_table().get(harness.descriptor().id).copied()
}

pub struct HookPlan<'a> {
    host: HookHost<'a>,
    intent: CleanupIntent,
    run_id: [u8; 16],
    requests: Vec<HookRequest>,
    lowered: Vec<u8>,
}

pub fn plan_hooks<'a>(
    host: HookHost<'a>,
    input: &PrismHookInput,
) -> Result<HookPlan<'a>, OperatorError> {
    let descriptor = host.ops.descriptor().clone();
    if descriptor.provider.trim().is_empty()
        || descriptor.revision.trim().is_empty()
        || descriptor.private_overlay != Evidence::Supported
        || input.requests.is_empty()
    {
        return Err(OperatorError::Unavailable);
    }
    let lowered = host.lifecycle.plan_with(host.ops, input)?;
    let hex = |bytes: &[u8]| {
        bytes.iter().fold(String::new(), |mut result, byte| {
            use std::fmt::Write;
            write!(result, "{byte:02x}").expect("string writer");
            result
        })
    };
    let bundle = format!("prism-{}-{}", hex(&input.room_digest), hex(&input.run_id));
    Ok(HookPlan {
        host,
        intent: CleanupIntent { descriptor, bundle },
        run_id: input.run_id,
        requests: input.requests.clone(),
        lowered,
    })
}

pub struct PrismHookLease<'a> {
    plan: HookPlan<'a>,
    root: &'a Path,
    closed: bool,
}

fn check(host: HookHost<'_>, intent: &CleanupIntent) -> Result<(), OperatorError> {
    if host.ops.descriptor() != &intent.descriptor {
        return Err(OperatorError::RevisionMismatch);
    }
    let Some((room, run)) = intent
        .bundle
        .strip_prefix("prism-")
        .and_then(|s| s.split_once('-'))
    else {
        return Err(OperatorError::ScopeDenied);
    };
    if room.len() != 64
        || run.len() != 32
        || !room
            .bytes()
            .chain(run.bytes())
            .all(|c| c.is_ascii_hexdigit())
    {
        return Err(OperatorError::ScopeDenied);
    }
    Ok(())
}

pub fn mount<'a>(
    root: &'a Path,
    plan: HookPlan<'a>,
    persist: impl FnOnce(&CleanupIntent) -> Result<(), OperatorError>,
) -> Result<PrismHookLease<'a>, OperatorError> {
    check(plan.host, &plan.intent)?;
    persist(&plan.intent)?;
    plan.host
        .lifecycle
        .install_with(plan.host.ops, root, &plan.intent, &plan.lowered)?;
    Ok(PrismHookLease {
        plan,
        root,
        closed: false,
    })
}

pub fn recover(
    host: HookHost<'_>,
    root: &Path,
    intent: &CleanupIntent,
) -> Result<CleanupReport, OperatorError> {
    check(host, intent)?;
    let report = host.lifecycle.uninstall_with(host.ops, root, intent)?;
    if report.conflicts != 0 || !report.ledger_removed || !report.all_targets_restored {
        return Err(OperatorError::CleanupPending);
    }
    Ok(report)
}

impl PrismHookLease<'_> {
    pub fn fire(&self, input: &[u8]) -> Result<Vec<u8>, OperatorError> {
        if self.closed {
            return Err(OperatorError::ScopeDenied);
        }
        let host = self.plan.host;
        check(host, &self.plan.intent)?;
        let event = host.ops.normalize(input)?;
        let run = event.verified_run.ok_or(OperatorError::ScopeDenied)?;
        if run != self.plan.run_id {
            return host.ops.encode(HookReply::NoOp);
        }
        if !self.plan.requests.contains(&event.event) {
            return Err(OperatorError::ScopeDenied);
        }
        let reply = host.lifecycle.evaluate(host.ops, &event)?;
        if reply == HookReply::NoOp && event.event != HookRequest::Observe {
            return Err(OperatorError::ScopeDenied);
        }
        host.ops.encode(reply)
    }

    pub fn close(&mut self) -> Result<CleanupReport, OperatorError> {
        if self.closed {
            return Err(OperatorError::ScopeDenied);
        }
        // A failed cleanup is reconciled under the host lock, never blindly
        // replayed from Drop over potentially foreign edits.
        self.closed = true;
        recover(self.plan.host, self.root, &self.plan.intent)
    }
}

impl Drop for PrismHookLease<'_> {
    fn drop(&mut self) {
        if !self.closed {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.close()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Unseen(HookDescriptor, Mutex<Vec<&'static str>>, bool);
    impl Unseen {
        fn host(&self) -> HookHost<'_> {
            HookHost {
                ops: self,
                lifecycle: self,
            }
        }
        fn note(&self, op: &dyn HookOps, phase: &'static str) {
            assert!(std::ptr::eq(op.descriptor(), &self.0));
            self.1.lock().unwrap().push(phase);
        }
    }

    impl HookOps for Unseen {
        fn descriptor(&self) -> &HookDescriptor {
            &self.0
        }
        fn lower(&self, _: &PrismHookInput) -> Result<Vec<u8>, OperatorError> {
            self.note(self, "lower");
            Ok(vec![42])
        }
        fn normalize(&self, input: &[u8]) -> Result<HookEventData, OperatorError> {
            Ok(HookEventData {
                verified_run: match input {
                    b"mine" => Some([1; 16]),
                    b"other" => Some([2; 16]),
                    _ => None,
                },
                event: HookRequest::StopVeto,
                payload: Value::Null,
            })
        }
        fn encode(&self, reply: HookReply) -> Result<Vec<u8>, OperatorError> {
            Ok(vec![match reply {
                HookReply::Deny => 1,
                HookReply::NoOp => 2,
                HookReply::AllowOnce => 3,
            }])
        }
    }
    impl HookLifecycle for Unseen {
        fn plan_with(
            &self,
            op: &dyn HookOps,
            input: &PrismHookInput,
        ) -> Result<Vec<u8>, OperatorError> {
            self.note(op, "plan");
            let facts = op.descriptor();
            for request in &input.requests {
                let evidence = match request {
                    HookRequest::ToolApproval => facts.tool_approval,
                    HookRequest::StopVeto => facts.stop_veto,
                    HookRequest::Observe => facts.observation,
                };
                if evidence != Evidence::Supported {
                    return Err(OperatorError::Unavailable);
                }
            }
            op.lower(input)
        }
        fn install_with(
            &self,
            op: &dyn HookOps,
            _: &Path,
            _: &CleanupIntent,
            plan: &[u8],
        ) -> Result<(), OperatorError> {
            assert_eq!(plan, [42]);
            self.note(op, "install");
            Ok(())
        }
        fn evaluate(
            &self,
            op: &dyn HookOps,
            _: &HookEventData,
        ) -> Result<HookReply, OperatorError> {
            self.note(op, "evaluate");
            Ok(HookReply::Deny)
        }
        fn uninstall_with(
            &self,
            op: &dyn HookOps,
            _: &Path,
            _: &CleanupIntent,
        ) -> Result<CleanupReport, OperatorError> {
            self.note(op, "uninstall");
            Ok(CleanupReport {
                conflicts: usize::from(self.2),
                ledger_removed: !self.2,
                all_targets_restored: !self.2,
            })
        }
    }

    #[test]
    fn unseen_operator_has_one_lifecycle_and_rechecks_every_stop() {
        let mut provider = Unseen(
            HookDescriptor {
                provider: "unseen".into(),
                revision: "one".into(),
                private_overlay: Evidence::Supported,
                descendant_events: Evidence::Unknown,
                tool_approval: Evidence::Unknown,
                stop_veto: Evidence::Supported,
                observation: Evidence::Unsupported,
            },
            Mutex::default(),
            false,
        );
        let input = PrismHookInput {
            room_digest: [0; 32],
            run_id: [1; 16],
            callback_handle: 7,
            requests: vec![HookRequest::StopVeto],
        };
        let root = Path::new("unused");
        let mut saved = None;
        {
            let plan = plan_hooks(provider.host(), &input).unwrap();
            let mut lease = mount(root, plan, |intent| {
                saved = Some(intent.clone());
                provider.note(&provider, "persist");
                Ok(())
            })
            .unwrap();
            assert_eq!(lease.fire(b"other").unwrap(), [2]);
            assert_eq!(lease.fire(b"unknown"), Err(OperatorError::ScopeDenied));
            assert_eq!(lease.fire(b"mine").unwrap(), [1]);
            assert_eq!(lease.fire(b"mine").unwrap(), [1]);
            lease.close().unwrap();
            assert!(lease.fire(b"mine").is_err());
        }
        assert_eq!(
            *provider.1.lock().unwrap(),
            [
                "plan",
                "lower",
                "persist",
                "install",
                "evaluate",
                "evaluate",
                "uninstall"
            ]
        );
        provider.0.revision = "two".into();
        assert_eq!(
            recover(provider.host(), root, &saved.unwrap()),
            Err(OperatorError::RevisionMismatch)
        );
        let plan = plan_hooks(provider.host(), &input).unwrap();
        assert!(mount(root, plan, |_| Err(OperatorError::Unavailable)).is_err());
        assert_eq!(provider.1.lock().unwrap().last(), Some(&"lower"));
        {
            let plan = plan_hooks(provider.host(), &input).unwrap();
            let _lease = mount(root, plan, |_| Ok(())).unwrap();
        }
        assert_eq!(provider.1.lock().unwrap().last(), Some(&"uninstall"));
        provider.2 = true;
        {
            let plan = plan_hooks(provider.host(), &input).unwrap();
            let mut lease = mount(root, plan, |_| Ok(())).unwrap();
            assert_eq!(lease.close(), Err(OperatorError::CleanupPending));
        }
        for evidence in [Evidence::Unsupported, Evidence::Unknown] {
            provider.0.stop_veto = evidence;
            assert!(matches!(
                plan_hooks(provider.host(), &input),
                Err(OperatorError::Unavailable)
            ));
        }
        assert!(hooks_for("unseen").is_none());
    }

    struct TempRoot(std::path::PathBuf);
    impl TempRoot {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "licoup-prism-hooks-{tag}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir(&path).expect("private temp root");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                    .expect("0700 temp root");
            }
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn real_harness_evidence_reflects_the_upstream_descriptor() {
        for (agent_id, provider) in [("claude-code", "claude"), ("devin", "devin")] {
            let host = hooks_for(agent_id).unwrap_or_else(|| panic!("{agent_id} must resolve"));
            let facts = host.ops.descriptor();
            assert_eq!(facts.provider, provider);
            assert_eq!(facts.revision.len(), 64);
            assert!(facts.revision.bytes().all(|byte| byte.is_ascii_hexdigit()));
            assert_eq!(facts.tool_approval, Evidence::Supported);
            assert_eq!(facts.stop_veto, Evidence::Supported);
            assert_eq!(facts.observation, Evidence::Supported);
            assert_eq!(facts.descendant_events, Evidence::Unknown);
            assert_eq!(facts.private_overlay, Evidence::Unknown);
        }
        for absent in ["unseen", "code", "cursor", "kiro", "unknown"] {
            assert!(hooks_for(absent).is_none(), "{absent}");
        }
        let factory = hooks_for("factory").expect("factory card and harness");
        let facts = factory.ops.descriptor();
        assert_eq!(facts.provider, "factory");
        assert_eq!(facts.tool_approval, Evidence::Unsupported);
        assert_eq!(facts.stop_veto, Evidence::Unsupported);
        assert_eq!(facts.observation, Evidence::Unsupported);
        assert_eq!(facts.descendant_events, Evidence::Unsupported);
    }

    #[test]
    fn real_hosts_refuse_unproven_overlay_and_unlowerable_controls() {
        let input = PrismHookInput {
            room_digest: [0; 32],
            run_id: [1; 16],
            callback_handle: 9,
            requests: vec![HookRequest::StopVeto],
        };
        let claude = hooks_for("claude-code").expect("claude host");
        // The upstream descriptor proves no private per-run overlay, so the
        // bridge refuses before any installation can claim coverage.
        assert!(matches!(
            plan_hooks(claude, &input),
            Err(OperatorError::Unavailable)
        ));
        let lowered = claude.lifecycle.plan_with(claude.ops, &input).unwrap();
        let plan: Value = serde_json::from_slice(&lowered).unwrap();
        assert_eq!(plan["provider"], "claude");
        let bindings = plan["bindings"].as_array().unwrap();
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0]["name"], "stop-veto");
        assert_eq!(bindings[0]["intent"], "enforce");
        let command = bindings[0]["reaction"]["command"].as_str().unwrap();
        assert!(command.contains("licoup prism hook"));
        assert!(command.contains("--event stop-veto"));
        assert!(command.contains(&hex_encode(&[1; 16])));

        let factory = hooks_for("factory").expect("factory host");
        assert!(matches!(
            factory.lifecycle.plan_with(factory.ops, &input),
            Err(OperatorError::Unavailable)
        ));
    }

    #[test]
    fn real_operator_normalizes_and_encodes_through_upstream_contracts() {
        let claude = hooks_for("claude-code").expect("claude host");
        let run_hex = hex_encode(&[3; 16]);
        let stop = serde_json::to_vec(&serde_json::json!({
            "hook_event_name": "Stop",
            "runId": run_hex,
        }))
        .unwrap();
        let event = claude.ops.normalize(&stop).unwrap();
        assert_eq!(event.verified_run, Some([3; 16]));
        assert_eq!(event.event, HookRequest::StopVeto);
        assert_eq!(event.payload["hook_event_name"], "Stop");

        // A missing host decision fails closed to an upstream denial.
        assert_eq!(
            claude.lifecycle.evaluate(claude.ops, &event).unwrap(),
            HookReply::Deny
        );
        let denied: Value =
            serde_json::from_slice(&claude.ops.encode(HookReply::Deny).unwrap()).unwrap();
        assert_eq!(denied["decision"], "block");

        let allowed_input = serde_json::to_vec(&serde_json::json!({
            "event": "stop-veto",
            "decision": "allow-once",
            "runId": run_hex,
            "payload": {"hook_event_name": "Stop"},
        }))
        .unwrap();
        let allowed = claude.ops.normalize(&allowed_input).unwrap();
        assert_eq!(allowed.verified_run, Some([3; 16]));
        assert_eq!(
            claude.lifecycle.evaluate(claude.ops, &allowed).unwrap(),
            HookReply::AllowOnce
        );
        let contract: Value =
            serde_json::from_slice(&claude.ops.encode(HookReply::AllowOnce).unwrap()).unwrap();
        assert_eq!(contract["decision"], "approve");

        let observe_input = serde_json::to_vec(&serde_json::json!({
            "runId": run_hex,
            "hook_event_name": "SessionEnd",
        }))
        .unwrap();
        let observe = claude.ops.normalize(&observe_input).unwrap();
        assert_eq!(observe.event, HookRequest::Observe);
        assert_eq!(
            claude.lifecycle.evaluate(claude.ops, &observe).unwrap(),
            HookReply::NoOp
        );
        let ack: Value =
            serde_json::from_slice(&claude.ops.encode(HookReply::NoOp).unwrap()).unwrap();
        assert!(ack["hookSpecificOutput"]["hookEventName"].is_string());

        let mismatch = serde_json::to_vec(&serde_json::json!({
            "event": "tool-approval",
            "runId": run_hex,
            "payload": {"hook_event_name": "Stop"},
        }))
        .unwrap();
        assert!(matches!(
            claude.ops.normalize(&mismatch),
            Err(OperatorError::ScopeDenied)
        ));
    }

    #[test]
    fn real_lifecycle_installs_and_uninstalls_through_the_bundle_ledger() {
        let claude = hooks_for("claude-code").expect("claude host");
        let input = PrismHookInput {
            room_digest: [7; 32],
            run_id: [9; 16],
            callback_handle: 11,
            requests: vec![HookRequest::StopVeto],
        };
        let lowered = claude.lifecycle.plan_with(claude.ops, &input).unwrap();
        let intent = CleanupIntent {
            descriptor: claude.ops.descriptor().clone(),
            bundle: format!(
                "prism-{}-{}",
                hex_encode(&input.room_digest),
                hex_encode(&input.run_id)
            ),
        };
        let root = TempRoot::new("bundle");
        claude
            .lifecycle
            .install_with(claude.ops, root.path(), &intent, &lowered)
            .unwrap();

        let settings = root.path().join(".claude").join("settings.json");
        let document: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings).expect("settings file"))
                .expect("settings json");
        let entries = document["hooks"]["Stop"].as_array().expect("Stop hooks");
        assert_eq!(entries.len(), 1);
        let command = entries[0]["hooks"][0]["command"]
            .as_str()
            .expect("hook command");
        assert!(command.contains("ahe fire --binding"));

        let spec_dir = root.path().join(".ahe").join("lifecycle");
        let spec_path = std::fs::read_dir(&spec_dir)
            .expect("lifecycle spec dir")
            .next()
            .expect("one spec artifact")
            .expect("spec entry")
            .path();
        let spec = std::fs::read_to_string(&spec_path).expect("spec body");
        assert!(spec.contains("licoup prism hook"));
        assert!(spec.contains(&hex_encode(&input.run_id)));

        let ledger = root
            .path()
            .join(".ahe")
            .join("bundles")
            .join(format!("{}.json", intent.bundle));
        assert!(ledger.exists());
        let report = claude
            .lifecycle
            .uninstall_with(claude.ops, root.path(), &intent)
            .unwrap();
        assert_eq!(
            report,
            CleanupReport {
                conflicts: 0,
                ledger_removed: true,
                all_targets_restored: true,
            }
        );
        assert!(!ledger.exists());
        assert!(!settings.exists());
        assert!(!spec_path.exists());
    }
}
