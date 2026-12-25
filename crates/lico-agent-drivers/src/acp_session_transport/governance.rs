//! Per-dispatch approval authority and the shared, single-writer ACP decision queue.

use crate::ProtocolPermissionRequest;
use crate::acp_driver_runtime::parser_port::GovernedPermissionReader;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::Arc;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApprovalKey {
    pub run_id: String,
    pub turn_id: String,
    pub session_id: String,
    pub request_id: Value,
    pub action_digest: [u8; 32],
}

#[derive(Clone, Debug)]
pub struct SafeApproval {
    pub display_summary: String,
    pub requested_tools: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    AllowOnce,
    Deny,
    Defer,
}

#[derive(Debug)]
pub struct ApprovalError;

pub trait PendingDecision: Send {
    /// Nonblocking. Defer keeps the question parked, never authorizes it.
    fn poll(&mut self, key: &ApprovalKey) -> Decision;
}

pub trait ApprovalBroker: Send + Sync {
    /// Submit without waiting for review or human interaction.
    fn submit(
        &self,
        key: &ApprovalKey,
        input: SafeApproval,
    ) -> Result<Box<dyn PendingDecision>, ApprovalError>;
    fn abandon(&self, key: &ApprovalKey);
}

struct Binding {
    run: String,
    broker: Arc<dyn ApprovalBroker>,
    reader: Option<GovernedPermissionReader>,
}

thread_local! {
    // Matches the synchronous dispatch and its thread-local private event sink.
    // An RPC parameter alone must never be able to install a broker.
    static BINDING: RefCell<Option<Binding>> = const { RefCell::new(None) };
}

pub fn with_broker<T>(
    run_id: &str,
    broker: Arc<dyn ApprovalBroker>,
    reader: Option<GovernedPermissionReader>,
    dispatch: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<Binding>);
    impl Drop for Restore {
        fn drop(&mut self) {
            BINDING.replace(self.0.take());
        }
    }
    let _guard = Restore(BINDING.replace(Some(Binding {
        run: run_id.to_owned(),
        broker,
        reader,
    })));
    dispatch()
}

pub(crate) fn run_id(params: &Value) -> Option<String> {
    (params["prismGoverned"] == true)
        .then(|| params["prismRunId"].as_str().unwrap_or_default().to_owned())
}

/// Governed Prism run identifier when `params["prismGoverned"] == true`.
pub fn governed_run_id(params: &Value) -> Option<String> {
    run_id(params)
}

/// RAII handle for a non-ACP vendor driver submitting an approval request to
/// the active thread-local Prism [`ApprovalBroker`].
pub struct GovernedApproval {
    key: ApprovalKey,
    broker: Arc<dyn ApprovalBroker>,
    decision: Box<dyn PendingDecision>,
}

impl GovernedApproval {
    pub fn submit(
        run_id: &str,
        session_id: &str,
        turn_id: &str,
        request_id: Value,
        display_summary: &str,
        requested_tools: Vec<String>,
    ) -> Result<Self, ApprovalError> {
        if run_id.trim().is_empty() || turn_id.is_empty() || session_id.is_empty() {
            return Err(ApprovalError);
        }
        let broker = BINDING
            .with_borrow(|slot| {
                slot.as_ref()
                    .filter(|v| v.run == run_id)
                    .map(|v| Arc::clone(&v.broker))
            })
            .ok_or(ApprovalError)?;
        let digest_input = serde_json::to_vec(&json!({
            "runId": run_id,
            "sessionId": session_id,
            "turnId": turn_id,
            "requestId": &request_id,
            "displaySummary": display_summary,
            "requestedTools": &requested_tools,
        }))
        .map_err(|_| ApprovalError)?;
        let key = ApprovalKey {
            run_id: run_id.to_owned(),
            turn_id: turn_id.to_owned(),
            session_id: session_id.to_owned(),
            request_id,
            action_digest: Sha256::digest(&digest_input).into(),
        };
        let decision = broker.submit(
            &key,
            SafeApproval {
                display_summary: display_summary.to_owned(),
                requested_tools,
            },
        )?;
        Ok(Self {
            key,
            broker,
            decision,
        })
    }

    pub fn poll(&mut self) -> Decision {
        self.decision.poll(&self.key)
    }
}

impl Drop for GovernedApproval {
    fn drop(&mut self) {
        self.broker.abandon(&self.key);
    }
}

pub(crate) fn permission_facts(
    run: &str,
    driver: &str,
    frame: &Value,
) -> Option<ProtocolPermissionRequest> {
    let reader = BINDING.with_borrow(|slot| slot.as_ref().filter(|v| v.run == run)?.reader)?;
    reader(driver, frame)
}

struct Pending {
    key: ApprovalKey,
    broker: Arc<dyn ApprovalBroker>,
    decision: Box<dyn PendingDecision>,
    option: String,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.broker.abandon(&self.key);
    }
}

#[derive(Default)]
pub(crate) struct Approvals {
    pending: Vec<Pending>,
    seen: HashSet<String>,
}

impl Approvals {
    pub(crate) fn submit(
        &mut self,
        run: &str,
        turn: &str,
        session: &str,
        request: ProtocolPermissionRequest,
        frame: &[u8],
        cancelled: bool,
    ) -> Option<Value> {
        let id = request.id;
        let valid_id = id.is_i64()
            || id.is_u64()
            || id
                .as_str()
                .is_some_and(|v| !v.is_empty() && v.len() <= 256 && !v.contains('\0'));
        if cancelled
            || !valid_id
            || run.trim().is_empty()
            || turn.is_empty()
            || session.is_empty()
            || request.session_id.as_deref() != Some(session)
            || request.method != "session/request_permission"
            || !self.seen.insert(id.to_string())
        {
            self.pending.retain(|p| p.key.request_id != id);
            return Some(denied(&id));
        }
        let Some(option) = request
            .option_id
            .filter(|v| !v.trim().is_empty() && v.len() <= 256 && !v.contains('\0'))
        else {
            return Some(denied(&id));
        };
        let Some(broker) = BINDING.with_borrow(|slot| {
            slot.as_ref()
                .filter(|v| v.run == run)
                .map(|v| Arc::clone(&v.broker))
        }) else {
            return Some(denied(&id));
        };
        let key = ApprovalKey {
            run_id: run.to_owned(),
            turn_id: turn.to_owned(),
            session_id: session.to_owned(),
            request_id: id,
            action_digest: Sha256::digest(frame).into(),
        };
        let input = SafeApproval {
            display_summary: request.display_summary,
            requested_tools: request.requested_tools,
        };
        match broker.submit(&key, input) {
            Ok(decision) => {
                self.pending.push(Pending {
                    key,
                    broker,
                    decision,
                    option,
                });
                None
            }
            Err(_) => Some(denied(&key.request_id)),
        }
    }

    pub(crate) fn drain(
        &mut self,
        cancelled: bool,
        mut write: impl FnMut(&Value) -> std::io::Result<()>,
    ) -> std::io::Result<bool> {
        let mut refused = false;
        let mut index = 0;
        while index < self.pending.len() {
            let item = &mut self.pending[index];
            let decision = if cancelled {
                Decision::Deny
            } else {
                item.decision.poll(&item.key)
            };
            let response = match decision {
                Decision::Defer => {
                    index += 1;
                    continue;
                }
                Decision::Deny => {
                    refused = true;
                    denied(&item.key.request_id)
                }
                Decision::AllowOnce => json!({
                    "jsonrpc":"2.0","id":item.key.request_id,
                    "result":{"outcome":{"outcome":"selected","optionId":item.option}}
                }),
            };
            self.pending.swap_remove(index);
            write(&response)?;
        }
        Ok(refused)
    }

    pub(crate) fn is_pending(&self) -> bool {
        !self.pending.is_empty()
    }
}

fn denied(id: &Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"cancelled"}}})
}
