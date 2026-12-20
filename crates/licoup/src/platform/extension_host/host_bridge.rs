//! C14 (`host-bridge`) bidirectional plugin supervisor, permission ledger,
//! declarative page state store, and collaboration run projection store.
//!
//! Zero domain presets live here: every installed `.licopkg` package declaring
//! `host-bridge` (`C14`) or `licoup.ui.page-resource.v1` contributions is
//! discovered, confined, and supervised uniformly through one generic contract.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use licoup_application::ApplicationFailure;
use licoup_conversation::ConversationStore;
use licoup_conversation::governance::{
    ConditionInput, CreateTriadRequest, PatchWorkingRequest, RecordEvidenceRequest,
};
use licoup_extension_contracts::deployment::{PackageLifecycle, PackageSource};
use licoup_extension_contracts::host_bridge::{
    HostAgentCancelRequest, HostAgentExecuteRequest, HostAgentExecuteResult,
    HostCollaborationUpsertRequest, HostNotifyPostRequest, HostSandboxMode,
    MAX_PAGE_RESOURCE_BYTES, PageResourceDocument, UiActionRequest, is_safe_storage_id,
    validate_collaboration_snapshot,
};
use licoup_extension_contracts::manifest::{PackageManifest, Runtime};
use licoup_extension_contracts::profile::{self, DeclaredMethods, ExtensionProfile};
use licoup_extension_contracts::transport::{
    DEFAULT_MAX_FRAME_BYTES, JSONRPC_VERSION, MAX_LOG_LINE_BYTES,
};
use licoup_extension_contracts::ui::{Contribution, ContributionKind, PAGE_RESOURCE_V1};
use licoup_foundation::platform::paths::{
    self, selected_data_home, set_portable_data_dir_override,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::platform::extension_packages::{
    InstalledPackage, PackageStore, ensure_private_directory, now_unix_ms, read_bounded_text,
    refusal, replace_file_atomically, running_client_version, switched_on,
};

use super::HOST_CONTRACT_RANGE;
use super::isolation::{
    IsolationMode, NetworkGrant, PackagePrograms, PlatformConfinement, confinement,
};

const STAGE: &str = "extension/host-bridge";
const PERMISSIONS_DIR: &str = "extension-permissions";
const UI_STATE_DIR: &str = "extension-ui";
const COLLAB_RUNS_DIR: &str = "collaboration-runs";
const NOTICES_FILE: &str = "notices.jsonl";
const PERMISSION_RECORD_SCHEMA: &str = "licoup.extension-permissions.v1";

const MAX_PERMISSION_RECORD_BYTES: usize = 64 * 1024;
const MAX_COLLAB_RECORD_BYTES: usize = 512 * 1024;
const MAX_NOTICE_LINE_BYTES: usize = 8 * 1024;
const DEFAULT_BRIDGE_TIMEOUT_MS: u64 = 30_000;
const SHUTDOWN_GRACE: Duration = Duration::from_millis(1_500);

/// Installed UI plugin entry returned by `ui-catalog`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostBridgeCatalogPlugin {
    pub id: String,
    pub version: String,
    pub name: String,
    pub publisher: String,
    pub icon_path: String,
    pub entry: String,
    pub permissions: HostBridgeCatalogPermissions,
    pub badge_count: u32,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostBridgeCatalogPermissions {
    pub network: Vec<String>,
    pub clipboard: &'static str,
    pub capabilities: Vec<String>,
}

/// User decision persisted for one plugin capability.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionDecisionKind {
    AllowOnce,
    AllowAlways,
    Deny,
}

impl PermissionDecisionKind {
    pub fn parse(raw: &str) -> Result<Self, ApplicationFailure> {
        match raw {
            "allow-once" => Ok(Self::AllowOnce),
            "allow-always" => Ok(Self::AllowAlways),
            "deny" => Ok(Self::Deny),
            _ => {
                Err(refusal("extension_permission_decision_invalid", STAGE).with_field("decision"))
            }
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AllowOnce => "allow-once",
            Self::AllowAlways => "allow-always",
            Self::Deny => "deny",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityDecisionEntry {
    pub decision: PermissionDecisionKind,
    pub updated_at_unix_ms: i64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct PermissionLedger {
    schema_version: String,
    package_id: String,
    #[serde(default)]
    decisions: BTreeMap<String, CapabilityDecisionEntry>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionDecisionRecord {
    pub plugin_id: String,
    pub capability: String,
    pub decision: String,
    pub updated_at_unix_ms: i64,
}

/// Result of `extension-host ui-open`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostBridgeOpenOutcome {
    pub plugin_id: String,
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<PageResourceDocument>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_capability: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

impl HostBridgeOpenOutcome {
    fn ready(plugin_id: impl Into<String>, page: PageResourceDocument) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            status: "ready",
            page: Some(page),
            permission_capability: None,
            permission_detail: None,
            error_code: None,
        }
    }

    fn permission_request(
        plugin_id: impl Into<String>,
        capability: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            status: "permission_request",
            page: None,
            permission_capability: Some(capability.into()),
            permission_detail: Some(detail.into()),
            error_code: None,
        }
    }

    fn error(plugin_id: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            status: "error",
            page: None,
            permission_capability: None,
            permission_detail: None,
            error_code: Some(code.into()),
        }
    }
}

/// Result of `extension-host ui-action`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostBridgeActionOutcome {
    pub plugin_id: String,
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<PageResourceDocument>,
    pub action_result: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_capability: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

/// Result of `extension-host collaboration-runs`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CollaborationRunsOutcome {
    pub snapshot: Option<Value>,
    pub graph: Option<Value>,
    pub command_result: Option<Value>,
}

/// Governance-backed Agent execution seam invoked by `host.agent.execute`.
pub trait HostAgentExecutor: Send + Sync {
    fn execute(
        &self,
        data_home: &Path,
        package_id: &str,
        request: &HostAgentExecuteRequest,
    ) -> Result<HostAgentExecuteResult, ApplicationFailure>;

    fn cancel(
        &self,
        data_home: &Path,
        package_id: &str,
        request: &HostAgentCancelRequest,
    ) -> Result<Value, ApplicationFailure>;
}

/// Default production executor routing `host.agent.execute` through
/// `Virtual-Agent 0.2 + AwP 0.3 + Telostate <S0,St,S*> + AgentOps-Runtime`.
#[derive(Clone, Copy, Debug, Default)]
pub struct UnifiedAgentExecutor;

impl HostAgentExecutor for UnifiedAgentExecutor {
    fn execute(
        &self,
        data_home: &Path,
        package_id: &str,
        request: &HostAgentExecuteRequest,
    ) -> Result<HostAgentExecuteResult, ApplicationFailure> {
        request.validate()?;
        let workspace = Path::new(&request.workspace_path);
        if !workspace.is_dir() {
            return Err(
                refusal("host_agent_workspace_unavailable", STAGE).with_field("workspacePath")
            );
        }

        let _home_guard = ScopedDataHomeOverride::enter(data_home);
        let _ = crate::install_environment_ports();
        crate::agent_port::install();

        let before_head = git_rev_parse(workspace, "HEAD");
        let session_id = format!("hb-{}", uuid::Uuid::new_v4().simple());
        let telos_id = format!("host-bridge:{package_id}:{session_id}");

        let store = ConversationStore::open(data_home).map_err(|err| {
            refusal("host_agent_store_unavailable", STAGE).with_field(err.to_string())
        })?;
        let gov = store.governance().map_err(|err| {
            refusal("host_agent_governance_unavailable", STAGE).with_field(err.to_string())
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
        .map_err(|err| {
            refusal("host_agent_telos_init_failed", STAGE).with_field(err.to_string())
        })?;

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
                Err(refusal("host_agent_execute_failed", STAGE)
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

/// Supervisor for C14 (`host-bridge`) plugins and generic `page-resource.v1` UI state.
pub struct HostBridgeSupervisor {
    data_home: PathBuf,
    mode: Option<IsolationMode>,
    executor: Arc<dyn HostAgentExecutor>,
}

impl HostBridgeSupervisor {
    /// Open a supervisor over `data_home` using the default unified Agent executor.
    pub fn open(
        data_home: &Path,
        mode: impl Into<Option<IsolationMode>>,
    ) -> Result<Self, ApplicationFailure> {
        Self::with_executor(data_home, mode, Arc::new(UnifiedAgentExecutor))
    }

    /// Open a supervisor with a custom [`HostAgentExecutor`] (used in tests).
    pub fn with_executor(
        data_home: &Path,
        mode: impl Into<Option<IsolationMode>>,
        executor: Arc<dyn HostAgentExecutor>,
    ) -> Result<Self, ApplicationFailure> {
        if !data_home.is_absolute() {
            return Err(
                refusal("extension_data_root_must_be_absolute", STAGE).with_field("dataRoot")
            );
        }
        ensure_private_directory(data_home)?;
        let canonical = fs::canonicalize(data_home).map_err(|_| {
            refusal("extension_data_root_unavailable", STAGE).with_field("dataRoot")
        })?;
        Ok(Self {
            data_home: canonical,
            mode: mode.into(),
            executor,
        })
    }

    fn effective_mode(&self, installed: &InstalledPackage) -> IsolationMode {
        self.mode.unwrap_or_else(|| {
            if installed.trust_channel == PackageLifecycle::LocalApproved {
                IsolationMode::TrustedLocal
            } else {
                IsolationMode::Restricted
            }
        })
    }

    pub fn data_home(&self) -> &Path {
        &self.data_home
    }

    /// Discover installed and enabled packages declaring `host-bridge` (`C14`)
    /// or a `licoup.ui.page-resource.v1` contribution.
    pub fn ui_catalog(&self) -> Result<Vec<HostBridgeCatalogPlugin>, ApplicationFailure> {
        let store = PackageStore::open(&paths::package_store_root(&self.data_home))?;
        let (_, installed) = store.catalogue()?;
        let mut by_id: BTreeMap<String, Vec<InstalledPackage>> = BTreeMap::new();
        for package in installed {
            by_id
                .entry(package.package_id.clone())
                .or_default()
                .push(package);
        }

        let mut plugins = Vec::new();
        for (package_id, mut versions) in by_id {
            versions
                .sort_by_key(|pkg| std::cmp::Reverse(semver::Version::parse(&pkg.version).ok()));
            let mut selected: Option<(InstalledPackage, PackageManifest)> = None;
            for pkg in versions {
                if !switched_on(store.root(), &pkg.package_id, &pkg.version)? {
                    continue;
                }
                let Ok(manifest) = store.installed_manifest(&pkg.package_id, &pkg.version) else {
                    continue;
                };
                if !is_ui_plugin(&store, &pkg, &manifest) {
                    continue;
                }
                selected = Some((pkg, manifest));
                break;
            }
            let Some((pkg, manifest)) = selected else {
                continue;
            };
            let badge_count = self
                .read_persisted_page(&package_id)?
                .map(|page| page.badge_count)
                .unwrap_or(0);
            let publisher = if pkg.trust_channel == PackageLifecycle::Verified {
                "official"
            } else {
                "thirdParty"
            };
            let entry = match &manifest.runtime {
                Runtime::Process { entry, .. } => entry.clone(),
                Runtime::Declarative { descriptor } => descriptor.clone(),
                Runtime::Service { endpoint_ref } => endpoint_ref.clone(),
                Runtime::Data => String::new(),
            };
            let icon_path = manifest
                .extensions
                .get("licoup.ui/icon")
                .and_then(Value::as_str)
                .filter(|path| is_safe_relative_bundle_path(path))
                .unwrap_or("")
                .to_owned();
            let capabilities = manifest
                .permissions
                .iter()
                .map(|perm| perm.capability.clone())
                .collect();
            plugins.push(HostBridgeCatalogPlugin {
                id: manifest.id,
                version: manifest.version,
                name: manifest.display_name,
                publisher: publisher.to_owned(),
                icon_path,
                entry,
                permissions: HostBridgeCatalogPermissions {
                    network: Vec::new(),
                    clipboard: "none",
                    capabilities,
                },
                badge_count,
                enabled: true,
            });
        }
        Ok(plugins)
    }

    /// Record a user permission decision (`allow-once`, `allow-always`, `deny`)
    /// for one declared capability of an installed package.
    pub fn decide_permission(
        &self,
        package_id: &str,
        capability: &str,
        decision: PermissionDecisionKind,
    ) -> Result<PermissionDecisionRecord, ApplicationFailure> {
        let store = PackageStore::open(&paths::package_store_root(&self.data_home))?;
        let (installed, manifest) = resolve_installed_package(&store, package_id, None)?;
        let _ = installed;
        if !manifest
            .permissions
            .iter()
            .any(|request| request.capability == capability)
        {
            return Err(refusal("plugin_capability_undeclared", STAGE)
                .with_field("capability")
                .with_presentation_arg("packageId", package_id)
                .with_presentation_arg("capability", capability));
        }

        let mut ledger = self.load_permission_ledger(package_id)?;
        let now = now_unix_ms();
        ledger.decisions.insert(
            capability.to_owned(),
            CapabilityDecisionEntry {
                decision,
                updated_at_unix_ms: now,
            },
        );
        self.save_permission_ledger(&ledger)?;
        Ok(PermissionDecisionRecord {
            plugin_id: package_id.to_owned(),
            capability: capability.to_owned(),
            decision: decision.as_str().to_owned(),
            updated_at_unix_ms: now,
        })
    }

    /// Open or refresh a plugin's `licoup.ui.page-resource.v1` page.
    pub fn ui_open(
        &self,
        package_id: &str,
        version: Option<&str>,
    ) -> Result<HostBridgeOpenOutcome, ApplicationFailure> {
        let store = PackageStore::open(&paths::package_store_root(&self.data_home))?;
        let (installed, manifest) = resolve_installed_package(&store, package_id, version)?;
        manifest.admit_client(&running_client_version()?)?;

        if !is_ui_plugin(&store, &installed, &manifest) {
            return Err(refusal("plugin_ui_not_declared", STAGE)
                .with_field("profiles")
                .with_presentation_arg("packageId", package_id));
        }

        // Static / declarative contribution fallback when runtime is not Process.
        if !matches!(manifest.runtime, Runtime::Process { .. }) {
            let page = read_static_page_resource(&store, &installed, &manifest)?;
            self.persist_page(package_id, &page)?;
            return Ok(HostBridgeOpenOutcome::ready(package_id, page));
        }

        if manifest
            .permissions
            .iter()
            .any(|perm| perm.capability == profile::CAPABILITY_HOST_UI_PUBLISH)
        {
            match self.check_capability(
                &installed,
                &manifest,
                profile::CAPABILITY_HOST_UI_PUBLISH,
            )? {
                CapabilityGate::Allowed { .. } => {}
                CapabilityGate::NeedsApproval => {
                    return Ok(HostBridgeOpenOutcome::permission_request(
                        package_id,
                        profile::CAPABILITY_HOST_UI_PUBLISH,
                        "Allow this plugin to publish its interface state and badge updates.",
                    ));
                }
                CapabilityGate::Denied => {
                    return Ok(HostBridgeOpenOutcome::error(
                        package_id,
                        "plugin_capability_denied",
                    ));
                }
                CapabilityGate::Undeclared => {
                    return Ok(HostBridgeOpenOutcome::error(
                        package_id,
                        "plugin_capability_undeclared",
                    ));
                }
            }
        }

        let mut session = self.spawn_plugin_session(&store, &installed, &manifest)?;
        let mut tracker = CallbackTracker::default();
        let outcome = self.run_open_exchange(&mut session, &installed, &manifest, &mut tracker);
        session.shutdown_and_wait();
        self.consume_once_grants(package_id, &tracker.consumed_once)?;

        match outcome {
            Ok(Some(page)) => {
                self.persist_page(package_id, &page)?;
                Ok(HostBridgeOpenOutcome::ready(package_id, page))
            }
            Ok(None) => {
                if let Some((cap, detail)) = tracker.pending_approval {
                    Ok(HostBridgeOpenOutcome::permission_request(
                        package_id, cap, detail,
                    ))
                } else if let Some(page) = self.read_persisted_page(package_id)? {
                    Ok(HostBridgeOpenOutcome::ready(package_id, page))
                } else {
                    Ok(HostBridgeOpenOutcome::error(
                        package_id,
                        "plugin_page_payload_invalid",
                    ))
                }
            }
            Err(failure) => {
                if let Some((cap, detail)) = tracker.pending_approval {
                    Ok(HostBridgeOpenOutcome::permission_request(
                        package_id, cap, detail,
                    ))
                } else {
                    Ok(HostBridgeOpenOutcome::error(package_id, failure.code))
                }
            }
        }
    }

    /// Dispatch a `ui.action` to a `host-bridge` plugin and service any `host.*`
    /// callbacks emitted during that action.
    pub fn ui_action(
        &self,
        package_id: &str,
        version: Option<&str>,
        action: UiActionRequest,
    ) -> Result<HostBridgeActionOutcome, ApplicationFailure> {
        action.validate()?;
        let store = PackageStore::open(&paths::package_store_root(&self.data_home))?;
        let (installed, manifest) = resolve_installed_package(&store, package_id, version)?;
        manifest.admit_client(&running_client_version()?)?;

        if !manifest
            .published_profiles()
            .any(|p| p == ExtensionProfile::HostBridge)
        {
            return Err(refusal("plugin_host_bridge_not_declared", STAGE)
                .with_field("profiles")
                .with_presentation_arg("packageId", package_id));
        }

        let mut session = self.spawn_plugin_session(&store, &installed, &manifest)?;
        let mut tracker = CallbackTracker::default();
        let outcome =
            self.run_action_exchange(&mut session, &installed, &manifest, &action, &mut tracker);
        session.shutdown_and_wait();
        self.consume_once_grants(package_id, &tracker.consumed_once)?;

        match outcome {
            Ok((maybe_page, action_result)) => {
                if let Some(page) = maybe_page {
                    self.persist_page(package_id, &page)?;
                    return Ok(HostBridgeActionOutcome {
                        plugin_id: package_id.to_owned(),
                        status: "ready",
                        page: Some(page),
                        action_result,
                        permission_capability: None,
                        permission_detail: None,
                        error_code: None,
                    });
                }
                if let Some((cap, detail)) = tracker.pending_approval {
                    return Ok(HostBridgeActionOutcome {
                        plugin_id: package_id.to_owned(),
                        status: "permission_request",
                        page: self.read_persisted_page(package_id)?,
                        action_result,
                        permission_capability: Some(cap),
                        permission_detail: Some(detail),
                        error_code: None,
                    });
                }
                let page = self.read_persisted_page(package_id)?;
                Ok(HostBridgeActionOutcome {
                    plugin_id: package_id.to_owned(),
                    status: "ready",
                    page,
                    action_result,
                    permission_capability: None,
                    permission_detail: None,
                    error_code: None,
                })
            }
            Err(failure) => {
                if let Some((cap, detail)) = tracker.pending_approval {
                    Ok(HostBridgeActionOutcome {
                        plugin_id: package_id.to_owned(),
                        status: "permission_request",
                        page: self.read_persisted_page(package_id)?,
                        action_result: Value::Null,
                        permission_capability: Some(cap),
                        permission_detail: Some(detail),
                        error_code: None,
                    })
                } else {
                    Ok(HostBridgeActionOutcome {
                        plugin_id: package_id.to_owned(),
                        status: "error",
                        page: self.read_persisted_page(package_id)?,
                        action_result: Value::Null,
                        permission_capability: None,
                        permission_detail: None,
                        error_code: Some(failure.code),
                    })
                }
            }
        }
    }

    /// Read or mutate persisted `CollaborationRunSnapshot` projections.
    pub fn collaboration_runs(
        &self,
        conversation_id: Option<&str>,
        run_id: Option<&str>,
        revision: Option<u64>,
        command: Option<Value>,
    ) -> Result<CollaborationRunsOutcome, ApplicationFailure> {
        if let (Some(run_id), Some(revision)) = (run_id, revision) {
            if !is_safe_storage_id(run_id) {
                return Err(refusal("collaboration_run_payload_invalid", STAGE).with_field("runId"));
            }
            let rev_path = self.collab_revision_path(run_id, revision);
            let Some(text) = read_bounded_text(&rev_path, MAX_COLLAB_RECORD_BYTES)? else {
                return Err(refusal("collaboration_revision_not_found", STAGE)
                    .with_field("revision")
                    .with_presentation_arg("runId", run_id));
            };
            let graph: Value = serde_json::from_str(&text)
                .map_err(|_| refusal("collaboration_run_payload_invalid", STAGE))?;
            let snapshot = self.find_snapshot_by_run_id(run_id)?;
            return Ok(CollaborationRunsOutcome {
                snapshot,
                graph: Some(graph),
                command_result: None,
            });
        }

        if let Some(cmd) = command {
            let Some(run_id) = run_id else {
                return Err(refusal("collaboration_command_invalid", STAGE).with_field("runId"));
            };
            if !is_safe_storage_id(run_id) {
                return Err(refusal("collaboration_run_payload_invalid", STAGE).with_field("runId"));
            }
            return self.apply_collaboration_command(run_id, cmd);
        }

        if let Some(conversation_id) = conversation_id {
            if !is_safe_storage_id(conversation_id) {
                return Err(refusal("collaboration_run_payload_invalid", STAGE)
                    .with_field("conversationId"));
            }
            let path = self.collab_conversation_path(conversation_id);
            let Some(text) = read_bounded_text(&path, MAX_COLLAB_RECORD_BYTES)? else {
                return Ok(CollaborationRunsOutcome {
                    snapshot: None,
                    graph: None,
                    command_result: None,
                });
            };
            let snapshot: Value = serde_json::from_str(&text)
                .map_err(|_| refusal("collaboration_run_payload_invalid", STAGE))?;
            let graph = snapshot.get("graph").cloned();
            return Ok(CollaborationRunsOutcome {
                snapshot: Some(snapshot),
                graph,
                command_result: None,
            });
        }

        if let Some(run_id) = run_id {
            if !is_safe_storage_id(run_id) {
                return Err(refusal("collaboration_run_payload_invalid", STAGE).with_field("runId"));
            }
            let snapshot = self.find_snapshot_by_run_id(run_id)?;
            let graph = snapshot
                .as_ref()
                .and_then(|value| value.get("graph").cloned());
            return Ok(CollaborationRunsOutcome {
                snapshot,
                graph,
                command_result: None,
            });
        }

        Err(refusal("collaboration_query_invalid", STAGE).with_field("conversationId"))
    }

    // -----------------------------------------------------------------------
    // Bidirectional JSON-RPC 2.0 exchange
    // -----------------------------------------------------------------------

    fn run_open_exchange(
        &self,
        session: &mut PluginSession,
        installed: &InstalledPackage,
        manifest: &PackageManifest,
        tracker: &mut CallbackTracker,
    ) -> Result<Option<PageResourceDocument>, ApplicationFailure> {
        self.handshake(session, installed, manifest, tracker)?;
        let describe_res = self.call_extension(
            session,
            profile::METHOD_UI_DESCRIBE,
            json!({
                "pluginId": manifest.id,
                "pluginVersion": manifest.version,
            }),
            installed,
            manifest,
            tracker,
        )?;
        if let Some(page_val) = extract_page_from_response(&describe_res) {
            let page = PageResourceDocument::from_value(page_val)?;
            if page.plugin_id != manifest.id {
                return Err(refusal("plugin_page_payload_invalid", STAGE).with_field("pluginId"));
            }
            return Ok(Some(page));
        }
        Ok(tracker.last_published_page.clone())
    }

    fn run_action_exchange(
        &self,
        session: &mut PluginSession,
        installed: &InstalledPackage,
        manifest: &PackageManifest,
        action: &UiActionRequest,
        tracker: &mut CallbackTracker,
    ) -> Result<(Option<PageResourceDocument>, Value), ApplicationFailure> {
        self.handshake(session, installed, manifest, tracker)?;
        let params = serde_json::to_value(action)
            .map_err(|_| refusal("ui_action_invalid", STAGE).with_field("action"))?;
        let action_result = self.call_extension(
            session,
            profile::METHOD_UI_ACTION,
            params,
            installed,
            manifest,
            tracker,
        )?;
        let page = if let Some(page_val) = extract_page_from_response(&action_result) {
            let page = PageResourceDocument::from_value(page_val)?;
            if page.plugin_id != manifest.id {
                return Err(refusal("plugin_page_payload_invalid", STAGE).with_field("pluginId"));
            }
            Some(page)
        } else {
            tracker.last_published_page.clone()
        };
        Ok((page, action_result))
    }

    fn handshake(
        &self,
        session: &mut PluginSession,
        installed: &InstalledPackage,
        manifest: &PackageManifest,
        tracker: &mut CallbackTracker,
    ) -> Result<(), ApplicationFailure> {
        let profiles: Vec<Value> = manifest
            .profiles
            .iter()
            .map(|p| {
                json!({
                    "id": p.id,
                    "major": p.major,
                    "capabilities": p.capabilities,
                })
            })
            .collect();
        let init_res = self.call_extension(
            session,
            profile::METHOD_INITIALIZE,
            json!({
                "protocol": {
                    "major": HOST_CONTRACT_RANGE.major,
                    "minimumMinor": HOST_CONTRACT_RANGE.minimum_minor,
                },
                "maxFrameBytes": DEFAULT_MAX_FRAME_BYTES,
                "profiles": profiles,
                "pluginId": manifest.id,
                "pluginVersion": manifest.version,
            }),
            installed,
            manifest,
            tracker,
        )?;
        if let Some(methods_array) = init_res.get("methods").and_then(Value::as_array) {
            let declared = DeclaredMethods::new(methods_array.iter().filter_map(Value::as_str));
            let availability = ExtensionProfile::HostBridge
                .contract_profile()
                .check(&declared);
            if let Some(failure) = availability.refusal(&manifest.id, ExtensionProfile::HostBridge)
            {
                return Err(failure);
            }
        }
        let _ = self.call_extension(
            session,
            profile::METHOD_READY,
            json!({}),
            installed,
            manifest,
            tracker,
        )?;
        Ok(())
    }

    fn call_extension(
        &self,
        session: &mut PluginSession,
        method: &str,
        params: Value,
        installed: &InstalledPackage,
        manifest: &PackageManifest,
        tracker: &mut CallbackTracker,
    ) -> Result<Value, ApplicationFailure> {
        let req_id = session.next_id();
        let frame = json!({
            "jsonrpc": JSONRPC_VERSION,
            "id": req_id,
            "method": method,
            "params": params,
        });
        session.send_frame(&frame)?;

        let deadline = Instant::now() + Duration::from_millis(DEFAULT_BRIDGE_TIMEOUT_MS);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(refusal("extension_carrier_unresponsive", STAGE).with_field("timeout"));
            }
            let line = session.recv_line(remaining)?;
            if line.trim().is_empty() {
                continue;
            }
            let message: Value = serde_json::from_str(&line)
                .map_err(|_| refusal("extension_carrier_protocol", STAGE).with_field("frame"))?;
            let Some(obj) = message.as_object() else {
                return Err(refusal("extension_carrier_protocol", STAGE).with_field("frame"));
            };

            if let Some(cb_method) = obj.get("method").and_then(Value::as_str) {
                let cb_id = obj.get("id").cloned();
                let cb_params = obj.get("params").cloned().unwrap_or(Value::Null);
                let cb_response =
                    self.handle_host_callback(cb_method, cb_params, installed, manifest, tracker);
                if let Some(id) = cb_id {
                    let reply = match cb_response {
                        Ok(result) => json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": id,
                            "result": result,
                        }),
                        Err(err) => json!({
                            "jsonrpc": JSONRPC_VERSION,
                            "id": id,
                            "error": {
                                "code": -32003,
                                "message": err.code,
                                "data": {
                                    "reasonCode": err.code,
                                    "stage": err.stage,
                                }
                            }
                        }),
                    };
                    session.send_frame(&reply)?;
                }
                continue;
            }

            if obj.get("id") == Some(&json!(req_id)) {
                if let Some(error) = obj.get("error") {
                    let code = sanitize_extension_error_code(error);
                    return Err(refusal(code, STAGE).with_field(method));
                }
                return Ok(obj.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }

    fn handle_host_callback(
        &self,
        method: &str,
        params: Value,
        installed: &InstalledPackage,
        manifest: &PackageManifest,
        tracker: &mut CallbackTracker,
    ) -> Result<Value, ApplicationFailure> {
        let capability = match method {
            profile::METHOD_HOST_UI_PUBLISH => profile::CAPABILITY_HOST_UI_PUBLISH,
            profile::METHOD_HOST_AGENT_EXECUTE | profile::METHOD_HOST_AGENT_CANCEL => {
                profile::CAPABILITY_HOST_AGENT_EXECUTE
            }
            profile::METHOD_HOST_COLLABORATION_UPSERT => {
                profile::CAPABILITY_HOST_COLLABORATION_WRITE
            }
            profile::METHOD_HOST_NOTIFY_POST => profile::CAPABILITY_HOST_NOTIFY_POST,
            _ => return Err(refusal("plugin_host_method_unknown", STAGE).with_field("method")),
        };

        match self.check_capability(installed, manifest, capability)? {
            CapabilityGate::Undeclared => {
                return Err(refusal("plugin_capability_undeclared", STAGE)
                    .with_field("capability")
                    .with_presentation_arg("capability", capability));
            }
            CapabilityGate::Denied => {
                return Err(refusal("plugin_capability_denied", STAGE)
                    .with_field("capability")
                    .with_presentation_arg("capability", capability));
            }
            CapabilityGate::NeedsApproval => {
                if tracker.pending_approval.is_none() {
                    tracker.pending_approval = Some((
                        capability.to_owned(),
                        format!("Plugin {} requested capability {capability}.", manifest.id),
                    ));
                }
                return Err(refusal("plugin_permission_required", STAGE)
                    .with_field("capability")
                    .with_presentation_arg("capability", capability));
            }
            CapabilityGate::Allowed { consume_once } => {
                if consume_once {
                    tracker.consumed_once.insert(capability.to_owned());
                }
            }
        }

        match method {
            profile::METHOD_HOST_UI_PUBLISH => {
                let raw_page = if params.get("page").is_some() {
                    params.get("page").cloned().unwrap_or(Value::Null)
                } else {
                    params
                };
                let page = PageResourceDocument::from_value(raw_page)?;
                if page.plugin_id != manifest.id {
                    return Err(
                        refusal("plugin_page_payload_invalid", STAGE).with_field("pluginId")
                    );
                }
                self.persist_page(&manifest.id, &page)?;
                tracker.last_published_page = Some(page.clone());
                Ok(json!({
                    "ok": true,
                    "generation": page.generation,
                    "badgeCount": page.badge_count,
                }))
            }
            profile::METHOD_HOST_AGENT_EXECUTE => {
                let request: HostAgentExecuteRequest = serde_json::from_value(params)
                    .map_err(|_| refusal("host_agent_execute_invalid", STAGE))?;
                let result = self
                    .executor
                    .execute(&self.data_home, &manifest.id, &request)?;
                serde_json::to_value(result)
                    .map_err(|_| refusal("host_agent_execute_invalid", STAGE))
            }
            profile::METHOD_HOST_AGENT_CANCEL => {
                let request: HostAgentCancelRequest = serde_json::from_value(params)
                    .map_err(|_| refusal("host_agent_cancel_invalid", STAGE))?;
                self.executor
                    .cancel(&self.data_home, &manifest.id, &request)
            }
            profile::METHOD_HOST_COLLABORATION_UPSERT => {
                let request = HostCollaborationUpsertRequest::from_params(params)?;
                self.persist_collaboration_snapshot(&request.snapshot)
            }
            profile::METHOD_HOST_NOTIFY_POST => {
                let request: HostNotifyPostRequest = serde_json::from_value(params)
                    .map_err(|_| refusal("host_notify_invalid", STAGE))?;
                request.validate()?;
                self.append_notice(&manifest.id, &request)
            }
            _ => unreachable!("matched above"),
        }
    }

    // -----------------------------------------------------------------------
    // Process spawning under existing PackagePrograms + confinement seam
    // -----------------------------------------------------------------------

    fn spawn_plugin_session(
        &self,
        store: &PackageStore,
        installed: &InstalledPackage,
        manifest: &PackageManifest,
    ) -> Result<PluginSession, ApplicationFailure> {
        let instance_id = format!("hb-{}", uuid::Uuid::new_v4().simple());
        let programs = PackagePrograms::new(store.clone())
            .with_env("LICOUP_PLUGIN_ID", &manifest.id)
            .with_env("LICOUP_PLUGIN_VERSION", &manifest.version);
        let profiles: Vec<String> = manifest.profiles.iter().map(|p| p.id.clone()).collect();
        let resolved = programs.program_for(
            &installed.package_id,
            &installed.version,
            &instance_id,
            &profiles,
        )?;
        let mode = self.effective_mode(installed);
        let validated = confinement::validate_program(mode, store.root(), &resolved)?;
        let platform_confinement = PlatformConfinement::detect();
        let (mut command, _support) = confinement::build_command(
            mode,
            NetworkGrant::Denied,
            &validated,
            &platform_confinement,
        )?;
        command
            .current_dir(&validated.working_directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in &validated.env {
            command.env(key, value);
        }

        let mut child = command
            .spawn()
            .map_err(|_| refusal("extension_carrier_crashed", STAGE).with_field("runtime.entry"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| refusal("extension_carrier_crashed", STAGE).with_field("stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| refusal("extension_carrier_crashed", STAGE).with_field("stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| refusal("extension_carrier_crashed", STAGE).with_field("stderr"))?;

        let (tx, rx) = mpsc::channel::<Result<String, ApplicationFailure>>();
        let stdout_thread = thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut buf = Vec::new();
                match read_bounded_line(&mut reader, DEFAULT_MAX_FRAME_BYTES + 1, &mut buf) {
                    Ok(0) => break,
                    Ok(_) => {
                        if buf.len() > DEFAULT_MAX_FRAME_BYTES {
                            let _ = tx.send(Err(refusal("extension_carrier_over_budget", STAGE)
                                .with_field("maxFrameBytes")));
                            break;
                        }
                        match String::from_utf8(buf) {
                            Ok(line) => {
                                if tx.send(Ok(line)).is_err() {
                                    break;
                                }
                            }
                            Err(_) => {
                                let _ = tx.send(Err(refusal("extension_carrier_protocol", STAGE)
                                    .with_field("stdout")));
                                break;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = tx.send(Err(
                            refusal("extension_carrier_crashed", STAGE).with_field("stdout")
                        ));
                        break;
                    }
                }
            }
        });

        let stderr_tail = Arc::new(Mutex::new(String::new()));
        let stderr_tail_writer = Arc::clone(&stderr_tail);
        let stderr_thread = thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut buf = Vec::new();
            while let Ok(read) = read_bounded_line(&mut reader, MAX_LOG_LINE_BYTES, &mut buf) {
                if read == 0 {
                    break;
                }
                if let Ok(mut guard) = stderr_tail_writer.lock() {
                    let chunk = String::from_utf8_lossy(&buf);
                    guard.push_str(&chunk);
                    if guard.len() > 4096 {
                        let cut = guard.len() - 4096;
                        guard.drain(..cut);
                    }
                }
                buf.clear();
            }
        });

        Ok(PluginSession {
            child,
            stdin: Some(stdin),
            rx,
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
            next_id: 1,
        })
    }

    // -----------------------------------------------------------------------
    // Permission ledger & atomic persistence helpers
    // -----------------------------------------------------------------------

    fn permission_path(&self, package_id: &str) -> PathBuf {
        self.data_home
            .join(PERMISSIONS_DIR)
            .join(format!("{package_id}.json"))
    }

    fn load_permission_ledger(
        &self,
        package_id: &str,
    ) -> Result<PermissionLedger, ApplicationFailure> {
        let path = self.permission_path(package_id);
        let Some(text) = read_bounded_text(&path, MAX_PERMISSION_RECORD_BYTES)? else {
            return Ok(PermissionLedger {
                schema_version: PERMISSION_RECORD_SCHEMA.to_owned(),
                package_id: package_id.to_owned(),
                decisions: BTreeMap::new(),
            });
        };
        serde_json::from_str(&text)
            .map_err(|_| refusal("extension_permission_record_invalid", STAGE))
    }

    fn save_permission_ledger(&self, ledger: &PermissionLedger) -> Result<(), ApplicationFailure> {
        let text = serde_json::to_string_pretty(ledger)
            .map_err(|_| refusal("extension_permission_record_invalid", STAGE))?;
        replace_file_atomically(&self.permission_path(&ledger.package_id), &text)
    }

    fn check_capability(
        &self,
        installed: &InstalledPackage,
        manifest: &PackageManifest,
        capability: &str,
    ) -> Result<CapabilityGate, ApplicationFailure> {
        let Some(declared) = manifest
            .permissions
            .iter()
            .find(|request| request.capability == capability)
        else {
            return Ok(CapabilityGate::Undeclared);
        };
        let ledger = self.load_permission_ledger(&manifest.id)?;
        if let Some(entry) = ledger.decisions.get(capability) {
            return Ok(match entry.decision {
                PermissionDecisionKind::AllowAlways => CapabilityGate::Allowed {
                    consume_once: false,
                },
                PermissionDecisionKind::AllowOnce => CapabilityGate::Allowed { consume_once: true },
                PermissionDecisionKind::Deny => CapabilityGate::Denied,
            });
        }
        let trusted_local_import = installed.source == PackageSource::LocalImport
            && installed.trust_channel == PackageLifecycle::LocalApproved
            && installed
                .permissions
                .iter()
                .any(|p| p.capability == declared.capability && p.scope == declared.scope);
        if trusted_local_import {
            Ok(CapabilityGate::Allowed {
                consume_once: false,
            })
        } else {
            Ok(CapabilityGate::NeedsApproval)
        }
    }

    fn consume_once_grants(
        &self,
        package_id: &str,
        used_capabilities: &BTreeSet<String>,
    ) -> Result<(), ApplicationFailure> {
        if used_capabilities.is_empty() {
            return Ok(());
        }
        let mut ledger = self.load_permission_ledger(package_id)?;
        let mut changed = false;
        for cap in used_capabilities {
            if ledger
                .decisions
                .get(cap)
                .is_some_and(|entry| entry.decision == PermissionDecisionKind::AllowOnce)
            {
                ledger.decisions.remove(cap);
                changed = true;
            }
        }
        if changed {
            self.save_permission_ledger(&ledger)?;
        }
        Ok(())
    }

    fn page_path(&self, package_id: &str) -> PathBuf {
        self.data_home
            .join(UI_STATE_DIR)
            .join(format!("{package_id}.json"))
    }

    fn read_persisted_page(
        &self,
        package_id: &str,
    ) -> Result<Option<PageResourceDocument>, ApplicationFailure> {
        let Some(text) = read_bounded_text(&self.page_path(package_id), MAX_PAGE_RESOURCE_BYTES)?
        else {
            return Ok(None);
        };
        let value: Value = serde_json::from_str(&text)
            .map_err(|_| refusal("plugin_page_payload_invalid", STAGE))?;
        Ok(Some(PageResourceDocument::from_value(value)?))
    }

    fn persist_page(
        &self,
        package_id: &str,
        page: &PageResourceDocument,
    ) -> Result<(), ApplicationFailure> {
        page.validate()?;
        let text = serde_json::to_string_pretty(page)
            .map_err(|_| refusal("plugin_page_payload_invalid", STAGE))?;
        replace_file_atomically(&self.page_path(package_id), &text)
    }

    fn append_notice(
        &self,
        package_id: &str,
        notice: &HostNotifyPostRequest,
    ) -> Result<Value, ApplicationFailure> {
        let ui_dir = self.data_home.join(UI_STATE_DIR);
        ensure_private_directory(&ui_dir)?;
        let notice_id = format!("notice-{}", uuid::Uuid::new_v4().simple());
        let record = json!({
            "noticeId": notice_id,
            "pluginId": package_id,
            "title": notice.title,
            "body": notice.body,
            "tone": notice.tone,
            "targetPluginId": notice.target_plugin_id,
            "targetRunId": notice.target_run_id,
            "postedAtUnixMs": now_unix_ms(),
        });
        let line =
            serde_json::to_string(&record).map_err(|_| refusal("host_notify_invalid", STAGE))?;
        if line.len() > MAX_NOTICE_LINE_BYTES {
            return Err(refusal("plugin_bridge_payload_too_large", STAGE).with_field("notice"));
        }
        let path = ui_dir.join(NOTICES_FILE);
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|_| refusal("host_notify_storage_unavailable", STAGE))?;
        file.write_all(line.as_bytes())
            .and_then(|()| file.write_all(b"\n"))
            .and_then(|()| file.sync_all())
            .map_err(|_| refusal("host_notify_storage_unavailable", STAGE))?;
        Ok(json!({ "ok": true, "noticeId": notice_id }))
    }

    fn collab_conversation_path(&self, conversation_id: &str) -> PathBuf {
        self.data_home
            .join(COLLAB_RUNS_DIR)
            .join(format!("{conversation_id}.json"))
    }

    fn collab_revision_path(&self, run_id: &str, revision: u64) -> PathBuf {
        self.data_home
            .join(COLLAB_RUNS_DIR)
            .join(format!("{run_id}-rev-{revision}.json"))
    }

    fn persist_collaboration_snapshot(
        &self,
        snapshot: &Value,
    ) -> Result<Value, ApplicationFailure> {
        validate_collaboration_snapshot(snapshot)?;
        let run_id = snapshot["runId"]
            .as_str()
            .ok_or_else(|| refusal("collaboration_run_payload_invalid", STAGE))?;
        let conversation_id = snapshot["conversationId"]
            .as_str()
            .ok_or_else(|| refusal("collaboration_run_payload_invalid", STAGE))?;
        let head = snapshot["head"]
            .as_u64()
            .ok_or_else(|| refusal("collaboration_run_payload_invalid", STAGE))?;

        let snapshot_text = serde_json::to_string_pretty(snapshot)
            .map_err(|_| refusal("collaboration_run_payload_invalid", STAGE))?;
        replace_file_atomically(
            &self.collab_conversation_path(conversation_id),
            &snapshot_text,
        )?;

        let graph_text = serde_json::to_string_pretty(&snapshot["graph"])
            .map_err(|_| refusal("collaboration_run_payload_invalid", STAGE))?;
        replace_file_atomically(&self.collab_revision_path(run_id, head), &graph_text)?;

        if let Some(proposal) = snapshot.get("proposal").filter(|p| !p.is_null())
            && let Some(prop_num) = proposal
                .get("revision")
                .and_then(|r| r.get("number"))
                .and_then(Value::as_u64)
            && let Some(prop_graph) = proposal.get("graph")
        {
            let prop_text = serde_json::to_string_pretty(prop_graph)
                .map_err(|_| refusal("collaboration_run_payload_invalid", STAGE))?;
            replace_file_atomically(&self.collab_revision_path(run_id, prop_num), &prop_text)?;
        }

        Ok(json!({
            "ok": true,
            "runId": run_id,
            "conversationId": conversation_id,
            "head": head,
        }))
    }

    fn find_snapshot_by_run_id(&self, run_id: &str) -> Result<Option<Value>, ApplicationFailure> {
        let dir = self.data_home.join(COLLAB_RUNS_DIR);
        let Ok(entries) = fs::read_dir(&dir) else {
            return Ok(None);
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension().is_some_and(|ext| ext == "json")
                    && !path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.contains("-rev-"))
            })
            .collect();
        paths.sort();
        for path in paths {
            let Some(text) = read_bounded_text(&path, MAX_COLLAB_RECORD_BYTES)? else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if value.get("runId").and_then(Value::as_str) == Some(run_id) {
                return Ok(Some(value));
            }
        }
        Ok(None)
    }

    fn apply_collaboration_command(
        &self,
        run_id: &str,
        command: Value,
    ) -> Result<CollaborationRunsOutcome, ApplicationFailure> {
        let Some(mut snapshot) = self.find_snapshot_by_run_id(run_id)? else {
            return Ok(CollaborationRunsOutcome {
                snapshot: None,
                graph: None,
                command_result: Some(json!({
                    "result": "rejected",
                    "code": "collaboration_run_unavailable",
                })),
            });
        };
        let current_head = snapshot.get("head").and_then(Value::as_u64).unwrap_or(0);
        let Some(expected_head) = command.get("expectedHead").and_then(Value::as_u64) else {
            return Ok(CollaborationRunsOutcome {
                snapshot: Some(snapshot.clone()),
                graph: snapshot.get("graph").cloned(),
                command_result: Some(json!({
                    "result": "rejected",
                    "code": "collaboration_command_invalid",
                })),
            });
        };
        if expected_head != current_head {
            return Ok(CollaborationRunsOutcome {
                snapshot: Some(snapshot.clone()),
                graph: snapshot.get("graph").cloned(),
                command_result: Some(json!({
                    "result": "conflict",
                    "currentHead": current_head,
                })),
            });
        }

        let cmd_type = command
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let now = now_unix_ms();

        match cmd_type {
            "approveProposal" => {
                let number = command.get("number").and_then(Value::as_u64);
                let proposal_num = snapshot
                    .get("proposal")
                    .and_then(|p| p.get("revision"))
                    .and_then(|r| r.get("number"))
                    .and_then(Value::as_u64);
                if number.is_some() && number == proposal_num {
                    if let Some(proposal) = snapshot
                        .as_object_mut()
                        .and_then(|obj| obj.remove("proposal"))
                    {
                        if let Some(graph) = proposal.get("graph").cloned() {
                            snapshot["graph"] = graph;
                        }
                        if let Some(mut rev) = proposal.get("revision").cloned() {
                            rev["approval"] = json!("approved");
                            if let Some(revs) = snapshot["revisions"].as_array_mut() {
                                revs.push(rev);
                            }
                        }
                        snapshot["head"] = json!(proposal_num.unwrap_or(current_head));
                    }
                } else {
                    return Ok(CollaborationRunsOutcome {
                        snapshot: Some(snapshot.clone()),
                        graph: snapshot.get("graph").cloned(),
                        command_result: Some(json!({
                            "result": "rejected",
                            "code": "collaboration_proposal_not_found",
                        })),
                    });
                }
            }
            "rejectProposal" => {
                if let Some(proposal) = snapshot
                    .as_object_mut()
                    .and_then(|obj| obj.remove("proposal"))
                    && let Some(mut rev) = proposal.get("revision").cloned()
                {
                    rev["approval"] = json!("rejected");
                    if let Some(revs) = snapshot["revisions"].as_array_mut() {
                        revs.push(rev);
                    }
                }
            }
            "requestRevision" => {
                if let Some(note) = command.get("note").and_then(Value::as_str)
                    && let Some(proposal) = snapshot.get_mut("proposal")
                    && let Some(rev) = proposal.get_mut("revision")
                {
                    rev["reason"] = json!(note);
                }
            }
            "revertTo" => {
                let Some(target_rev) = command.get("number").and_then(Value::as_u64) else {
                    return Ok(CollaborationRunsOutcome {
                        snapshot: Some(snapshot.clone()),
                        graph: snapshot.get("graph").cloned(),
                        command_result: Some(json!({
                            "result": "rejected",
                            "code": "collaboration_command_invalid",
                        })),
                    });
                };
                let rev_path = self.collab_revision_path(run_id, target_rev);
                let Some(text) = read_bounded_text(&rev_path, MAX_COLLAB_RECORD_BYTES)? else {
                    return Ok(CollaborationRunsOutcome {
                        snapshot: Some(snapshot.clone()),
                        graph: snapshot.get("graph").cloned(),
                        command_result: Some(json!({
                            "result": "rejected",
                            "code": "collaboration_revision_not_found",
                        })),
                    });
                };
                let target_graph: Value = serde_json::from_str(&text)
                    .map_err(|_| refusal("collaboration_run_payload_invalid", STAGE))?;
                let next_head = current_head + 1;
                snapshot["graph"] = target_graph;
                snapshot["head"] = json!(next_head);
                if let Some(revs) = snapshot["revisions"].as_array_mut() {
                    revs.push(json!({
                        "number": next_head,
                        "digest": format!("rev{next_head:04}"),
                        "parent": current_head,
                        "author": "user",
                        "authoredAt": now,
                        "reason": format!("Revert to revision {target_rev}"),
                        "stats": { "added": 0, "removed": 0, "changed": 1 },
                        "approval": "approved",
                        "revertOf": target_rev,
                    }));
                }
            }
            "decideGate" => {
                let gate_id = command
                    .get("gateId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let option_id = command
                    .get("optionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let mut matched = false;
                if let Some(states) = snapshot["nodeStates"].as_object_mut() {
                    for state in states.values_mut() {
                        if state
                            .get("gate")
                            .and_then(|g| g.get("gateId"))
                            .and_then(Value::as_str)
                            == Some(gate_id)
                        {
                            state["status"] = json!("succeeded");
                            state["gate"]["review"] = json!({
                                "state": "assistant_approved",
                                "reason": format!("user:{option_id}"),
                            });
                            matched = true;
                        }
                    }
                }
                if !matched {
                    return Ok(CollaborationRunsOutcome {
                        snapshot: Some(snapshot.clone()),
                        graph: snapshot.get("graph").cloned(),
                        command_result: Some(json!({
                            "result": "rejected",
                            "code": "collaboration_gate_not_found",
                        })),
                    });
                }
            }
            "setPolicy" => {
                let policy_key = command
                    .get("policy")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let policy_val = command
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let valid = matches!(
                    (policy_key, policy_val),
                    ("planChange", "auto" | "ask") | ("gateReview", "assistant" | "user")
                );
                if !valid {
                    return Ok(CollaborationRunsOutcome {
                        snapshot: Some(snapshot.clone()),
                        graph: snapshot.get("graph").cloned(),
                        command_result: Some(json!({
                            "result": "rejected",
                            "code": "collaboration_command_invalid",
                        })),
                    });
                }
                snapshot["policy"][policy_key] = json!(policy_val);
            }
            _ => {
                return Ok(CollaborationRunsOutcome {
                    snapshot: Some(snapshot.clone()),
                    graph: snapshot.get("graph").cloned(),
                    command_result: Some(json!({
                        "result": "rejected",
                        "code": "collaboration_command_unsupported",
                    })),
                });
            }
        }

        snapshot["updatedAt"] = json!(now);
        self.persist_collaboration_snapshot(&snapshot)?;
        let graph = snapshot.get("graph").cloned();
        Ok(CollaborationRunsOutcome {
            snapshot: Some(snapshot),
            graph,
            command_result: Some(json!({ "result": "accepted" })),
        })
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

enum CapabilityGate {
    Undeclared,
    Denied,
    NeedsApproval,
    Allowed { consume_once: bool },
}

#[derive(Default)]
struct CallbackTracker {
    consumed_once: BTreeSet<String>,
    pending_approval: Option<(String, String)>,
    last_published_page: Option<PageResourceDocument>,
}

struct PluginSession {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: mpsc::Receiver<Result<String, ApplicationFailure>>,
    stdout_thread: Option<thread::JoinHandle<()>>,
    stderr_thread: Option<thread::JoinHandle<()>>,
    next_id: u64,
}

impl PluginSession {
    fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn send_frame(&mut self, value: &Value) -> Result<(), ApplicationFailure> {
        let line = serde_json::to_string(value)
            .map_err(|_| refusal("extension_carrier_protocol", STAGE).with_field("frame"))?;
        if line.len() > DEFAULT_MAX_FRAME_BYTES {
            return Err(
                refusal("plugin_bridge_payload_too_large", STAGE).with_field("maxFrameBytes")
            );
        }
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(refusal("extension_carrier_crashed", STAGE).with_field("stdin"));
        };
        stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.write_all(b"\n"))
            .and_then(|()| stdin.flush())
            .map_err(|_| refusal("extension_carrier_crashed", STAGE).with_field("stdin"))
    }

    fn recv_line(&mut self, timeout: Duration) -> Result<String, ApplicationFailure> {
        match self.rx.recv_timeout(timeout) {
            Ok(Ok(line)) => Ok(line),
            Ok(Err(failure)) => Err(failure),
            Err(RecvTimeoutError::Timeout) => {
                Err(refusal("extension_carrier_unresponsive", STAGE).with_field("timeout"))
            }
            Err(RecvTimeoutError::Disconnected) => {
                Err(refusal("extension_carrier_crashed", STAGE).with_field("stdout"))
            }
        }
    }

    fn shutdown_and_wait(&mut self) {
        let shutdown = json!({
            "jsonrpc": JSONRPC_VERSION,
            "id": self.next_id(),
            "method": profile::METHOD_SHUTDOWN,
            "params": {},
        });
        let _ = self.send_frame(&shutdown);
        let _ = self.stdin.take();

        let deadline = Instant::now() + SHUTDOWN_GRACE;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(15)),
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
            }
        }
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for PluginSession {
    fn drop(&mut self) {
        if self.stdin.is_some() {
            self.shutdown_and_wait();
        } else {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
    out: &mut Vec<u8>,
) -> std::io::Result<usize> {
    out.clear();
    let mut total = 0_usize;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = available.iter().position(|byte| *byte == b'\n') {
            let take = pos + 1;
            let append_len = take.min(max_bytes.saturating_sub(out.len()));
            out.extend_from_slice(&available[..append_len]);
            reader.consume(take);
            total += take;
            return Ok(total);
        }
        let len = available.len();
        let append_len = len.min(max_bytes.saturating_sub(out.len()));
        out.extend_from_slice(&available[..append_len]);
        reader.consume(len);
        total += len;
        if out.len() >= max_bytes {
            return Ok(total);
        }
    }
}

fn resolve_installed_package(
    store: &PackageStore,
    package_id: &str,
    version: Option<&str>,
) -> Result<(InstalledPackage, PackageManifest), ApplicationFailure> {
    let (_, installed) = store.catalogue()?;
    let mut matches: Vec<InstalledPackage> = installed
        .into_iter()
        .filter(|pkg| pkg.package_id == package_id)
        .filter(|pkg| version.is_none_or(|ver| pkg.version == ver))
        .collect();
    if matches.is_empty() {
        return Err(refusal("package_not_installed", STAGE)
            .with_field("packageId")
            .with_presentation_arg("package", package_id));
    }
    matches.sort_by_key(|pkg| std::cmp::Reverse(semver::Version::parse(&pkg.version).ok()));
    for pkg in matches {
        if switched_on(store.root(), &pkg.package_id, &pkg.version)? {
            let manifest = store.installed_manifest(&pkg.package_id, &pkg.version)?;
            return Ok((pkg, manifest));
        }
    }
    Err(refusal("package_version_disabled", STAGE)
        .with_field("packageId")
        .with_presentation_arg("package", package_id))
}

fn is_ui_plugin(
    store: &PackageStore,
    installed: &InstalledPackage,
    manifest: &PackageManifest,
) -> bool {
    if manifest
        .published_profiles()
        .any(|p| p == ExtensionProfile::HostBridge)
    {
        return true;
    }
    manifest.contributions.iter().any(|contrib| {
        if contrib.kind != ContributionKind::ResourceView {
            return false;
        }
        read_contribution(store, installed, &contrib.definition)
            .is_ok_and(|parsed| parsed.resource_format.as_deref() == Some(PAGE_RESOURCE_V1))
    })
}

fn read_contribution(
    store: &PackageStore,
    installed: &InstalledPackage,
    relative_path: &str,
) -> Result<Contribution, ApplicationFailure> {
    let resolved = safe_package_file(store, installed, relative_path)?;
    let Some(text) = read_bounded_text(&resolved, MAX_PAGE_RESOURCE_BYTES)? else {
        return Err(refusal("ui_contribution_missing", STAGE).with_field("definition"));
    };
    let contrib: Contribution = serde_json::from_str(&text)
        .map_err(|_| refusal("ui_contribution_invalid", STAGE).with_field("definition"))?;
    contrib.validate()?;
    Ok(contrib)
}

fn read_static_page_resource(
    store: &PackageStore,
    installed: &InstalledPackage,
    manifest: &PackageManifest,
) -> Result<PageResourceDocument, ApplicationFailure> {
    for decl in &manifest.contributions {
        if decl.kind != ContributionKind::ResourceView {
            continue;
        }
        let contrib = read_contribution(store, installed, &decl.definition)?;
        if contrib.resource_format.as_deref() != Some(PAGE_RESOURCE_V1) {
            continue;
        }
        let Some(ref_path) = contrib.resource_ref.as_deref() else {
            continue;
        };
        let page_path = safe_package_file(store, installed, ref_path)?;
        if let Some(text) = read_bounded_text(&page_path, MAX_PAGE_RESOURCE_BYTES)? {
            let value: Value = serde_json::from_str(&text)
                .map_err(|_| refusal("plugin_page_payload_invalid", STAGE))?;
            return PageResourceDocument::from_value(value);
        }
    }
    Err(refusal("plugin_page_payload_invalid", STAGE).with_field("contributions"))
}

fn safe_package_file(
    store: &PackageStore,
    installed: &InstalledPackage,
    relative_path: &str,
) -> Result<PathBuf, ApplicationFailure> {
    if !is_safe_relative_bundle_path(relative_path) || relative_path.is_empty() {
        return Err(refusal("package_entry_unsafe", STAGE).with_field("definition"));
    }
    let root = store.installed_path(&installed.package_id, &installed.version);
    Ok(root.join(relative_path))
}

fn is_safe_relative_bundle_path(path: &str) -> bool {
    if path.is_empty() {
        return true;
    }
    if path.len() > 256 || path.contains('\\') || path.contains('\0') || path.contains(':') {
        return false;
    }
    let p = Path::new(path);
    !p.is_absolute()
        && p.components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

fn extract_page_from_response(value: &Value) -> Option<Value> {
    if value.get("schema").and_then(Value::as_str) == Some(PAGE_RESOURCE_V1) {
        return Some(value.clone());
    }
    value.get("page").filter(|page| !page.is_null()).cloned()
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
    let va_doc = licoup_a4aa_bridge::profile_custody::virtual_agent::Store::open(&va_root)
        .ok()
        .and_then(|store| store.load().ok());

    if let Some(role) = request.role_profile.as_deref() {
        if licoup_a4aa_bridge::profile_custody::parse_virtual_selector(role).is_some() {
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

fn is_valid_extension_error_code(candidate: &str) -> bool {
    let bytes = candidate.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

fn sanitize_extension_error_code(error: &Value) -> &str {
    let data = error.get("data");
    data.and_then(|d| d.get("reasonCode"))
        .and_then(Value::as_str)
        .filter(|code| is_valid_extension_error_code(code))
        .or_else(|| {
            data.and_then(|d| d.get("code"))
                .and_then(Value::as_str)
                .filter(|code| is_valid_extension_error_code(code))
        })
        .unwrap_or("extension_action_failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_installed(
        source: PackageSource,
        trust_channel: PackageLifecycle,
    ) -> InstalledPackage {
        InstalledPackage {
            package_id: "com.example.plugin".to_owned(),
            version: "1.0.0".to_owned(),
            digest: "sha256:0000".to_owned(),
            source,
            trust_channel,
            installed_at_unix_ms: 0,
            compressed_bytes: 0,
            expanded_bytes: 0,
            entry_count: 0,
            install_scripts: Vec::new(),
            runtime_ref: None,
            permissions: Vec::new(),
            registrations: Vec::new(),
        }
    }

    #[test]
    fn sanitize_extension_error_code_accepts_valid_codes_and_never_leaks_message() {
        let from_reason = json!({
            "message": "raw internal error message",
            "data": { "reasonCode": "plugin_action_denied_1", "code": "other_code" }
        });
        assert_eq!(
            sanitize_extension_error_code(&from_reason),
            "plugin_action_denied_1"
        );

        let from_data_code = json!({
            "message": "raw internal error message",
            "data": { "reasonCode": "Bad-Code!", "code": "fallback_data_code" }
        });
        assert_eq!(
            sanitize_extension_error_code(&from_data_code),
            "fallback_data_code"
        );

        let max_len = "a".repeat(64);
        let at_limit = json!({ "data": { "reasonCode": max_len } });
        assert_eq!(sanitize_extension_error_code(&at_limit), max_len);

        let over_limit = "a".repeat(65);
        for bad in [
            json!({ "message": "raw_valid_looking_message" }),
            json!({ "message": "Secret stack trace", "data": { "reasonCode": "" } }),
            json!({ "data": { "reasonCode": "1starts_with_digit" } }),
            json!({ "data": { "reasonCode": "_starts_with_underscore" } }),
            json!({ "data": { "reasonCode": "HasUppercase" } }),
            json!({ "data": { "reasonCode": "has-hyphen" } }),
            json!({ "data": { "reasonCode": "has space" } }),
            json!({ "data": { "code": over_limit } }),
        ] {
            assert_eq!(
                sanitize_extension_error_code(&bad),
                "extension_action_failed",
                "unexpected acceptance for {bad}"
            );
        }
    }

    #[test]
    fn effective_mode_defaults_to_trusted_local_for_local_approved_only_when_omitted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = sample_installed(PackageSource::LocalImport, PackageLifecycle::LocalApproved);
        let verified =
            sample_installed(PackageSource::OfficialDirectory, PackageLifecycle::Verified);
        let third_party = sample_installed(
            PackageSource::ThirdPartyDirectory,
            PackageLifecycle::Verified,
        );

        let auto_sup = HostBridgeSupervisor::open(dir.path(), None).expect("open auto");
        assert_eq!(auto_sup.effective_mode(&local), IsolationMode::TrustedLocal);
        assert_eq!(
            auto_sup.effective_mode(&verified),
            IsolationMode::Restricted
        );
        assert_eq!(
            auto_sup.effective_mode(&third_party),
            IsolationMode::Restricted
        );

        let restricted_sup =
            HostBridgeSupervisor::open(dir.path(), IsolationMode::Restricted).expect("open");
        assert_eq!(
            restricted_sup.effective_mode(&local),
            IsolationMode::Restricted
        );

        let trusted_sup =
            HostBridgeSupervisor::open(dir.path(), IsolationMode::TrustedLocal).expect("open");
        assert_eq!(
            trusted_sup.effective_mode(&verified),
            IsolationMode::TrustedLocal
        );
    }
}
