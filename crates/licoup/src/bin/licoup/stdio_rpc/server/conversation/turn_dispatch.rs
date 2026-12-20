use super::*;

impl PersistentConversationRuntime {
    /// Keep an opened turn's admitted session stable until it settles. The
    /// store binding may be updated by another lifecycle observer between
    /// open and run; the handle is the authority for this already-admitted
    /// dispatch.
    pub(super) fn params_for_turn(&self, turn: &Arc<PersistentTurn>, params: &Value) -> Value {
        let mut resolved = params.clone();
        let session_id = turn.session_id.lock().expect("turn session lock").clone();
        let has_session = resolved
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .is_some();
        if !has_session
            && !session_id.trim().is_empty()
            && let Some(object) = resolved.as_object_mut()
        {
            object.insert("sessionId".to_owned(), Value::String(session_id));
        }
        self.resolve_dispatch_params(&resolved)
    }

    fn member_admission(&self, member: &str) -> Arc<Mutex<()>> {
        let mut locks = self
            .inner
            .member_admissions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(lock) = locks.get(member).and_then(Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = Arc::new(Mutex::new(()));
        locks.insert(member.to_owned(), Arc::downgrade(&lock));
        lock
    }

    pub(super) fn begin_with(
        &self,
        params: &Value,
        admission: PersistentTurnAdmission,
    ) -> std::result::Result<Arc<PersistentTurn>, ClientError> {
        let (Some(room), Some(member)) = (
            params["conversationId"].as_str(),
            params["membershipId"].as_str(),
        ) else {
            return self.register_turn(params, admission);
        };
        let lock = self.member_admission(member);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.live_turn_for_membership(member)
            || !self
                .inner
                .store
                .runtime_member_idle(room, member, params["dispatchId"].as_str())
                .map_err(|_| stdio_rpc_client_error("conversation_persistence_failed"))?
        {
            return Err(stdio_rpc_client_error("conversation_membership_busy"));
        }
        self.register_turn(params, admission)
    }

    fn register_turn(
        &self,
        params: &Value,
        admission: PersistentTurnAdmission,
    ) -> std::result::Result<Arc<PersistentTurn>, ClientError> {
        if self.is_host_stop_requested() {
            return Err(stdio_rpc_client_error("conversation_host_shutting_down"));
        }
        let params = self.resolve_dispatch_params(params);
        let agent_id = params
            .get("agent")
            .or_else(|| params.get("agentId"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        let text = params
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut turns = self.inner.turns.lock().expect("turn registry lock");
        if turns.len() >= MAX_TRACKED_TURNS {
            let completed = turns
                .iter()
                .find(|(_, turn)| {
                    turn.state
                        .lock()
                        .is_ok_and(|state| state.terminal.is_some())
                })
                .map(|(handle, _)| handle.clone());
            if let Some(completed) = completed {
                turns.remove(&completed);
            } else {
                return Err(stdio_rpc_client_error("conversation_capacity_exhausted"));
            }
        }
        let scope = self
            .inner
            .store
            .prepare_runtime_dispatch(
                agent_id,
                session_id,
                text,
                params.get("conversationId").and_then(Value::as_str),
                params.get("membershipId").and_then(Value::as_str),
                params.get("causationId").and_then(Value::as_str),
                params.get("dispatchId").and_then(Value::as_str),
            )
            .map_err(|_| stdio_rpc_client_error("conversation_persistence_failed"))?;
        let continuity_kind = admission.continuity_kind(&params);
        let admitted_assistant_turn = admission.admits_assistant_turn(&params);
        let store = &self.inner.store;
        if store.record_runtime_request(&scope, &params).is_err()
            || (admitted_assistant_turn
                && store
                    .admit_runtime_response_mode(&scope, TRUSTED_RESPONSE_MODE_ASSISTANT_TURN)
                    .is_err())
        {
            // The dispatch already exists, but there is no registered turn
            // whose eventual settlement could release this membership.
            let _ = store.finish_runtime_dispatch(
                &scope,
                &json!({"ok": false, "code": "conversation_persistence_failed"}),
                DispatchState::Failed,
                Some("conversation_persistence_failed"),
            );
            return Err(stdio_rpc_client_error("conversation_persistence_failed"));
        }
        let turn = Arc::new(PersistentTurn {
            scope: scope.clone(),
            agent_id: agent_id.to_owned(),
            session_id: Mutex::new(session_id.to_owned()),
            turn_id: Mutex::new(String::new()),
            state: Mutex::new(PersistentTurnState::default()),
            cancel_requested: AtomicBool::new(false),
            changed: Condvar::new(),
            store: self.inner.store.clone(),
            cache_budget: self.inner.cache_budget,
            runtime: Arc::downgrade(&self.inner),
            continuity_kind,
            admitted_assistant_turn,
        });
        turns.insert(scope.dispatch_id.clone(), Arc::clone(&turn));
        self.inner.turns_changed.notify_all();
        // Only a claimed dispatch with a finite resolved timeout gets a
        // settlement watchdog. A zero resolved timeout is unbounded, and an
        // ordinary unclaimed dispatch never registers one.
        let timeout_ms =
            licoup::domain::dispatch_timeout_policy::resolve_dispatch_timeout(&params).unwrap_or(0);
        if timeout_ms > 0
            && matches!(
                self.inner.store.subagent_claim(&scope.dispatch_id),
                Ok(Some(_))
            )
        {
            let deadline_unix_ms = unix_now_ms().saturating_add(timeout_ms as i64);
            let _ = self
                .inner
                .store
                .set_subagent_watchdog_deadline(&scope.dispatch_id, deadline_unix_ms);
            self.register_subagent_watchdog(
                scope.dispatch_id.clone(),
                Duration::from_millis(timeout_ms),
            );
        }
        Ok(turn)
    }

    pub(super) fn turn(&self, handle: &str) -> Option<Arc<PersistentTurn>> {
        self.inner.turns.lock().ok()?.get(handle).cloned()
    }

    #[cfg(test)]
    pub(crate) fn live_message_texts(&self, handle: &str) -> Vec<String> {
        let Some(turn) = self.turn(handle) else {
            return Vec::new();
        };
        let Ok(state) = turn.state.lock() else {
            return Vec::new();
        };
        state
            .cache
            .iter()
            .filter_map(|frame| {
                let kind = frame.event.get("event").and_then(Value::as_str)?;
                if kind != "agent.message.chunk" && kind != "agent.message.completed" {
                    return None;
                }
                frame
                    .event
                    .pointer("/payload/text")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn evict_turn_cache(&self, handle: &str) {
        if let Some(turn) = self.turn(handle)
            && let Ok(mut state) = turn.state.lock()
        {
            state.cache.clear();
            state.cache_bytes = 0;
        }
    }

    #[cfg(test)]
    pub(crate) fn public_terminal(&self, handle: &str) -> Option<(bool, Value)> {
        let turn = self.turn(handle)?;
        let terminal = stored_public_terminal(&turn)?;
        Some((terminal.ok, terminal.payload))
    }

    #[cfg(test)]
    pub(crate) fn turn_high_water(&self, handle: &str) -> Option<u64> {
        Some(self.turn(handle)?.state.lock().ok()?.high_water)
    }

    pub(in super::super) fn scoped_control_params(
        &self,
        params: &Value,
    ) -> std::result::Result<Value, ClientError> {
        let handle = params
            .get("turnHandle")
            .and_then(Value::as_str)
            .filter(|value| valid_turn_handle(value))
            .ok_or_else(|| stdio_rpc_client_error("invalid_turn_handle"))?;
        let conversation_id = params
            .get("conversationId")
            .and_then(Value::as_str)
            .filter(|value| valid_turn_handle(value))
            .ok_or_else(|| stdio_rpc_client_error("invalid_conversation_scope"))?;
        let turn = self
            .turn(handle)
            .ok_or_else(|| stdio_rpc_client_error("turn_not_found"))?;
        if turn.scope.conversation_id != conversation_id {
            return Err(stdio_rpc_client_error("turn_scope_mismatch"));
        }
        if turn
            .state
            .lock()
            .map_err(|_| stdio_rpc_client_error("turn_unavailable"))?
            .terminal
            .is_some()
        {
            return Err(stdio_rpc_client_error("turn_not_active"));
        }
        if params
            .get("agent")
            .or_else(|| params.get("agentId"))
            .and_then(Value::as_str)
            .is_some_and(|agent| agent.trim() != turn.agent_id)
        {
            return Err(stdio_rpc_client_error("turn_scope_mismatch"));
        }
        let mut resolved = params.clone();
        let object = resolved
            .as_object_mut()
            .ok_or_else(|| stdio_rpc_client_error("invalid_params"))?;
        object.insert("agent".to_owned(), Value::String(turn.agent_id.clone()));
        object.insert(
            "sessionId".to_owned(),
            Value::String(turn.session_id.lock().expect("turn session lock").clone()),
        );
        let turn_id = turn.turn_id.lock().expect("turn id lock").clone();
        if !turn_id.is_empty() {
            object.insert("turnId".to_owned(), Value::String(turn_id));
        }
        Ok(resolved)
    }

    /// Bind cancellation to the persistent turn immediately. Native session
    /// discovery may finish after dispatch acceptance, so an early request is
    /// retained and retried from the next committed runtime frame instead of
    /// racing an empty session identity.
    pub(in super::super) fn request_cancel(
        &self,
        params: &Value,
    ) -> std::result::Result<Value, ClientError> {
        let resolved = self.scoped_control_params(params)?;
        let handle = resolved
            .get("turnHandle")
            .and_then(Value::as_str)
            .ok_or_else(|| stdio_rpc_client_error("invalid_turn_handle"))?;
        let turn = self
            .turn(handle)
            .ok_or_else(|| stdio_rpc_client_error("turn_not_found"))?;
        turn.cancel_requested.store(true, Ordering::Release);
        Ok(Self::attempt_deferred_cancel(&turn).unwrap_or_else(|| {
            json!({
                "ok": true,
                "status": "cancel_requested",
                "turnHandle": turn.scope.dispatch_id,
            })
        }))
    }

    /// Cancel one already-open turn by its handle for the workflow drive. The
    /// handle resolves its own conversation scope, so the drive can never
    /// retarget another turn, and a turn with no live owner reports that fact
    /// instead of an assumed stop.
    pub(crate) fn cancel_opened_turn(
        &self,
        handle: &str,
    ) -> licoup::domain::workflow_runtime::TurnCancelDisposition {
        use licoup::domain::workflow_runtime::TurnCancelDisposition;
        let Some(turn) = self.turn(handle) else {
            return TurnCancelDisposition::Unavailable;
        };
        let settled = turn
            .state
            .lock()
            .map(|state| state.terminal.is_some())
            .unwrap_or(true);
        if settled {
            return TurnCancelDisposition::NoActiveTurn;
        }
        let params = json!({
            "turnHandle": turn.scope.dispatch_id,
            "conversationId": turn.scope.conversation_id,
            "agent": turn.agent_id,
        });
        match self.request_cancel(&params) {
            Ok(response) => match response.get("ok").and_then(Value::as_bool) {
                Some(true) => TurnCancelDisposition::Accepted,
                _ => match response.get("status").and_then(Value::as_str) {
                    Some("not_active") => TurnCancelDisposition::NoActiveTurn,
                    _ => TurnCancelDisposition::Unavailable,
                },
            },
            Err(_) => TurnCancelDisposition::Unavailable,
        }
    }

    pub(super) fn attempt_deferred_cancel(turn: &Arc<PersistentTurn>) -> Option<Value> {
        if turn
            .cancel_requested
            .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return None;
        }
        let session_id = turn.session_id.lock().ok()?.clone();
        if session_id.is_empty() {
            turn.cancel_requested.store(true, Ordering::Release);
            return None;
        }
        let turn_id = turn.turn_id.lock().ok()?.clone();
        let mut cancel_params = json!({
            "agent": turn.agent_id.as_str(),
            "sessionId": session_id,
        });
        if !turn_id.is_empty() {
            cancel_params["turnId"] = json!(turn_id);
        }
        let response = match licoup::cancel_agent_turn(&cancel_params) {
            Ok(response) => response,
            Err(_) => {
                turn.cancel_requested.store(true, Ordering::Release);
                return None;
            }
        };
        if response.get("ok").and_then(Value::as_bool) == Some(true) {
            return Some(response);
        }
        turn.cancel_requested.store(true, Ordering::Release);
        None
    }

    /// Open one Membership-scoped dispatch: register the PersistentTurn and
    /// commit its Conversation facts before any native work starts. The
    /// returned handle is the dispatch identity the caller attaches or runs.
    pub(crate) fn open_turn(
        &self,
        params: &Value,
    ) -> std::result::Result<String, RuntimeAdapterError> {
        self.open_turn_with(params, PersistentTurnAdmission::Public)
    }

    pub(crate) fn open_admitted_turn(
        &self,
        params: &Value,
    ) -> std::result::Result<String, RuntimeAdapterError> {
        self.open_turn_with(params, PersistentTurnAdmission::Host)
    }

    pub(super) fn open_turn_with(
        &self,
        params: &Value,
        admission: PersistentTurnAdmission,
    ) -> std::result::Result<String, RuntimeAdapterError> {
        let turn = self.begin_accepted(params, admission)?;
        Ok(turn.scope.dispatch_id.clone())
    }

    /// Run one previously opened turn to its terminal state. Registration is
    /// never repeated here; an unknown handle fails closed.
    pub(crate) fn run_open_turn(
        &self,
        handle: &str,
        params: &Value,
        portable_data_dir: Option<PathBuf>,
    ) -> std::result::Result<Value, RuntimeAdapterError> {
        let Some(turn) = self.turn(handle) else {
            return Err(RuntimeAdapterError::ConversationDispatchFailed);
        };
        self.run_started_turn(turn, params, portable_data_dir)
    }

    /// Settle one opened turn that will never run. The dispatch completion
    /// authority writes the terminal state with a typed abandonment code so a
    /// registered entry turn can never linger as active.
    pub(crate) fn abandon_turn(&self, handle: &str) {
        let Some(turn) = self.turn(handle) else {
            return;
        };
        let settled = turn
            .state
            .lock()
            .map(|state| state.terminal.is_some())
            .unwrap_or(true);
        if settled {
            return;
        }
        let terminal = PersistentTerminal {
            ok: false,
            payload: json!({
                "ok": false,
                "error": {
                    "code": "conversation_dispatch_failed",
                    "stage": "conversation/dispatch",
                }
            }),
        };
        if Self::finish(&turn, terminal.clone()).is_err() {
            Self::force_terminal(&turn, terminal);
        }
    }

    /// Begin a Membership-scoped PersistentTurn and return immediately so the
    /// caller can attach. Drive continues on a host thread with the same sink
    /// as a blocking open-plus-run turn.
    pub(crate) fn start_background(
        &self,
        params: &Value,
        portable_data_dir: Option<PathBuf>,
    ) -> std::result::Result<Value, RuntimeAdapterError> {
        self.start_background_with(params, portable_data_dir, PersistentTurnAdmission::Public)
    }

    pub(crate) fn start_admitted_background(
        &self,
        params: &Value,
        portable_data_dir: Option<PathBuf>,
    ) -> std::result::Result<Value, RuntimeAdapterError> {
        self.start_background_with(params, portable_data_dir, PersistentTurnAdmission::Host)
    }

    pub(super) fn start_background_with(
        &self,
        params: &Value,
        portable_data_dir: Option<PathBuf>,
        admission: PersistentTurnAdmission,
    ) -> std::result::Result<Value, RuntimeAdapterError> {
        let handle = match admission {
            PersistentTurnAdmission::Public => self.open_turn(params)?,
            PersistentTurnAdmission::Host => self.open_admitted_turn(params)?,
        };
        let Some(turn) = self.turn(&handle) else {
            self.abandon_turn(&handle);
            return Err(RuntimeAdapterError::ConversationDispatchFailed);
        };
        self.spawn_registered(turn, params, portable_data_dir)
    }

    fn spawn_registered(
        &self,
        turn: Arc<PersistentTurn>,
        params: &Value,
        portable_data_dir: Option<PathBuf>,
    ) -> std::result::Result<Value, RuntimeAdapterError> {
        let handle = turn.scope.dispatch_id.clone();
        turn.state.lock().expect("turn state lock").continuation_dir = portable_data_dir.clone();
        let receipt = json!({
            "ok": true,
            "accepted": true,
            "turnHandle": turn.scope.dispatch_id,
            "conversationId": turn.scope.conversation_id,
            "membershipId": turn.scope.membership_id,
        });
        let runtime = self.clone();
        let params = params.clone();
        if std::thread::Builder::new()
            .name("conversation-dispatch".to_owned())
            .spawn(move || {
                let _ = runtime.run_started_turn(turn, &params, portable_data_dir);
            })
            .is_err()
        {
            self.abandon_turn(&handle);
            return Err(RuntimeAdapterError::ConversationDispatchFailed);
        }
        Ok(receipt)
    }

    pub(crate) fn steer_sync(
        &self,
        params: &Value,
    ) -> std::result::Result<Value, RuntimeAdapterError> {
        let params = self
            .scoped_control_params(params)
            .map_err(|_| RuntimeAdapterError::ConversationDispatchFailed)?;
        licoup::steer_agent_turn(&params)
    }

    pub(super) fn begin_accepted(
        &self,
        params: &Value,
        admission: PersistentTurnAdmission,
    ) -> std::result::Result<Arc<PersistentTurn>, RuntimeAdapterError> {
        let turn = self
            .begin_with(params, admission)
            .map_err(|_| RuntimeAdapterError::ConversationDispatchFailed)?;
        Self::record_acceptance(&turn)?;
        Ok(turn)
    }

    fn record_acceptance(
        turn: &Arc<PersistentTurn>,
    ) -> std::result::Result<(), RuntimeAdapterError> {
        if Self::record_event(
            turn,
            json!({
                "event": "agent.turn.accepted",
                "sessionId": "",
                "turnId": "",
                "payload": {
                    "status": "accepted",
                    "lifecyclePrefix": ["submitted", "accepted"]
                }
            }),
        )
        .is_err()
        {
            persist_runtime_failure(
                turn,
                &stdio_rpc_client_error("conversation_persistence_failed"),
            );
            return Err(RuntimeAdapterError::ConversationDispatchFailed);
        }
        Ok(())
    }

    pub(super) fn run_started_turn(
        &self,
        turn: Arc<PersistentTurn>,
        params: &Value,
        portable_data_dir: Option<PathBuf>,
    ) -> std::result::Result<Value, RuntimeAdapterError> {
        let params = self.params_for_turn(&turn, params);
        turn.state.lock().expect("turn state lock").continuation_dir = portable_data_dir.clone();
        let persistence_failed = Arc::new(AtomicBool::new(false));
        let sink_failed = Arc::clone(&persistence_failed);
        let sink_turn = Arc::clone(&turn);
        licoup::platform::install_stream_sink(Box::new(move |event| {
            Self::persist_frame(&sink_turn, event, &sink_failed);
        }));
        let stream_guard = licoup::platform::StreamSinkGuard;
        let raw_observer = Self::raw_execution_observer(&turn);
        let raw_scope =
            licoup::platform::raw_execution::RawExecutionScope::enter(Some(raw_observer.clone()));
        let execution = catch_unwind(AssertUnwindSafe(|| {
            let _guard = PortableDataDirOverrideGuard::set(portable_data_dir);
            licoup::send_agent_turn(&params)
        }));
        drop(stream_guard);
        drop(raw_scope);
        Self::close_raw_execution_observer(&turn, &raw_observer);

        match execution {
            Ok(Ok(value)) => {
                if Self::finish(
                    &turn,
                    PersistentTerminal {
                        ok: true,
                        payload: value.clone(),
                    },
                )
                .is_err()
                {
                    persist_runtime_failure(
                        &turn,
                        &stdio_rpc_client_error("conversation_persistence_failed"),
                    );
                    return Err(RuntimeAdapterError::ConversationDispatchFailed);
                }
                Ok(value)
            }
            Ok(Err(error)) => {
                persist_runtime_failure(
                    &turn,
                    &licoup::platform::runtime_adapters::client_error::client_error(&error),
                );
                Err(error)
            }
            Err(_) => {
                persist_runtime_failure(
                    &turn,
                    &stdio_rpc_client_error(if persistence_failed.load(Ordering::Acquire) {
                        "conversation_persistence_failed"
                    } else {
                        "command_panicked"
                    }),
                );
                Err(RuntimeAdapterError::ConversationDispatchFailed)
            }
        }
    }

    pub(crate) fn kick_prism_wakes(
        &self,
        conversation_id: &str,
        assistant_id: &str,
        portable_data_dir: Option<PathBuf>,
    ) {
        if let Some(root) = &portable_data_dir {
            self.inner.prism_root.get_or_init(|| root.clone());
        }
        self.start_next_boundary_turn(conversation_id, assistant_id, portable_data_dir);
    }

    pub(crate) fn recover_prism_wakes(&self, portable_data_dir: Option<PathBuf>) -> Result<()> {
        if let Some(root) = &portable_data_dir {
            self.inner.prism_root.get_or_init(|| root.clone());
        }
        for (room, assistant) in self.inner.store.reconcile_prism_wakes()? {
            self.kick_prism_wakes(&room, &assistant, portable_data_dir.clone());
        }
        Ok(())
    }

    pub(super) fn start_next_boundary_turn(
        &self,
        conversation_id: &str,
        membership_id: &str,
        portable_data_dir: Option<PathBuf>,
    ) {
        let lock = self.member_admission(membership_id);
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let store = &self.inner.store;
        while !self.is_host_stop_requested() && !self.live_turn_for_membership(membership_id) {
            let Ok(Some(context)) =
                store.claim_next_pending_direct_turn(conversation_id, membership_id)
            else {
                return;
            };
            let id = &context.turn.id;
            let Ok(wake) = store.prism_wake_notice(id) else {
                let _ = store.release_unopened_boundary_turn(id);
                return;
            };
            let Ok(params) = direct_turn_params(&context, wake.as_ref()) else {
                let diagnostic = r#"{"code":"runtime_instruction_policy_unavailable","stage":"conversation/dispatch"}"#;
                if store
                    .fail_direct_turn_unless_dispatched(id, diagnostic)
                    .is_err()
                {
                    return;
                }
                continue;
            };
            let registered = self.register_turn(&params, PersistentTurnAdmission::Host);
            let Ok(turn) = registered else {
                if wake.is_some() || self.is_host_stop_requested() {
                    let _ = store.release_unopened_boundary_turn(id);
                    return;
                }
                let diagnostic =
                    r#"{"code":"conversation_dispatch_failed","stage":"conversation/dispatch"}"#;
                if store
                    .fail_direct_turn_unless_dispatched(id, diagnostic)
                    .is_err()
                {
                    return;
                }
                continue;
            };
            let portable_data_dir = if wake.is_some() {
                self.inner.prism_root.get().cloned().or(portable_data_dir)
            } else {
                portable_data_dir
            };
            {
                let mut state = turn.state.lock().expect("turn state lock");
                state.continuation_dir = portable_data_dir.clone();
                state.prism_wake = wake.is_some();
            }
            // Acceptance failures can settle synchronously and re-enter this
            // queue. The registered live turn now owns the reservation.
            drop(guard);
            if wake.is_some() && !matches!(store.accept_prism_wake(id), Ok(true)) {
                self.abandon_turn(id);
                return;
            }
            if Self::record_acceptance(&turn).is_ok() {
                let _ = self.spawn_registered(turn, &params, portable_data_dir);
            }
            return;
        }
    }

    pub(in super::super) fn active(&self, params: &Value) -> Value {
        const MAX_CHANGE_WAIT: Duration = Duration::from_secs(2);

        let agent = params
            .get("agent")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        let session = params
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        let conversation_id = params
            .get("conversationId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        let wait = Duration::from_millis(
            params
                .get("waitForChangeMs")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .min(MAX_CHANGE_WAIT.as_millis() as u64),
        );
        let deadline = Instant::now() + wait;
        let mut turns = self.inner.turns.lock().expect("turn registry lock");
        loop {
            let active = turns
                .values()
                .filter_map(|turn| {
                    let state = turn.state.lock().ok()?;
                    if state.terminal.is_some()
                        || (!agent.is_empty() && turn.agent_id != agent)
                        || (!conversation_id.is_empty()
                            && turn.scope.conversation_id != conversation_id)
                    {
                        return None;
                    }
                    let turn_session = turn.session_id.lock().ok()?.clone();
                    if !session.is_empty() && turn_session != session {
                        return None;
                    }
                    Some(json!({
                        "turnHandle": turn.scope.dispatch_id,
                        "conversationId": turn.scope.conversation_id,
                        "membershipId": turn.scope.membership_id,
                        "agent": turn.agent_id,
                        "sessionId": turn_session,
                        "turnId": turn.turn_id.lock().ok()?.clone(),
                        "highWater": state.high_water,
                    }))
                })
                .collect::<Vec<_>>();
            if !active.is_empty() || wait.is_zero() || Instant::now() >= deadline {
                return json!({"turns": active});
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let (next, timed_out) = self
                .inner
                .turns_changed
                .wait_timeout(turns, remaining)
                .expect("turn registry lock");
            turns = next;
            if timed_out.timed_out() {
                return json!({"turns": []});
            }
        }
    }

    /// Persist one emitted turn frame through the host-facing stream sink. A
    /// SQLite write failure is recorded as a typed persistence-failure signal
    /// and the frame is dropped; the surrounding turn then settles with a
    /// `conversation_persistence_failed` error delta while the stdio frame
    /// loop keeps serving. Only interior invariants may assert; frame
    /// persistence is a store failure and must never unwind the boundary.
    pub(super) fn persist_frame(
        turn: &Arc<PersistentTurn>,
        event: Value,
        persistence_failed: &AtomicBool,
    ) {
        if Self::record_event(turn, event).is_err() {
            persistence_failed.store(true, Ordering::Release);
        }
    }

    pub(super) fn raw_execution_observer(
        turn: &Arc<PersistentTurn>,
    ) -> licoup::platform::raw_execution::RawExecutionObserver {
        let turn = Arc::clone(turn);
        licoup::platform::raw_execution::RawExecutionObserver::new(
            move |source, direction, text| {
                let mut state = turn.state.lock().expect("turn state lock");
                if state.terminal.is_some() {
                    return Ok(());
                }
                turn.store.append_runtime_local_raw_frame(
                    &turn.scope,
                    &format!("protocol.{source}.{}", direction.as_str()),
                    text,
                )?;
                state.execution_generation += 1;
                turn.changed.notify_all();
                Ok(())
            },
        )
    }
}
