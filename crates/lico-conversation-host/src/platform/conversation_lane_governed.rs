use serde::{Deserialize, Serialize};

#[cfg(any(test, feature = "test-support"))]
use super::runtime_adapters::protocol_selector::{
    CapabilitySnapshot, PinnedProtocol, ProtocolKind, ProtocolPolicy, SelectionError,
    TargetProtocolRequest, select_pinned_protocol, valid_opaque_evidence, valid_pin,
};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GovernedConversationRequest {
    pub pin: PinnedProtocol,
    pub input_artifact_handle: String,
    pub input_digest: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GovernedCoordinatorRequest {
    pub target: TargetProtocolRequest,
    pub input_artifact_handle: String,
    pub input_digest: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DispatchBounds {
    pub max_events: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SemanticEvent {
    pub sequence: u64,
    pub kind: SemanticEventKind,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SemanticEventKind {
    Started,
    Progress {
        artifact_handle: String,
        digest: String,
    },
    Completed {
        artifact_handle: String,
        digest: String,
    },
    Failed {
        artifact_handle: String,
        digest: String,
    },
    Cancelled,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchDisposition {
    Completed,
    Failed,
    Cancelled,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdapterDispatchOutcome {
    pub session_binding: String,
    pub events: Vec<SemanticEvent>,
    pub disposition: DispatchDisposition,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GovernedDispatchOutcome {
    pub pin: PinnedProtocol,
    pub events: Vec<SemanticEvent>,
    pub disposition: DispatchDisposition,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdapterOperationError {
    NoAvailableProtocol,
    PinnedBindingMismatch,
    UnknownOutcome,
    InvalidSemanticEvents,
    EventLimitExceeded,
    SensitiveEvidenceRejected,
}

pub trait GovernedConversationAdapter {
    fn adapter_id(&self) -> &str;
    fn protocol(&self) -> ProtocolKind;
    fn driver_id(&self) -> &str;
    fn executable_binding(&self) -> &str;
    fn capability_revision(&self) -> &str;
    fn session_binding(&self) -> &str;
    fn dispatch(
        &mut self,
        request: &GovernedConversationRequest,
    ) -> std::result::Result<AdapterDispatchOutcome, AdapterOperationError>;
    fn cancel(&mut self) -> std::result::Result<(), AdapterOperationError>;
    fn cleanup(&mut self) -> std::result::Result<(), AdapterOperationError>;
}

pub struct ResumeCapabilityContext<'a> {
    pub pinned_snapshot: &'a CapabilitySnapshot,
    pub current_snapshot: &'a CapabilitySnapshot,
    pub current_policy: &'a ProtocolPolicy,
}

pub fn dispatch_pinned_attempt(
    request: &GovernedConversationRequest,
    adapter: &mut dyn GovernedConversationAdapter,
    bounds: DispatchBounds,
) -> std::result::Result<GovernedDispatchOutcome, AdapterOperationError> {
    validate_request(request)?;
    validate_adapter_binding(&request.pin, adapter)?;
    let outcome = adapter.dispatch(request)?;
    if !valid_opaque_evidence(&outcome.session_binding) {
        return Err(AdapterOperationError::SensitiveEvidenceRejected);
    }
    if outcome.session_binding != request.pin.session_binding {
        return Err(AdapterOperationError::PinnedBindingMismatch);
    }
    validate_semantic_events(&outcome.events, outcome.disposition, bounds)?;
    Ok(GovernedDispatchOutcome {
        pin: request.pin.clone(),
        events: outcome.events,
        disposition: outcome.disposition,
    })
}

pub fn resume_pinned_attempt(
    request: &GovernedConversationRequest,
    context: &ResumeCapabilityContext<'_>,
    adapter: &mut dyn GovernedConversationAdapter,
    bounds: DispatchBounds,
) -> std::result::Result<GovernedDispatchOutcome, AdapterOperationError> {
    // Current evidence and policy are intentionally observed but cannot
    // rewrite a durable attempt binding. Only its original content-bound
    // snapshot can authorize resume.
    let _current_context = (context.current_snapshot.revision(), context.current_policy);
    if !context.pinned_snapshot.contains_pin(&request.pin) {
        return Err(AdapterOperationError::PinnedBindingMismatch);
    }
    dispatch_pinned_attempt(request, adapter, bounds)
}

pub fn cancel_pinned_attempt(
    pin: &PinnedProtocol,
    adapter: &mut dyn GovernedConversationAdapter,
) -> std::result::Result<(), AdapterOperationError> {
    validate_adapter_binding(pin, adapter)?;
    adapter.cancel()
}

pub fn cleanup_pinned_attempt(
    pin: &PinnedProtocol,
    adapter: &mut dyn GovernedConversationAdapter,
) -> std::result::Result<(), AdapterOperationError> {
    validate_adapter_binding(pin, adapter)?;
    adapter.cleanup()
}

pub fn coordinate_governed_attempt(
    request: &GovernedCoordinatorRequest,
    capabilities: &CapabilitySnapshot,
    policy: &ProtocolPolicy,
    adapters: &mut [&mut dyn GovernedConversationAdapter],
    bounds: DispatchBounds,
) -> std::result::Result<GovernedDispatchOutcome, AdapterOperationError> {
    if !valid_opaque_evidence(&request.input_artifact_handle)
        || !valid_opaque_evidence(&request.input_digest)
    {
        return Err(AdapterOperationError::SensitiveEvidenceRejected);
    }
    let pin =
        select_pinned_protocol(&request.target, capabilities, policy).map_err(
            |error| match error {
                SelectionError::NoAvailableProtocol => AdapterOperationError::NoAvailableProtocol,
                SelectionError::InvalidOpaqueBinding => {
                    AdapterOperationError::SensitiveEvidenceRejected
                }
            },
        )?;
    let selected = adapters
        .iter_mut()
        .find(|adapter| adapter_matches(&pin, &***adapter))
        .ok_or(AdapterOperationError::PinnedBindingMismatch)?;
    let dispatch_request = GovernedConversationRequest {
        pin: pin.clone(),
        input_artifact_handle: request.input_artifact_handle.clone(),
        input_digest: request.input_digest.clone(),
    };
    match dispatch_pinned_attempt(&dispatch_request, &mut **selected, bounds) {
        Err(AdapterOperationError::UnknownOutcome) => Ok(GovernedDispatchOutcome {
            pin,
            events: Vec::new(),
            disposition: DispatchDisposition::Unknown,
        }),
        result => result,
    }
}

fn validate_request(
    request: &GovernedConversationRequest,
) -> std::result::Result<(), AdapterOperationError> {
    // A pin is immutable dispatch authority. Any malformed field or failed
    // content binding therefore means the caller no longer holds the exact
    // pinned authority, rather than that its task payload leaked evidence.
    if !valid_pin(&request.pin) {
        return Err(AdapterOperationError::PinnedBindingMismatch);
    }
    if !valid_opaque_evidence(&request.input_artifact_handle)
        || !valid_opaque_evidence(&request.input_digest)
    {
        return Err(AdapterOperationError::SensitiveEvidenceRejected);
    }
    Ok(())
}

fn validate_adapter_binding(
    pin: &PinnedProtocol,
    adapter: &dyn GovernedConversationAdapter,
) -> std::result::Result<(), AdapterOperationError> {
    if valid_pin(pin) && adapter_matches(pin, adapter) {
        Ok(())
    } else {
        Err(AdapterOperationError::PinnedBindingMismatch)
    }
}

fn adapter_matches(pin: &PinnedProtocol, adapter: &dyn GovernedConversationAdapter) -> bool {
    adapter.adapter_id() == pin.adapter_id
        && adapter.protocol() == pin.protocol
        && adapter.driver_id() == pin.driver_id
        && adapter.executable_binding() == pin.executable_binding
        && adapter.capability_revision() == pin.capability_revision
        && adapter.session_binding() == pin.session_binding
}

fn validate_semantic_events(
    events: &[SemanticEvent],
    disposition: DispatchDisposition,
    bounds: DispatchBounds,
) -> std::result::Result<(), AdapterOperationError> {
    if bounds.max_events == 0 || events.len() > bounds.max_events {
        return Err(AdapterOperationError::EventLimitExceeded);
    }
    if disposition == DispatchDisposition::Unknown {
        return if events.is_empty() {
            Ok(())
        } else {
            Err(AdapterOperationError::InvalidSemanticEvents)
        };
    }
    if events.is_empty()
        || events
            .iter()
            .enumerate()
            .any(|(index, event)| event.sequence != index as u64 + 1)
    {
        return Err(AdapterOperationError::InvalidSemanticEvents);
    }
    let mut terminal = None;
    for (index, event) in events.iter().enumerate() {
        match &event.kind {
            SemanticEventKind::Started => {}
            SemanticEventKind::Progress {
                artifact_handle,
                digest,
            }
            | SemanticEventKind::Completed {
                artifact_handle,
                digest,
            }
            | SemanticEventKind::Failed {
                artifact_handle,
                digest,
            } => {
                if !valid_opaque_evidence(artifact_handle) || !valid_opaque_evidence(digest) {
                    return Err(AdapterOperationError::SensitiveEvidenceRejected);
                }
                if matches!(
                    event.kind,
                    SemanticEventKind::Completed { .. } | SemanticEventKind::Failed { .. }
                ) && terminal.replace(index).is_some()
                {
                    return Err(AdapterOperationError::InvalidSemanticEvents);
                }
            }
            SemanticEventKind::Cancelled => {
                if terminal.replace(index).is_some() {
                    return Err(AdapterOperationError::InvalidSemanticEvents);
                }
            }
        }
    }
    let Some(terminal_index) = terminal else {
        return Err(AdapterOperationError::InvalidSemanticEvents);
    };
    if terminal_index + 1 != events.len() {
        return Err(AdapterOperationError::InvalidSemanticEvents);
    }
    let disposition_matches = matches!(
        (&events[terminal_index].kind, disposition),
        (
            SemanticEventKind::Completed { .. },
            DispatchDisposition::Completed
        ) | (
            SemanticEventKind::Failed { .. },
            DispatchDisposition::Failed
        ) | (SemanticEventKind::Cancelled, DispatchDisposition::Cancelled)
    );
    if !disposition_matches {
        return Err(AdapterOperationError::InvalidSemanticEvents);
    }
    Ok(())
}
