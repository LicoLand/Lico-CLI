use super::*;

impl PersistentConversationRuntime {
    pub(super) fn close_raw_execution_observer(
        turn: &Arc<PersistentTurn>,
        observer: &licoup::platform::raw_execution::RawExecutionObserver,
    ) {
        observer.close();
        turn.state
            .lock()
            .expect("turn state lock")
            .raw_capture_failed |= observer.had_failure();
    }

    pub(super) fn record_event(
        turn: &Arc<PersistentTurn>,
        mut event: Value,
    ) -> licoup::domain::client_conversation::StoreResult<Value> {
        Self::record_native_provenance(turn, &event, false)?;
        if let Some(session_id) = event.get("sessionId").and_then(Value::as_str)
            && !session_id.trim().is_empty()
        {
            *turn.session_id.lock().expect("turn session lock") = session_id.trim().to_owned();
        }
        if let Some(turn_id) = event.get("turnId").and_then(Value::as_str)
            && !turn_id.trim().is_empty()
        {
            let bound = turn_id.trim().to_owned();
            *turn.turn_id.lock().expect("turn id lock") = bound.clone();
            if let Some(inner) = turn.runtime.upgrade()
                && let Some(observer) = inner
                    .live_turn_observer
                    .lock()
                    .ok()
                    .and_then(|guard| guard.clone())
            {
                observer(
                    &turn.scope.conversation_id,
                    &turn.scope.membership_id,
                    &turn.scope.dispatch_id,
                    &bound,
                );
            }
        }
        if let Some(object) = event.as_object_mut() {
            object.insert(
                "turnHandle".to_owned(),
                Value::String(turn.scope.dispatch_id.clone()),
            );
            object.insert(
                "conversationId".to_owned(),
                Value::String(turn.scope.conversation_id.clone()),
            );
            object.insert(
                "membershipId".to_owned(),
                Value::String(turn.scope.membership_id.clone()),
            );
        }
        if !ConversationStore::runtime_frame_commits_cursor(&event) {
            let mut state = turn.state.lock().expect("turn state lock");
            turn.store.append_runtime_local_frame(&turn.scope, &event)?;
            state.execution_generation += 1;
            let assembled = state.take_live_assembly(&event);
            turn.changed.notify_all();
            // User-speech is already a Canonical Message Event. Live observers
            // may still see the delta, but it must not occupy a replay cursor.
            let live_event = if turn.admitted_assistant_turn {
                redact_live_runtime_event_with_assembly(&event, &assembled)
            } else {
                event
            };
            drop(state);
            let _ = Self::attempt_deferred_cancel(turn);
            return Ok(live_event);
        }
        // Serialize cursor allocation through canonical persistence and the
        // disposable cache update. Computing the cursor under a short lock and
        // releasing it before the store write lets concurrent adapter emitters
        // persist the same cursor before either detects the race.
        let mut state = turn.state.lock().expect("turn state lock");
        let cursor = state.high_water + 1;
        if let Some(object) = event.as_object_mut() {
            object.insert("cursor".to_owned(), Value::from(cursor));
        }
        turn.store
            .append_runtime_frame(&turn.scope, cursor, &event)?;
        let session_id = turn.session_id.lock().expect("turn session lock").clone();
        turn.store
            .bind_runtime_session(&turn.scope, &turn.agent_id, &session_id, None, None)?;
        let assembled = state.take_live_assembly(&event);
        let live_event = if turn.admitted_assistant_turn {
            redact_live_runtime_event_with_assembly(&event, &assembled)
        } else {
            event.clone()
        };
        let encoded_bytes = serde_json::to_vec(&live_event)?.len();
        state.high_water = cursor;
        state.execution_generation += 1;
        state.cache_bytes = state.cache_bytes.saturating_add(encoded_bytes);
        state.cache.push_back(CachedFrame {
            cursor,
            encoded_bytes,
            event: live_event.clone(),
        });
        while state.cache_bytes > turn.cache_budget {
            let Some(evicted) = state.cache.pop_front() else {
                break;
            };
            state.cache_bytes = state.cache_bytes.saturating_sub(evicted.encoded_bytes);
        }
        turn.changed.notify_all();
        drop(state);
        let _ = Self::attempt_deferred_cancel(turn);
        Ok(live_event)
    }

    pub(super) fn record_native_provenance(
        turn: &Arc<PersistentTurn>,
        value: &Value,
        terminal: bool,
    ) -> Result<()> {
        let explicit_turn = value
            .get("nativeTurnId")
            .or_else(|| value.pointer("/payload/nativeTurnId"));
        // Codex's closed parser sets this result only from turn/start's
        // result.turn.id. Other adapters may use host-generated turn ids.
        let native_turn = explicit_turn
            .or_else(|| {
                (terminal
                    && value.get("driverId").and_then(Value::as_str) == Some("codex-app-server"))
                .then(|| value.get("turnId"))
                .flatten()
            })
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let reply = matches!(
            value.get("event").and_then(Value::as_str),
            Some("agent.message.chunk" | "agent.message.completed")
        );
        let message_id = reply
            .then(|| {
                value
                    .get("sourceMessageId")
                    .or_else(|| value.pointer("/payload/sourceMessageId"))
            })
            .flatten()
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        if native_turn.is_none() && message_id.is_none() {
            return Ok(());
        }
        let Some(session_id) = value
            .get("nativeSessionId")
            .or_else(|| value.get("sessionId"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return Ok(());
        };
        let mut state = turn.state.lock().expect("turn state lock");
        let keys = [("turn", native_turn), ("message", message_id)]
            .into_iter()
            .filter_map(|(kind, id)| {
                id.map(|id| (session_id.to_owned(), kind.to_owned(), id.to_owned()))
            })
            .collect::<Vec<_>>();
        if keys
            .iter()
            .all(|key| state.native_provenance_keys.contains(key))
        {
            return Ok(());
        }
        turn.store.record_native_execution_provenance(
            &turn.scope,
            &turn.agent_id,
            session_id,
            native_turn,
            message_id,
        )?;
        state.native_provenance_keys.extend(keys);
        Ok(())
    }

    pub(super) fn finish(
        turn: &Arc<PersistentTurn>,
        mut terminal: PersistentTerminal,
    ) -> Result<()> {
        Self::record_native_provenance(turn, &terminal.payload, true)?;
        // Terminal settlement is one write: serialize persistence and the
        // in-memory projection so a later observer/transport closure cannot
        // race and replace the first exact native outcome.
        let mut persistent_state = turn.state.lock().expect("turn state lock");
        if persistent_state.terminal.is_some() {
            return Ok(());
        }
        if persistent_state.raw_capture_failed {
            let failure = json!({"complete":false,"errorCode":"conversation_persistence_failed"});
            if let Some(payload) = terminal.payload.as_object_mut() {
                payload.insert("licoUpExecutionCapture".to_owned(), failure);
            } else {
                turn.store.append_runtime_local_raw_frame(
                    &turn.scope,
                    "capture.error",
                    &failure.to_string(),
                )?;
            }
        }
        let response_ok = terminal
            .payload
            .get("ok")
            .and_then(Value::as_bool)
            .unwrap_or(terminal.ok);
        let turn_status = terminal
            .payload
            .get("turnStatus")
            .or_else(|| {
                terminal
                    .payload
                    .get("error")
                    .and_then(|error| error.get("turnStatus"))
            })
            .and_then(Value::as_str);
        let state = if terminal.ok && response_ok {
            DispatchState::Completed
        } else if turn_status == Some("cancelled") {
            DispatchState::Cancelled
        } else {
            DispatchState::Failed
        };
        let error_code = (state != DispatchState::Completed)
            .then(|| {
                terminal
                    .payload
                    .get("code")
                    .or_else(|| {
                        terminal
                            .payload
                            .get("error")
                            .and_then(|error| error.get("code"))
                    })
                    .and_then(Value::as_str)
            })
            .flatten();
        if let Some(session_id) = terminal
            .payload
            .get("nativeSessionId")
            .or_else(|| terminal.payload.get("sessionId"))
            .and_then(Value::as_str)
        {
            turn.store.bind_runtime_session(
                &turn.scope,
                &turn.agent_id,
                session_id,
                terminal
                    .payload
                    .get("sourcePath")
                    .or_else(|| terminal.payload.get("conversationPath"))
                    .and_then(Value::as_str),
                terminal
                    .payload
                    .get("workingDirectory")
                    .and_then(Value::as_str),
            )?;
        }
        let persisted_state = turn.store.finish_runtime_dispatch(
            &turn.scope,
            &terminal.payload,
            state,
            error_code,
        )?;
        let mut callback_payload = terminal.payload.clone();
        if persisted_state != state {
            if turn.admitted_assistant_turn
                && state == DispatchState::Completed
                && persisted_state == DispatchState::Failed
            {
                // The Conversation store is the only authority that can
                // reject a trusted response envelope. Ordinary prose is
                // already accepted there and never reaches this branch.
                apply_admitted_validation_failure_facts(&mut callback_payload);
            } else {
                callback_payload["ok"] = json!(false);
                callback_payload["turnStatus"] = json!(persisted_state.as_str());
            }
        }
        if callback_payload
            .get("conversationId")
            .and_then(Value::as_str)
            .is_none()
        {
            callback_payload["conversationId"] = json!(turn.scope.conversation_id);
        }
        if callback_payload
            .get("membershipId")
            .and_then(Value::as_str)
            .is_none()
        {
            callback_payload["membershipId"] = json!(turn.scope.membership_id);
        }
        let settlement_causation = settlement_source_event_id(turn);
        let existing_causation = callback_payload.get("causationId").and_then(Value::as_str);
        if existing_causation.is_none() || existing_causation == Some(turn.scope.event_id.as_str())
        {
            callback_payload["causationId"] = json!(settlement_causation);
        }
        if callback_payload
            .get("dispatchId")
            .and_then(Value::as_str)
            .is_none()
        {
            callback_payload["dispatchId"] = json!(turn.scope.dispatch_id);
        }
        if callback_payload
            .get("continuityKind")
            .and_then(Value::as_str)
            .is_none()
            && let Some(kind) = turn.continuity_kind.as_deref()
        {
            callback_payload["continuityKind"] = json!(kind);
        }
        persistent_state.terminal = Some(public_persistent_terminal(
            &terminal,
            state,
            persisted_state,
            turn.admitted_assistant_turn,
        ));
        let continuation_dir = persistent_state.continuation_dir.take();
        let prism_wake = persistent_state.prism_wake;
        turn.changed.notify_all();
        drop(persistent_state);
        // The delegated PersistentTurn settled: deliver the single completion
        // signal to the caller membership. Turns without a durable subagent
        // claim — including every callback turn — never trigger a callback.
        if let Some(inner) = turn.runtime.upgrade() {
            inner.turns_changed.notify_all();
            PersistentConversationRuntime {
                inner: inner.clone(),
            }
            .notify_subagent_terminal(
                &turn.scope.dispatch_id,
                persisted_state,
                &callback_payload,
            );
            // A Prism notice is not user ingress or a continuity goal.
            if !prism_wake
                && let Some(hook) = inner
                    .settlement_hook
                    .lock()
                    .ok()
                    .and_then(|guard| guard.clone())
            {
                let _ = hook(&turn.scope.conversation_id, &callback_payload);
            }
            Self { inner }.start_next_boundary_turn(
                &turn.scope.conversation_id,
                &turn.scope.membership_id,
                continuation_dir,
            );
        }
        Ok(())
    }

    pub(super) fn rearm_persisted_watchdogs(&self) {
        let Ok(pending) = self.inner.store.pending_subagent_watchdogs() else {
            return;
        };
        let now = unix_now_ms();
        for (dispatch_id, deadline_unix_ms) in pending {
            let remaining_ms = u64::try_from(deadline_unix_ms.saturating_sub(now)).unwrap_or(0);
            self.register_subagent_watchdog(dispatch_id, Duration::from_millis(remaining_ms));
        }
    }

    /// Register one watchdog deadline for a claimed subagent dispatch and
    /// start the single watcher thread on first use. The watcher is lazily
    /// spawned so a runtime that never hosts a claimed dispatch never carries
    /// the thread; it parks on the condvar between deadlines.
    pub(super) fn register_subagent_watchdog(&self, dispatch_id: String, timeout: Duration) {
        {
            let mut registry = self
                .inner
                .subagent_watchdog
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            registry.insert(dispatch_id, Instant::now() + timeout);
        }
        self.inner.subagent_watchdog_changed.notify_all();
        if !self
            .inner
            .subagent_watchdog_spawned
            .swap(true, Ordering::AcqRel)
        {
            let inner = Arc::clone(&self.inner);
            if std::thread::Builder::new()
                .name("subagent-watchdog".to_owned())
                .spawn(move || Self::subagent_watchdog_main(inner))
                .is_err()
            {
                self.inner
                    .subagent_watchdog_spawned
                    .store(false, Ordering::Release);
            }
        }
    }

    pub(super) fn subagent_watchdog_main(inner: Arc<PersistentConversationRuntimeInner>) {
        const LIVENESS_POLL: Duration = Duration::from_secs(30);
        let mut registry = inner
            .subagent_watchdog
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        loop {
            let now = Instant::now();
            let earliest = registry.values().min().copied();
            if earliest.is_some_and(|deadline| deadline <= now) {
                let expired: Vec<String> = registry
                    .iter()
                    .filter(|(_, deadline)| **deadline <= now)
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in &expired {
                    registry.remove(id);
                }
                drop(registry);
                for id in expired {
                    Self::fire_subagent_timeout(&inner, &id);
                }
                registry = inner
                    .subagent_watchdog
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                continue;
            }
            let wait = earliest
                .map(|deadline| deadline.saturating_duration_since(now))
                .unwrap_or(LIVENESS_POLL)
                .min(LIVENESS_POLL);
            let (guard, _) = inner
                .subagent_watchdog_changed
                .wait_timeout(registry, wait)
                .unwrap_or_else(|poison| poison.into_inner());
            registry = guard;
        }
    }

    /// Timeout fallback: the deadline elapsed and the claim is still
    /// non-terminal, so the caller receives the same callback carrying the
    /// current claim state. A claim that already settled is left to the
    /// terminal-settlement callback.
    pub(super) fn fire_subagent_timeout(
        inner: &Arc<PersistentConversationRuntimeInner>,
        dispatch_id: &str,
    ) {
        let claim = match inner.store.subagent_claim(dispatch_id) {
            Ok(Some(claim)) => claim,
            _ => return,
        };
        if matches!(
            claim.state,
            SubagentDispatchClaimState::Completed
                | SubagentDispatchClaimState::Failed
                | SubagentDispatchClaimState::Cancelled
        ) {
            return;
        }
        let runtime = PersistentConversationRuntime {
            inner: Arc::clone(inner),
        };
        runtime.dispatch_subagent_callback(&claim, claim.state.as_str(), None);
    }

    /// Terminal finish path: the delegated turn settled, so notify the caller
    /// membership once and retire any pending watchdog deadline for the claim.
    pub(super) fn notify_subagent_terminal(
        &self,
        dispatch_id: &str,
        state: DispatchState,
        terminal_payload: &Value,
    ) {
        let claim = match self.inner.store.subagent_claim(dispatch_id) {
            Ok(Some(claim)) => claim,
            _ => return,
        };
        self.inner
            .subagent_watchdog
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&claim.id);
        let _ = self.inner.store.clear_subagent_watchdog_deadline(&claim.id);
        self.dispatch_subagent_callback(&claim, state.as_str(), Some(terminal_payload));
    }

    /// Dispatch the one callback turn to the caller membership through the
    /// same Membership-scoped PersistentTurn door as every other dispatch.
    /// The fired-once guard is the single-signal contract; the claim lookup
    /// upstream is the no-recursion guard because callback dispatches never
    /// carry a claim identity.
    pub(super) fn dispatch_subagent_callback(
        &self,
        claim: &SubagentDispatchClaim,
        state: &str,
        terminal_payload: Option<&Value>,
    ) {
        {
            let mut fired = self
                .inner
                .subagent_callback_fired
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if !fired.insert(claim.id.clone()) {
                return;
            }
        }
        let Some(params) = licoup::domain::subagents::subagent_callback_plan(
            &self.inner.store,
            claim,
            state,
            terminal_payload,
        ) else {
            return;
        };
        let runtime = self.clone();
        let _ = std::thread::Builder::new()
            .name("subagent-callback".to_owned())
            .spawn(move || {
                let _ = runtime.start_admitted_background(&params, None);
            });
    }

    pub(super) fn force_terminal(turn: &Arc<PersistentTurn>, terminal: PersistentTerminal) {
        let mut state = turn.state.lock().expect("turn state lock");
        if state.terminal.is_none() {
            state.terminal = Some(terminal);
            let continuation_dir = state.continuation_dir.take();
            turn.changed.notify_all();
            drop(state);
            if let Some(inner) = turn.runtime.upgrade() {
                inner.turns_changed.notify_all();
                Self { inner }.start_next_boundary_turn(
                    &turn.scope.conversation_id,
                    &turn.scope.membership_id,
                    continuation_dir,
                );
            }
        }
    }
}
