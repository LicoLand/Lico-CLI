use super::*;
use lico_agent_runtime::{
    AdapterFailure, CallerRegistrationPlan, CallerRegistrationReceipt, DurableNativeBinding,
    ExecutionAdmissionEvidence, McpCallerIntegration, NativeResumeIdentity, ReadinessEvidence,
    RegistrationApproval, RuntimeDispatchReceipt, RuntimeObservation, RuntimeTransition,
    SubagentCapabilities, SubagentContinueRequest, SubagentDispatchRequest, SubagentRuntimeAdapter,
};
use lico_conversation::{
    ConversationRuntimeScope, ConversationStore, DispatchState, MembershipAccess, Principal,
    PrincipalKind, SubagentDispatchClaimState,
};
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

struct FixtureCaller {
    provider: ProviderId,
}

impl McpCallerIntegration for FixtureCaller {
    fn provider_id(&self) -> &ProviderId {
        &self.provider
    }
    fn plan_registration(&self) -> Result<CallerRegistrationPlan, AdapterFailure> {
        unreachable!()
    }
    fn readiness(&self) -> ReadinessEvidence {
        ready(&self.provider)
    }
    fn apply_registration(
        &self,
        _: &CallerRegistrationPlan,
        _: &mut RegistrationApproval,
    ) -> Result<CallerRegistrationReceipt, AdapterFailure> {
        unreachable!()
    }
    fn remove_registration(
        &self,
        _: &CallerRegistrationPlan,
        _: &mut RegistrationApproval,
    ) -> Result<(), AdapterFailure> {
        unreachable!()
    }
}

struct FixtureRuntime {
    provider: ProviderId,
    calls: Arc<Mutex<Vec<String>>>,
    persistent_store: Option<ConversationStore>,
    execution_admitted: bool,
    capability_available: bool,
    readiness: ReadinessEvidence,
    send_failure: Option<AdapterFailure>,
}

impl FixtureRuntime {
    fn with_send_failure(mut self, failure: Option<AdapterFailure>) -> Self {
        self.send_failure = failure;
        self
    }
}

impl SubagentRuntimeAdapter for FixtureRuntime {
    fn provider_id(&self) -> &ProviderId {
        &self.provider
    }
    fn capabilities(&self) -> SubagentCapabilities {
        SubagentCapabilities {
            create: self.capability_available,
            exact_resume: true,
            observe: true,
            continue_turn: true,
            active_cancel: true,
            native_steer: self.provider.as_str() == "codex",
            instruction_policy: if self.provider.as_str() == "codex" {
                lico_agent_runtime::InstructionPolicy::NativeDeveloperInstructions
            } else {
                lico_agent_runtime::InstructionPolicy::OrdinaryWirePrefix
            },
        }
    }
    fn execution_admission(&self) -> ExecutionAdmissionEvidence {
        ExecutionAdmissionEvidence {
            provider_id: self.provider.as_str().into(),
            installed: self.execution_admitted,
            executable_message_send_route: self.execution_admitted,
        }
    }
    fn readiness(&self) -> ReadinessEvidence {
        self.readiness.clone()
    }
    fn resolve_resume_identity(
        &self,
        durable: &DurableNativeBinding,
    ) -> Result<NativeResumeIdentity, AdapterFailure> {
        NativeResumeIdentity::from_durable(durable, durable.native_session_id())
    }
    fn send(
        &self,
        request: &SubagentDispatchRequest,
    ) -> Result<RuntimeDispatchReceipt, AdapterFailure> {
        if let Some(error) = &self.send_failure {
            self.calls.lock().unwrap().push(request.dispatch_id.clone());
            return Err(error.clone());
        }
        if let Some(store) = &self.persistent_store {
            store
                .prepare_runtime_dispatch(
                    self.provider.as_str(),
                    "",
                    &request.prompt,
                    Some(&request.conversation_id),
                    Some(&request.target_membership_id),
                    None,
                    Some(&request.dispatch_id),
                )
                .map_err(|_| AdapterFailure::permanent("fixture_dispatch_failed", "fixture"))?;
        }
        self.calls.lock().unwrap().push(request.dispatch_id.clone());
        Ok(RuntimeDispatchReceipt {
            dispatch_id: request.dispatch_id.clone(),
            transition: RuntimeTransition::Accepted,
            identity: None,
        })
    }
    fn continue_turn(
        &self,
        request: &SubagentContinueRequest,
    ) -> Result<RuntimeDispatchReceipt, AdapterFailure> {
        self.calls
            .lock()
            .unwrap()
            .push(request.dispatch.dispatch_id.clone());
        Ok(RuntimeDispatchReceipt {
            dispatch_id: request.dispatch.dispatch_id.clone(),
            transition: RuntimeTransition::Accepted,
            identity: None,
        })
    }
    fn observe(&self, dispatch_id: &str) -> Result<RuntimeObservation, AdapterFailure> {
        Ok(RuntimeObservation {
            dispatch_id: dispatch_id.into(),
            transition: RuntimeTransition::Processing,
            parts: vec![],
        })
    }
    fn cancel_active(
        &self,
        dispatch_id: &str,
        _: &NativeResumeIdentity,
    ) -> Result<RuntimeDispatchReceipt, AdapterFailure> {
        Ok(RuntimeDispatchReceipt {
            dispatch_id: dispatch_id.into(),
            transition: RuntimeTransition::CancelRequested,
            identity: None,
        })
    }
    fn cleanup(&self, _: &NativeResumeIdentity) -> Result<(), AdapterFailure> {
        Ok(())
    }
}

fn ready(provider: &ProviderId) -> ReadinessEvidence {
    ReadinessEvidence {
        provider_id: provider.as_str().into(),
        installed: true,
        identity_verified: true,
        transport_ready: true,
        permission_ready: true,
        capability_revision: format!("fixture:{}:1", provider),
        blocker_code: None,
    }
}

fn unverified(provider: &ProviderId) -> ReadinessEvidence {
    ReadinessEvidence {
        provider_id: provider.as_str().into(),
        installed: true,
        identity_verified: false,
        transport_ready: false,
        permission_ready: false,
        capability_revision: format!("fixture:{}:unverified", provider),
        blocker_code: Some("provider_readiness_evidence_incomplete".into()),
    }
}

fn fixture_runtime(
    provider: ProviderId,
    calls: Arc<Mutex<Vec<String>>>,
    persistent_store: Option<ConversationStore>,
) -> FixtureRuntime {
    FixtureRuntime {
        readiness: ready(&provider),
        provider,
        calls,
        persistent_store,
        execution_admitted: true,
        capability_available: true,
        send_failure: None,
    }
}

struct FixtureHost {
    store: ConversationStore,
    providers: BTreeMap<String, ProviderId>,
    dynamic_providers: Mutex<BTreeMap<String, ProviderId>>,
    working_directories: Mutex<BTreeMap<String, String>>,
    runtime_session_ids: Mutex<BTreeMap<String, String>>,
    #[allow(clippy::type_complexity)]
    profiles: Mutex<BTreeMap<String, (Option<String>, Option<String>, Option<String>)>>,
    simulate_profile_failure: AtomicBool,
    simulate_cwd_failure: AtomicBool,
}

impl FixtureHost {
    fn new(store: ConversationStore, providers: BTreeMap<String, ProviderId>) -> Self {
        Self {
            store,
            providers,
            dynamic_providers: Mutex::new(BTreeMap::new()),
            working_directories: Mutex::new(BTreeMap::new()),
            runtime_session_ids: Mutex::new(BTreeMap::new()),
            profiles: Mutex::new(BTreeMap::new()),
            simulate_profile_failure: AtomicBool::new(false),
            simulate_cwd_failure: AtomicBool::new(false),
        }
    }
}

impl ConversationHostPort for FixtureHost {
    fn verify_caller(
        &self,
        caller: &CallerContext,
        conversation_id: &str,
    ) -> Result<(), SubagentError> {
        let membership = caller.effect_scope(conversation_id)?;
        let valid = self.providers.get(membership) == Some(&caller.provider_id)
            || self.dynamic_providers.lock().unwrap().get(membership) == Some(&caller.provider_id);
        if valid {
            Ok(())
        } else {
            Err(permanent("caller_identity_mismatch", "fixture"))
        }
    }
    fn assistant_profiles(
        &self,
        _: &CallerContext,
        _: &Map<String, Value>,
    ) -> Result<Value, SubagentError> {
        Ok(json!({}))
    }
    fn assistant_workflow(
        &self,
        _: &CallerContext,
        _: &str,
        _: &Map<String, Value>,
    ) -> Result<Value, SubagentError> {
        Ok(json!({}))
    }
    fn target_membership(
        &self,
        conversation_id: &str,
        membership_id: &str,
    ) -> Result<TargetMembership, SubagentError> {
        let provider_id = self
            .providers
            .get(membership_id)
            .cloned()
            .or_else(|| {
                self.dynamic_providers
                    .lock()
                    .unwrap()
                    .get(membership_id)
                    .cloned()
            })
            .ok_or_else(|| permanent("membership_not_found", "fixture"))?;
        let (preferred_model, preferred_reasoning_effort, preferred_permission_mode) = self
            .profiles
            .lock()
            .unwrap()
            .get(membership_id)
            .cloned()
            .unwrap_or((None, None, None));
        let working_directory = self
            .working_directories
            .lock()
            .unwrap()
            .get(membership_id)
            .cloned();
        Ok(TargetMembership {
            conversation_id: conversation_id.into(),
            membership_id: membership_id.into(),
            provider_id,
            preferred_model,
            preferred_reasoning_effort,
            preferred_permission_mode,
            working_directory,
        })
    }
    fn target_membership_by_agent(
        &self,
        conversation_id: &str,
        agent: &str,
    ) -> Result<TargetMembership, SubagentError> {
        let mut matches = self
            .providers
            .iter()
            .filter(|(_, provider)| provider.as_str() == agent)
            .map(|(membership_id, _)| membership_id.clone())
            .collect::<Vec<_>>();
        let dynamic_matches = self
            .dynamic_providers
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, provider)| provider.as_str() == agent)
            .map(|(membership_id, _)| membership_id.clone())
            .collect::<Vec<_>>();
        matches.extend(dynamic_matches);
        match matches.as_slice() {
            [membership_id] => self.target_membership(conversation_id, membership_id),
            _ => Err(SubagentError::retryable(
                "subagent_target_seat_missing",
                "conversation/authorize",
            )),
        }
    }
    fn admit_subagent(
        &self,
        request: &SubagentAdmissionRequest,
    ) -> Result<TargetMembership, SubagentError> {
        request.validate()?;
        let parsed_provider = ProviderId::parse(request.agent_id.clone())
            .map_err(|_| permanent("subagent_target_invalid", "conversation/authorize"))?;

        let principal = Principal {
            id: format!("agent:{}", request.agent_id),
            kind: PrincipalKind::Agent,
            display_name: request.agent_id.clone(),
            agent_id: Some(request.agent_id.clone()),
            created_at_unix_ms: 1,
        };
        let member = self
            .store
            .add_member(
                &request.conversation_id,
                principal,
                MembershipAccess::Member,
            )
            .map_err(|_| permanent("subagent_admission_failed", "store/admit"))?;
        let membership_id = member.id.clone();

        // Step 1: Provisional member seat admission
        self.dynamic_providers
            .lock()
            .unwrap()
            .insert(membership_id.clone(), parsed_provider);

        let rollback = |id: &str| {
            let _ = self.store.leave_member(&request.conversation_id, id);
            self.dynamic_providers.lock().unwrap().remove(id);
            self.profiles.lock().unwrap().remove(id);
            self.working_directories.lock().unwrap().remove(id);
        };

        // Step 2: Profile binding
        if self
            .simulate_profile_failure
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            rollback(&membership_id);
            return Err(permanent(
                "subagent_profile_binding_failed",
                "admission/profile",
            ));
        }
        self.profiles.lock().unwrap().insert(
            membership_id.clone(),
            (
                request.preferred_model.clone(),
                request.preferred_reasoning_effort.clone(),
                request.preferred_permission_mode.clone(),
            ),
        );

        // Step 3: Cwd reservation
        if self
            .simulate_cwd_failure
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            rollback(&membership_id);
            return Err(permanent(
                "subagent_cwd_binding_failed",
                "admission/workspace",
            ));
        }
        if let Some(cwd) = &request.working_directory {
            self.working_directories
                .lock()
                .unwrap()
                .insert(membership_id.clone(), cwd.clone());
        }

        self.target_membership(&request.conversation_id, &membership_id)
    }
    fn claim_dispatch(
        &self,
        conversation_id: &str,
        caller: &str,
        target: &str,
        parent: Option<&str>,
    ) -> Result<SubagentDispatchClaim, SubagentError> {
        self.store
            .claim_subagent_dispatch(conversation_id, caller, target, parent)
            .map_err(project_fixture_store)
    }
    fn update_claim(
        &self,
        dispatch_id: &str,
        state: SubagentDispatchClaimState,
    ) -> Result<(), SubagentError> {
        self.store
            .update_subagent_claim_state(dispatch_id, state)
            .map_err(|_| permanent("transition_failed", "fixture"))
    }
    fn active_claim(
        &self,
        conversation_id: &str,
        caller: &str,
        target: &str,
    ) -> Result<Option<SubagentDispatchClaim>, SubagentError> {
        self.store
            .active_subagent_claim(conversation_id, caller, target)
            .map_err(|_| permanent("claim_failed", "fixture"))
    }
    fn record_inbound(
        &self,
        conversation_id: &str,
        caller: Option<&str>,
        target: Option<&str>,
        tool: &str,
        outcome: &str,
    ) -> Result<(), SubagentError> {
        self.store
            .record_subagent_mcp_inbound(conversation_id, caller, target, tool, outcome)
            .map_err(|_| permanent("inbound_failed", "fixture"))
    }
    fn bind_resume_session(
        &self,
        _conversation_id: &str,
        membership_id: &str,
        runtime_session_id: Option<&str>,
        working_directory: Option<&str>,
    ) -> Result<(), SubagentError> {
        if let Some(session_id) = runtime_session_id {
            self.runtime_session_ids
                .lock()
                .unwrap()
                .insert(membership_id.to_owned(), session_id.to_owned());
        }
        if let Some(cwd) = working_directory {
            self.working_directories
                .lock()
                .unwrap()
                .insert(membership_id.to_owned(), cwd.to_owned());
        }
        Ok(())
    }
    fn latest_resume_binding(
        &self,
        _: &str,
        membership_id: &str,
    ) -> Result<DurableNativeBinding, SubagentError> {
        let provider = self
            .providers
            .get(membership_id)
            .cloned()
            .or_else(|| {
                self.dynamic_providers
                    .lock()
                    .unwrap()
                    .get(membership_id)
                    .cloned()
            })
            .ok_or_else(|| permanent("membership_not_found", "fixture"))?;
        let cwd = self
            .working_directories
            .lock()
            .unwrap()
            .get(membership_id)
            .cloned();
        let session_id = self
            .runtime_session_ids
            .lock()
            .unwrap()
            .get(membership_id)
            .cloned()
            .unwrap_or_else(|| format!("native-{membership_id}"));
        DurableNativeBinding::new(provider, session_id, None, cwd).map_err(project_adapter_failure)
    }
}

struct FixtureTargets;
impl ReadOnlyTargetPort for FixtureTargets {
    fn list(&self) -> Result<Value, SubagentError> {
        Ok(json!({"count":3}))
    }
    fn probe(&self, provider: &ProviderId) -> Result<Value, SubagentError> {
        if provider.as_str() == "unknown" {
            return Err(permanent("subagent_unavailable", "target/probe"));
        }
        Ok(json!({"agentId":provider.as_str()}))
    }
}

/// A Conversation host whose Assistant workflow lane is the production
/// strategy service over one shared portable root, so an MCP
/// `lico_assistant_workflow_execute` call drives a real Assistant-temporary
/// run end to end.
struct StrategyFixtureHost {
    inner: FixtureHost,
    strategy: crate::domain::workflow_runtime::StrategyService,
}

impl ConversationHostPort for StrategyFixtureHost {
    fn verify_caller(
        &self,
        caller: &CallerContext,
        conversation_id: &str,
    ) -> Result<(), SubagentError> {
        self.inner.verify_caller(caller, conversation_id)
    }
    fn assistant_profiles(
        &self,
        caller: &CallerContext,
        arguments: &Map<String, Value>,
    ) -> Result<Value, SubagentError> {
        self.inner.assistant_profiles(caller, arguments)
    }
    fn assistant_workflow(
        &self,
        _: &CallerContext,
        action: &str,
        arguments: &Map<String, Value>,
    ) -> Result<Value, SubagentError> {
        let mut request = arguments.clone();
        request.insert("action".into(), json!(action));
        // Admitting an execution captures the selection-policy revision the
        // decision is admitted under, exactly as `production::assistant_workflow`
        // captures it for this action alone: the runtime requires it and never
        // defaults it, because a receipt that cannot name its policy revision
        // would let provenance degrade silently. An inspection carries no
        // decision and admits no such field.
        if action == "strategy.assistant.workflow.execute" {
            request.insert(
                "selectionPolicyRevision".into(),
                json!(
                    crate::domain::client_conversation::selection_policy::current_binding()
                        .revision_name()
                ),
            );
        }
        self.strategy
            .execute(Value::Object(request))
            .map_err(|_| permanent("assistant_workflow_unavailable", "workflow/execute"))
    }
    fn target_membership(
        &self,
        conversation_id: &str,
        membership_id: &str,
    ) -> Result<TargetMembership, SubagentError> {
        self.inner.target_membership(conversation_id, membership_id)
    }
    fn target_membership_by_agent(
        &self,
        conversation_id: &str,
        agent: &str,
    ) -> Result<TargetMembership, SubagentError> {
        self.inner
            .target_membership_by_agent(conversation_id, agent)
    }
    fn admit_subagent(
        &self,
        request: &SubagentAdmissionRequest,
    ) -> Result<TargetMembership, SubagentError> {
        self.inner.admit_subagent(request)
    }
    fn claim_dispatch(
        &self,
        conversation_id: &str,
        caller_membership_id: &str,
        target_membership_id: &str,
        parent_dispatch_id: Option<&str>,
    ) -> Result<SubagentDispatchClaim, SubagentError> {
        self.inner.claim_dispatch(
            conversation_id,
            caller_membership_id,
            target_membership_id,
            parent_dispatch_id,
        )
    }
    fn update_claim(
        &self,
        dispatch_id: &str,
        state: SubagentDispatchClaimState,
    ) -> Result<(), SubagentError> {
        self.inner.update_claim(dispatch_id, state)
    }
    fn active_claim(
        &self,
        conversation_id: &str,
        caller_membership_id: &str,
        target_membership_id: &str,
    ) -> Result<Option<SubagentDispatchClaim>, SubagentError> {
        self.inner
            .active_claim(conversation_id, caller_membership_id, target_membership_id)
    }
    fn bind_resume_session(
        &self,
        conversation_id: &str,
        membership_id: &str,
        runtime_session_id: Option<&str>,
        working_directory: Option<&str>,
    ) -> Result<(), SubagentError> {
        self.inner.bind_resume_session(
            conversation_id,
            membership_id,
            runtime_session_id,
            working_directory,
        )
    }
    fn latest_resume_binding(
        &self,
        conversation_id: &str,
        membership_id: &str,
    ) -> Result<DurableNativeBinding, SubagentError> {
        self.inner
            .latest_resume_binding(conversation_id, membership_id)
    }
    fn record_inbound(
        &self,
        conversation_id: &str,
        caller_membership_id: Option<&str>,
        target_membership_id: Option<&str>,
        tool: &str,
        outcome: &str,
    ) -> Result<(), SubagentError> {
        self.inner.record_inbound(
            conversation_id,
            caller_membership_id,
            target_membership_id,
            tool,
            outcome,
        )
    }
}

struct ReadyProfiles;

impl crate::domain::client_conversation::ProfileSnapshotAuthority for ReadyProfiles {
    fn target_facts(
        &mut self,
        _agent_id: &str,
    ) -> Option<crate::domain::client_conversation::TargetFacts> {
        Some(crate::domain::client_conversation::TargetFacts {
            status: Some("available".to_owned()),
            model: Some("model-a".to_owned()),
            environment: Some("local".to_owned()),
            capabilities: vec!["conversationDriver:supported".to_owned()],
            readiness: Some("ready".to_owned()),
            reliability_class: Some("verified".to_owned()),
            latency_class: Some(1),
        })
    }
    fn model_price_usd_per_million_tokens(
        &mut self,
        _model: &str,
    ) -> Option<crate::domain::client_conversation::PriceFacts> {
        Some(crate::domain::client_conversation::PriceFacts {
            input: 1.0,
            output: 2.0,
        })
    }
    fn coding_score(&mut self, _agent_id: &str, _model: &str) -> Option<i64> {
        Some(3)
    }
    fn skill_names(&mut self, _agent_id: &str) -> Vec<String> {
        vec![crate::domain::client_conversation::LICOUP_GUIDE_SKILL_ID.to_owned()]
    }
}

fn project_fixture_store(error: anyhow::Error) -> SubagentError {
    match error.to_string().split(':').next().unwrap_or("") {
        "subagent_self_call_rejected" => permanent("subagent_self_call_rejected", "lineage/admit"),
        "subagent_duplicate_active_edge" => {
            permanent("subagent_duplicate_active_edge", "lineage/admit")
        }
        "subagent_caller_membership_inactive" => permanent(
            "subagent_caller_membership_inactive",
            "conversation/authorize",
        ),
        "subagent_target_membership_inactive" => permanent(
            "subagent_target_membership_inactive",
            "conversation/authorize",
        ),
        "subagent_parent_dispatch_unavailable" => {
            permanent("subagent_parent_dispatch_unavailable", "lineage/admit")
        }
        "subagent_cross_conversation_rejected" => {
            permanent("subagent_cross_conversation_rejected", "lineage/admit")
        }
        "subagent_lineage_caller_mismatch" => {
            permanent("subagent_lineage_caller_mismatch", "lineage/admit")
        }
        "subagent_repeated_ancestor" | "subagent_lineage_cycle" => {
            permanent("subagent_lineage_cycle", "lineage/admit")
        }
        "subagent_depth_exceeded" => permanent("subagent_depth_exceeded", "lineage/admit"),
        "subagent_dispatch_transition_invalid" => permanent(
            "subagent_dispatch_transition_invalid",
            "dispatch/transition",
        ),
        _ => permanent("claim_failed", "fixture"),
    }
}

fn invoke(
    app: &SubagentApplication,
    caller: &CallerContext,
    name: &str,
    arguments: Value,
) -> Result<Value, SubagentError> {
    app.call_tool(
        SubagentCallContext {
            caller,
            cancelled: Arc::new(AtomicBool::new(false)),
        },
        name,
        arguments.as_object().unwrap(),
    )
}

#[test]
fn dispatch_request_inherits_target_profile_and_preserves_explicit_overrides() {
    let target = TargetMembership {
        conversation_id: "conversation:fixture".into(),
        membership_id: "membership:target".into(),
        provider_id: ProviderId::parse("claude-code").unwrap(),
        preferred_model: Some("profile-model".into()),
        preferred_reasoning_effort: Some("profile-effort".into()),
        preferred_permission_mode: Some("profile-permission".into()),
        working_directory: None,
    };
    let claim = SubagentDispatchClaim {
        id: "subagent:fixture".into(),
        conversation_id: target.conversation_id.clone(),
        caller_membership_id: "membership:caller".into(),
        target_membership_id: target.membership_id.clone(),
        parent_dispatch_id: None,
        depth: 1,
        state: SubagentDispatchClaimState::Claimed,
        created_at_unix_ms: 1,
        updated_at_unix_ms: 1,
    };

    let inherited = dispatch_request(
        json!({"prompt":"bounded task"}).as_object().unwrap(),
        "membership:caller",
        &target,
        &claim,
        None,
    )
    .unwrap();
    assert_eq!(inherited.model.as_deref(), Some("profile-model"));
    assert_eq!(
        inherited.reasoning_effort.as_deref(),
        Some("profile-effort")
    );
    assert_eq!(
        inherited.permission_mode.as_deref(),
        Some("profile-permission")
    );
    assert!(
        inherited
            .generated_guidance
            .as_deref()
            .is_some_and(|guidance| guidance.contains("report the outcome back"))
    );
    assert!(!inherited.timeout_unbounded);
    assert!(inherited.task_type.is_none());

    let overridden = dispatch_request(
        json!({
            "prompt":"bounded task",
            "model":"request-model",
            "reasoningEffort":"request-effort",
            "permissionMode":"request-permission"
        })
        .as_object()
        .unwrap(),
        "membership:caller",
        &target,
        &claim,
        None,
    )
    .unwrap();
    assert_eq!(overridden.model.as_deref(), Some("request-model"));
    assert_eq!(
        overridden.reasoning_effort.as_deref(),
        Some("request-effort")
    );
    assert_eq!(
        overridden.permission_mode.as_deref(),
        Some("request-permission")
    );

    let unbounded = dispatch_request(
        json!({
            "prompt":"bounded task",
            "timeoutMs": 0,
            "timeoutUnbounded": true,
            "taskType": "frontend"
        })
        .as_object()
        .unwrap(),
        "membership:caller",
        &target,
        &claim,
        None,
    )
    .unwrap();
    assert!(unbounded.timeout_unbounded);
    assert_eq!(unbounded.timeout_ms, Some(0));
    assert_eq!(unbounded.task_type.as_deref(), Some("frontend"));
}

fn create_test_conversation(
    store: &ConversationStore,
    providers: &[&str],
) -> (lico_conversation::Conversation, BTreeMap<String, String>) {
    let owner = Principal {
        id: "human:owner".into(),
        kind: PrincipalKind::Human,
        display_name: "Owner".into(),
        agent_id: None,
        created_at_unix_ms: 1,
    };
    let members = providers
        .iter()
        .map(|provider| {
            (
                Principal {
                    id: format!("agent:{provider}"),
                    kind: PrincipalKind::Agent,
                    display_name: (*provider).into(),
                    agent_id: Some((*provider).into()),
                    created_at_unix_ms: 1,
                },
                MembershipAccess::Member,
            )
        })
        .collect::<Vec<_>>();
    let conversation = store
        .create_conversation_with_members("TestConversation", owner, &members)
        .unwrap();
    let by_provider = conversation
        .memberships
        .iter()
        .filter_map(|membership| {
            membership
                .principal
                .agent_id
                .as_deref()
                .map(|provider| (provider.to_owned(), membership.id.clone()))
        })
        .collect::<BTreeMap<_, _>>();
    (conversation, by_provider)
}

#[path = "tests_dispatch_authority.rs"]
mod dispatch_authority;

#[path = "tests_session_admission.rs"]
mod session_admission;

#[path = "tests_session_identity.rs"]
mod session_identity;

#[path = "tests_tool_contract.rs"]
mod tool_contract;
