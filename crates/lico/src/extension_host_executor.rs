//! L3 host-side `HostAgentExecutor` adapter wired into `lico-extensions-host`.
//!
//! Keeps `lico-extensions-host` strictly decoupled from Lico core's conversation
//! store, Telostate governance triad, and Agent dispatch lane.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use lico_application::ApplicationFailure;
use lico_conversation::ConversationStore;
use lico_conversation::governance::{
    ConditionInput, CreateTriadRequest, PatchWorkingRequest, RecordEvidenceRequest,
};
use lico_extension_contracts::host_bridge::{
    HostAgentCancelRequest, HostAgentExecuteRequest, HostAgentExecuteResult, HostSandboxMode,
};
use lico_extensions_host::extension_host::HostAgentExecutor;
use lico_foundation::platform::paths::{selected_data_home, set_portable_data_dir_override};
use serde_json::{Value, json};

const STAGE: &str = "extension/host-bridge";

fn refusal(code: &str) -> ApplicationFailure {
    ApplicationFailure::permanent(code, STAGE).with_component("extension_host")
}

/// Production executor routing `host.agent.execute` through
/// `Virtual-Agent 0.2 + AwP 0.3 + Telostate <S0,St,S*> + AgentOps-Runtime`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CoreHostAgentExecutor;

impl HostAgentExecutor for CoreHostAgentExecutor {
    fn execute(
        &self,
        data_home: &Path,
        package_id: &str,
        request: &HostAgentExecuteRequest,
    ) -> Result<HostAgentExecuteResult, ApplicationFailure> {
        request.validate()?;
        let workspace = Path::new(&request.workspace_path);
        if !workspace.is_dir() {
            return Err(refusal("host_agent_workspace_unavailable").with_field("workspacePath"));
        }

        let _home_guard = ScopedDataHomeOverride::enter(data_home);
        let _ = crate::install_environment_ports();
        crate::agent_port::install();

        let before_head = git_rev_parse(workspace, "HEAD");
        let session_id = format!("hb-{}", uuid::Uuid::new_v4().simple());
        let telos_id = format!("host-bridge:{package_id}:{session_id}");

        let store = ConversationStore::open(data_home)
            .map_err(|err| refusal("host_agent_store_unavailable").with_field(err.to_string()))?;
        let gov = store.governance().map_err(|err| {
            refusal("host_agent_governance_unavailable").with_field(err.to_string())
        })?;

        let origin_summary = request
            .origin_s0
            .clone()
            .unwrap_or_else(|| format!("Host bridge turn in {}", request.workspace_path));
        let objective = request
            .telos_s_star
            .clone()
            .unwrap_or_else(|| truncate_summary(&request.prompt, 240));

        gov.create_triad(CreateTriadRequest {
            telos_id: telos_id.clone(),
            origin_summary,
            baseline_ref: before_head,
            invariants: vec!["Governed host-bridge execution boundary".to_owned()],
            objective,
            conditions: vec![ConditionInput {
                condition_id: "agent-execution".to_owned(),
                description: "Governed agent turn settled".to_owned(),
            }],
            initial_focus: Some(format!("Executing {package_id} host.agent.execute")),
            max_working_slots: Some(8),
        })
        .map_err(|err| refusal("host_agent_telos_init_failed").with_field(err.to_string()))?;

        let mut working_slots = BTreeMap::new();
        working_slots.insert("pluginId".to_owned(), package_id.to_owned());
        working_slots.insert("workspacePath".to_owned(), request.workspace_path.clone());
        working_slots.insert(
            "sandboxMode".to_owned(),
            sandbox_mode_wire(request.sandbox_mode).to_owned(),
        );
        if let Some(role) = &request.role_profile {
            working_slots.insert("roleProfile".to_owned(), role.clone());
        }
        let _ = gov.patch_working(PatchWorkingRequest {
            telos_id: telos_id.clone(),
            focus: Some(format!("Dispatching {package_id} agent turn")),
            set_blocker: None,
            put_slots: working_slots,
            drop_slots: Vec::new(),
        });

        let dispatch_params = build_agent_turn_params(data_home, request);
        let turn_result = crate::send_agent_turn(&dispatch_params);

        match turn_result {
            Ok(response) => {
                let ok = response.get("ok").and_then(Value::as_bool).unwrap_or(false);
                let resolved_session = response
                    .get("nativeSessionId")
                    .or_else(|| response.get("sessionId"))
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or(&session_id)
                    .to_owned();
                let (fallback_from_agent, fallback_to_agent) = extract_failover_agents(&response);
                let head_sha = git_rev_parse(workspace, "HEAD");
                let tree_sha = git_rev_parse(workspace, "HEAD^{tree}");
                let output_summary = if ok {
                    truncate_summary(
                        response
                            .get("output")
                            .and_then(Value::as_str)
                            .unwrap_or("completed"),
                        4096,
                    )
                } else {
                    truncate_summary(
                        response["error"]["message"]
                            .as_str()
                            .or_else(|| response["error"]["code"].as_str())
                            .unwrap_or("agent execution failed"),
                        4096,
                    )
                };
                let verify_head = head_sha.as_deref().unwrap_or("no-git");
                let verify_status = if ok { "pass" } else { "fail" };
                if let Ok(verification) = gov.record_verification(
                    &telos_id,
                    "host.agent.execute",
                    verify_head,
                    verify_status,
                    None,
                ) && ok
                    && let Some(artifact) = verification.artifact
                {
                    let _ = gov.record_evidence(RecordEvidenceRequest {
                        telos_id: telos_id.clone(),
                        condition_id: "agent-execution".to_owned(),
                        evidence_ref: artifact,
                        evidence_digest: verification.sha256,
                    });
                    let _ = gov.try_close_governed_triad(
                        &telos_id,
                        None,
                        head_sha.as_deref(),
                        false,
                        None,
                    );
                } else if !ok {
                    let _ = gov.patch_working(PatchWorkingRequest {
                        telos_id: telos_id.clone(),
                        focus: Some("host.agent.execute failed".to_owned()),
                        set_blocker: Some(Some(output_summary.clone())),
                        put_slots: BTreeMap::new(),
                        drop_slots: Vec::new(),
                    });
                }

                Ok(HostAgentExecuteResult {
                    session_id: resolved_session,
                    exit_code: if ok { 0 } else { 1 },
                    head_sha,
                    tree_sha,
                    output_summary,
                    fallback_from_agent,
                    fallback_to_agent,
                })
            }
            Err(err) => {
                let _ =
                    gov.record_verification(&telos_id, "host.agent.execute", "error", "fail", None);
                let _ = gov.patch_working(PatchWorkingRequest {
                    telos_id,
                    focus: Some("host.agent.execute dispatch refused".to_owned()),
                    set_blocker: Some(Some(err.to_string())),
                    put_slots: BTreeMap::new(),
                    drop_slots: Vec::new(),
                });
                Err(refusal("host_agent_execute_failed")
                    .with_field("agent")
                    .with_presentation_arg("detail", &err.to_string()))
            }
        }
    }

    fn cancel(
        &self,
        data_home: &Path,
        _package_id: &str,
        request: &HostAgentCancelRequest,
    ) -> Result<Value, ApplicationFailure> {
        request.validate()?;
        let _home_guard = ScopedDataHomeOverride::enter(data_home);
        let _ = crate::install_environment_ports();
        crate::agent_port::install();
        match crate::cancel_agent_turn(&json!({ "sessionId": request.session_id })) {
            Ok(outcome) => Ok(json!({ "cancelled": true, "outcome": outcome })),
            Err(_) => Ok(json!({ "cancelled": false })),
        }
    }
}

fn build_agent_turn_params(data_home: &Path, request: &HostAgentExecuteRequest) -> Value {
    let mut params = serde_json::Map::new();
    params.insert("text".to_owned(), json!(request.prompt));
    params.insert("cwd".to_owned(), json!(request.workspace_path));
    params.insert(
        "timeoutMs".to_owned(),
        json!(request.timeout_ms.unwrap_or(120_000)),
    );
    let (sandbox, permission_mode) = match request.sandbox_mode {
        HostSandboxMode::ReadOnly => ("read-only", "plan"),
        HostSandboxMode::WorkspaceWrite => ("workspace-write", "acceptEdits"),
        HostSandboxMode::FullAccess => ("danger-full-access", "bypassPermissions"),
    };
    params.insert("sandbox".to_owned(), json!(sandbox));
    params.insert("permissionMode".to_owned(), json!(permission_mode));

    let va_root = data_home.join("virtual-agent");
    let va_doc = lico_a4aa_bridge::profile_custody::virtual_agent::Store::open(&va_root)
        .ok()
        .and_then(|store| store.load().ok());

    if let Some(role) = request.role_profile.as_deref() {
        if lico_a4aa_bridge::profile_custody::parse_virtual_selector(role).is_some() {
            params.insert("virtualAgentSelector".to_owned(), json!(role));
        } else if va_doc
            .as_ref()
            .is_some_and(|doc| doc.bindings.contains_key(role))
        {
            params.insert("virtualAgentBinding".to_owned(), json!(role));
        } else if va_doc
            .as_ref()
            .is_some_and(|doc| doc.profiles.contains_key(role))
        {
            params.insert("virtualAgentProfile".to_owned(), json!(role));
        } else {
            params.insert("agent".to_owned(), json!(role));
        }
    } else if let Some(doc) = va_doc {
        if doc.bindings.contains_key("default") {
            params.insert("virtualAgentBinding".to_owned(), json!("default"));
        } else if let Some(first_binding) = doc.bindings.keys().next() {
            params.insert("virtualAgentBinding".to_owned(), json!(first_binding));
        } else if let Some(first_profile) = doc.profiles.keys().next() {
            params.insert("virtualAgentProfile".to_owned(), json!(first_profile));
        } else {
            params.insert("agent".to_owned(), json!("codex"));
        }
    } else {
        params.insert("agent".to_owned(), json!("codex"));
    }

    Value::Object(params)
}

fn sandbox_mode_wire(mode: HostSandboxMode) -> &'static str {
    match mode {
        HostSandboxMode::ReadOnly => "read-only",
        HostSandboxMode::WorkspaceWrite => "workspace-write",
        HostSandboxMode::FullAccess => "full-access",
    }
}

fn extract_failover_agents(response: &Value) -> (Option<String>, Option<String>) {
    let active_agent = response.get("agentId").and_then(Value::as_str);
    if let Some(depleted) = response
        .get("quotaFailover")
        .and_then(|qf| qf.get("depletedWindows"))
        .and_then(Value::as_array)
        && let Some(first) = depleted.first()
        && let Some(from) = first.get("agentId").and_then(Value::as_str)
        && active_agent.is_some_and(|to| to != from)
    {
        return (Some(from.to_owned()), active_agent.map(str::to_owned));
    }
    (None, None)
}

fn git_rev_parse(workspace: &Path, rev: &str) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["rev-parse", "--verify", rev])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!sha.is_empty()).then_some(sha)
}

fn truncate_summary(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

struct ScopedDataHomeOverride {
    previous: Option<PathBuf>,
    applied: bool,
}

impl ScopedDataHomeOverride {
    fn enter(data_home: &Path) -> Self {
        let already_selected = selected_data_home()
            .ok()
            .is_some_and(|selection| selection.path == data_home);
        if already_selected {
            Self {
                previous: None,
                applied: false,
            }
        } else {
            let previous = set_portable_data_dir_override(Some(data_home.to_path_buf()));
            Self {
                previous,
                applied: true,
            }
        }
    }
}

impl Drop for ScopedDataHomeOverride {
    fn drop(&mut self) {
        if self.applied {
            set_portable_data_dir_override(self.previous.take());
        }
    }
}
