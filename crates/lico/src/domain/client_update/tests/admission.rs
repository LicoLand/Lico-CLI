//! The idle gate behind the update status projection.
//!
//! The status verb publishes the host's own maintenance decision
//! (`domain::work_admission`) and derives its phase from that answer. These
//! tests build the data root through the owning store's own writes, so the gate
//! is exercised against the shapes production produces.

use super::support::*;
use crate::domain::product_identity::{ReleaseTrack, running_product_version};
use lico_conversation::{ConversationStore, DispatchState};
use lico_foundation::platform::paths::set_portable_data_dir_override;

/// One host data root, installed as this thread's portable data home for as
/// long as the guard lives. The override is thread-local, so the decision the
/// status verb reads comes from this fixture and never from ambient state.
struct HostDataRoot {
    root: PathBuf,
    previous: Option<PathBuf>,
}

impl HostDataRoot {
    fn new(root: PathBuf) -> Self {
        fs::create_dir_all(&root).unwrap();
        lico_foundation::platform::file_security::ensure_private_dir(&root).unwrap();
        lico_foundation::platform::file_security::ensure_private_dir(&root.join("client-state"))
            .unwrap();
        let previous = set_portable_data_dir_override(Some(root.clone()));
        Self { root, previous }
    }

    /// One admitted dispatch this host has not settled.
    fn admit_unfinished_dispatch(&self) -> (ConversationStore, String, String) {
        let store = ConversationStore::open(&self.root).unwrap();
        let scope = store
            .prepare_runtime_dispatch(
                "synthetic",
                "synthetic-session",
                "synthetic request",
                None,
                None,
                None,
                None,
            )
            .unwrap();
        (store, scope.dispatch_id, scope.event_id)
    }
}

impl Drop for HostDataRoot {
    fn drop(&mut self) {
        set_portable_data_dir_override(self.previous.take());
    }
}

fn status_of(fixture: &UpdateFixture) -> Value {
    status(&json!({"stagingRoot": fixture.staging})).unwrap()
}

#[test]
fn client_update_status_reports_idle_only_while_the_host_owns_no_unfinished_work() {
    let fixture = UpdateFixture::new();
    let host = HostDataRoot::new(fixture.root.join("data"));

    use crate::domain::work_admission::{AdmissionDecision, WorkAdmission};
    lico_workflow_store::StrategyStore::open(&host.root).unwrap();
    assert!(
        lico_workflow_store::read_unfinished_local_work(&host.root)
            .unwrap()
            .is_idle()
    );
    assert_eq!(
        WorkAdmission::open(&host.root)
            .admission()
            .unwrap()
            .decision,
        AdmissionDecision::Idle
    );
    let idle = status_of(&fixture);
    assert_eq!(idle["phase"], "idle");
    assert_eq!(idle["productionReady"], true);
    assert_eq!(idle["admission"]["decision"], "idle");
    assert_eq!(idle["admission"]["blockers"], json!([]));
    assert_redacted(&idle, &fixture.root);

    // One admitted dispatch this host has not settled: a maintenance switch
    // would replace installed state underneath it.
    let (store, dispatch_id, event_id) = host.admit_unfinished_dispatch();
    let blocked = status_of(&fixture);
    assert_ne!(
        blocked["phase"], "idle",
        "unfinished local work is never reported idle"
    );
    assert_eq!(blocked["phase"], "blocked");
    assert_eq!(blocked["productionReady"], false);
    assert_eq!(blocked["admission"]["decision"], "blocked");
    let blockers = blocked["admission"]["blockers"].as_array().unwrap();
    let dispatch = blockers
        .iter()
        .find(|blocker| blocker["identity"] == json!(dispatch_id))
        .expect("the admitted dispatch is reported as the blocker it is");
    assert_eq!(dispatch["owner"], "canonical-conversation");
    assert_eq!(dispatch["kind"], "conversation-dispatch");
    assert_eq!(dispatch["state"], "accepted");
    assert_redacted(&blocked, &fixture.root);

    // Settling that work reopens the gate: the answer tracks the work itself.
    store.finalize_event(&event_id).unwrap();
    store
        .update_dispatch(&dispatch_id, DispatchState::Running, None, None)
        .unwrap();
    store
        .update_dispatch(&dispatch_id, DispatchState::Completed, None, None)
        .unwrap();
    let settled = status_of(&fixture);
    assert_eq!(settled["phase"], "idle");
    assert_eq!(settled["productionReady"], true);
    assert_eq!(settled["admission"]["decision"], "idle");
}

#[test]
fn client_update_verify_projects_live_host_maintenance_admission() {
    let fixture = UpdateFixture::new();
    let host = HostDataRoot::new(fixture.root.join("data"));
    let params = fixture.checked_params(fixture.manifest());
    download(&params).unwrap();

    let verified_idle = verify(&params).unwrap();
    assert_eq!(verified_idle["phase"], "verified");
    assert_eq!(verified_idle["productionReady"], true);
    assert_eq!(verified_idle["allowsMaintenance"], true);
    assert_eq!(verified_idle["admission"]["decision"], "idle");
    assert_redacted(&verified_idle, &fixture.root);

    let (store, dispatch_id, event_id) = host.admit_unfinished_dispatch();
    let mut alternate = params.clone();
    alternate["dataRoot"] = json!(fixture.root.join("other"));
    for result in [verify(&alternate).unwrap(), status(&alternate).unwrap()] {
        assert_eq!(result["admission"]["decision"], "idle");
        assert_redacted(&result, &fixture.root);
    }
    alternate["dataRoot"] = json!("relative");
    assert!(status(&alternate).is_err());
    assert!(verify(&alternate).is_err());
    let verified_blocked = verify(&params).unwrap();
    assert_eq!(verified_blocked["phase"], "verified");
    assert_eq!(verified_blocked["productionReady"], false);
    assert_eq!(verified_blocked["allowsMaintenance"], false);
    assert_eq!(verified_blocked["admission"]["decision"], "blocked");
    assert_redacted(&verified_blocked, &fixture.root);

    store.finalize_event(&event_id).unwrap();
    store
        .update_dispatch(&dispatch_id, DispatchState::Running, None, None)
        .unwrap();
    store
        .update_dispatch(&dispatch_id, DispatchState::Completed, None, None)
        .unwrap();
}

#[test]
fn client_update_status_reports_a_held_barrier_as_locked() {
    let fixture = UpdateFixture::new();
    let _host = HostDataRoot::new(fixture.root.join("data"));

    // Another maintenance operation already holds the close-admission barrier.
    let barrier =
        match crate::domain::work_admission::WorkAdmission::open(fixture.root.join("data"))
            .begin_maintenance(
                crate::domain::work_admission::MaintenanceOperation::ClientReplacement,
            ) {
            Ok(crate::domain::work_admission::MaintenanceAdmission::Held(barrier)) => barrier,
            other => panic!("expected the barrier, got {other:?}"),
        };
    assert_eq!(barrier.state, "claimed");
    let root = fixture.root.join("data");
    let store = ConversationStore::open(&root).unwrap();
    let error = store
        .prepare_runtime_dispatch("synthetic", "session", "test", None, None, None, None)
        .unwrap_err();
    assert_eq!(error.to_string(), "maintenance_in_progress");
    let workflow = lico_workflow_store::StrategyStore::open(&root).unwrap();
    let error = workflow
        .start_run("revision", json!({}), "key", None, None)
        .unwrap_err();
    assert_eq!(error.to_string(), "maintenance_in_progress");

    let closed = status_of(&fixture);
    assert_eq!(closed["phase"], "blocked");
    assert_eq!(closed["productionReady"], false);
    assert_eq!(closed["admission"]["decision"], "closed");
    assert_eq!(
        closed["admission"]["barrier"]["operation"],
        "client-replacement"
    );

    // Releasing the barrier reopens the gate for the next switch.
    crate::domain::work_admission::WorkAdmission::open(fixture.root.join("data"))
        .release_admission()
        .unwrap();
    let reopened = status_of(&fixture);
    assert_eq!(reopened["phase"], "idle");
    assert_eq!(reopened["productionReady"], true);
    assert_eq!(reopened["admission"]["decision"], "idle");
}

fn pending_handoff(fixture: &UpdateFixture, version: &str, track: &str) -> HostDataRoot {
    use crate::domain::work_admission::{MaintenanceOperation, WorkAdmission};
    let host = HostDataRoot::new(fixture.root.join("data"));
    WorkAdmission::open(&host.root)
        .begin_maintenance(MaintenanceOperation::ClientReplacement)
        .unwrap();
    fs::create_dir(host.root.join(".licoup-update-backup")).unwrap();
    super::super::handoff::prepare(
        &host.root,
        json!({"receiptId":sha256_hex(b"synthetic"),"version":version,"targetReleaseTrack":track}),
    )
    .unwrap();
    host
}

#[test]
fn candidate_startup_retires_backup_receipt_and_replacement_barrier() {
    let fixture = UpdateFixture::new();
    let host = pending_handoff(
        &fixture,
        running_product_version().unwrap(),
        ReleaseTrack::running().unwrap().as_str(),
    );
    fs::write(host.root.join(".licoup-update-backup/old-install"), b"old").unwrap();
    for _ in 0..2 {
        super::super::reconcile_startup_handoff(&host.root).unwrap();
        let status = status_of(&fixture);
        assert_eq!(status["phase"], "idle");
        assert_eq!(status["allowsMaintenance"], true);
        assert_eq!(status["admission"]["decision"], "idle");
    }
    for marker in [
        ".licoup-update-backup",
        ".licoup-update-handoff",
        ".licoup-update-handoff.rejected",
        "client-state/maintenance-admission.json",
    ] {
        assert!(!host.root.join(marker).exists());
    }
}

#[test]
fn pre_swap_status_neither_rejects_nor_claims_even_if_identity_matches() {
    for version in [running_product_version().unwrap(), "999.0.0"] {
        let fixture = UpdateFixture::new();
        let host = pending_handoff(&fixture, version, ReleaseTrack::running().unwrap().as_str());
        assert_eq!(status_of(&fixture)["admission"]["decision"], "closed");
        assert!(host.root.join(".licoup-update-handoff").is_file());
        assert!(!host.root.join(".licoup-update-handoff.rejected").exists());
    }
}

#[test]
fn rejected_candidate_waits_for_actual_restoration_before_releasing_barrier() {
    for (version, track) in [("999.0.0", "nightly"), ("999.0.0", "stable")] {
        let fixture = UpdateFixture::new();
        let host = pending_handoff(&fixture, version, track);
        let backup = host.root.join(".licoup-update-backup");
        fs::write(backup.join("old-install"), b"old").unwrap();
        assert!(super::super::reconcile_startup_handoff(&host.root).is_err());
        let handoff = host.root.join(".licoup-update-handoff");
        let rejected = host.root.join(".licoup-update-handoff.rejected");
        assert!(rejected.is_file());
        assert!(
            host.root
                .join("client-state/maintenance-admission.json")
                .is_file()
        );
        // The launcher restores the previous installation, then publishes
        // completion by moving its handoff over the rejection signal.
        let receipt: Value = serde_json::from_slice(&fs::read(&handoff).unwrap()).unwrap();
        let ticket = host.root.join(format!(
            ".licoup-update-ticket-{}",
            receipt["attemptId"].as_str().unwrap()
        ));
        fs::remove_file(ticket).unwrap();
        fs::rename(backup, fixture.root.join("restored")).unwrap();
        fs::rename(handoff, &rejected).unwrap();
        assert_eq!(status_of(&fixture)["phase"], "idle");
        assert!(!rejected.exists());
    }
}

#[test]
fn a_candidate_losing_the_rollback_race_cannot_discard_the_backup() {
    let fixture = UpdateFixture::new();
    let host = pending_handoff(
        &fixture,
        running_product_version().unwrap(),
        ReleaseTrack::running().unwrap().as_str(),
    );
    let old = host.root.join(".licoup-update-backup/old-install");
    fs::write(&old, b"old").unwrap();
    let receipt: Value =
        serde_json::from_slice(&fs::read(host.root.join(".licoup-update-handoff")).unwrap())
            .unwrap();
    let ticket = host.root.join(format!(
        ".licoup-update-ticket-{}",
        receipt["attemptId"].as_str().unwrap()
    ));
    fs::remove_file(ticket).unwrap();
    assert!(super::super::reconcile_startup_handoff(&host.root).is_err());
    assert_eq!(fs::read(old).unwrap(), b"old");
    assert!(
        host.root
            .join("client-state/maintenance-admission.json")
            .is_file()
    );
}
