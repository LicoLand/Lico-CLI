//! Host-mediated peer coordination and carrier handoff broker for C14 `host.peer.*`.
//!
//! Stores canonical coordination state per plugin under
//! `<data_home>/extension-peer/<plugin_id>/coordination.json` with `0700`/`0600`
//! permissions, atomic writes, and revision CAS semantics so confined plugins
//! never touch sibling profiles or Unix sockets outside their sandbox.

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};

use fs2::FileExt;
use lico_application::ApplicationFailure;
use lico_extension_contracts::host_bridge::{
    HostPeerHandoffRequest, HostPeerSyncCoordinationRequest, is_safe_storage_id,
    is_valid_carrier_owner,
};
use serde::{Deserialize, Serialize};

use crate::platform::extension_packages::{
    ensure_private_directory, now_unix_ms, read_bounded_text, refusal, replace_file_atomically,
};

const STAGE: &str = "extension/host-peer";
const PEER_DIR: &str = "extension-peer";
const COORDINATION_SCHEMA: &str = "licoup.extension-peer-coordination.v1";
const COORDINATION_FILE: &str = "coordination.json";
const LOCK_FILE: &str = ".peer.lock";
const MAX_COORDINATION_BYTES: usize = 32 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerCoordinationRecord {
    pub schema: String,
    pub plugin_id: String,
    pub revision: u64,
    pub updated_at_unix_ms: i64,
    pub updated_by: String,
    pub carrier_owner: String,
    pub auto_takeover_by_licoup: bool,
    pub auto_forward_to_licoup: bool,
}

impl PeerCoordinationRecord {
    fn default_for(plugin_id: &str) -> Self {
        Self {
            schema: COORDINATION_SCHEMA.to_owned(),
            plugin_id: plugin_id.to_owned(),
            revision: 0,
            updated_at_unix_ms: 0,
            updated_by: "none".to_owned(),
            carrier_owner: "none".to_owned(),
            auto_takeover_by_licoup: false,
            auto_forward_to_licoup: false,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerHandoffResult {
    pub ok: bool,
    pub plugin_id: String,
    pub previous_owner: String,
    pub carrier_owner: String,
    pub revision: u64,
    pub drained: bool,
    pub transition: String,
}

pub(crate) struct HostPeerBroker {
    root: PathBuf,
}

impl HostPeerBroker {
    pub(crate) fn open(data_home: &Path) -> Self {
        Self {
            root: data_home.join(PEER_DIR),
        }
    }

    fn validate_plugin_id(plugin_id: &str) -> Result<(), ApplicationFailure> {
        if !is_safe_storage_id(plugin_id) {
            return Err(refusal("host_peer_namespace_invalid", STAGE).with_field("pluginId"));
        }
        Ok(())
    }

    fn with_lock<T>(
        &self,
        plugin_id: &str,
        f: impl FnOnce() -> Result<T, ApplicationFailure>,
    ) -> Result<T, ApplicationFailure> {
        let dir = self.root.join(plugin_id);
        ensure_private_directory(&dir)?;
        let lock_path = dir.join(LOCK_FILE);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|_| refusal("host_peer_storage_unavailable", STAGE))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600));
        }
        file.lock_exclusive()
            .map_err(|_| refusal("host_peer_storage_unavailable", STAGE))?;
        let res = f();
        let _ = file.unlock();
        res
    }

    fn coord_path(&self, plugin_id: &str) -> PathBuf {
        self.root.join(plugin_id).join(COORDINATION_FILE)
    }

    fn load_unlocked(&self, plugin_id: &str) -> Result<PeerCoordinationRecord, ApplicationFailure> {
        let path = self.coord_path(plugin_id);
        let Some(text) = read_bounded_text(&path, MAX_COORDINATION_BYTES)? else {
            return Ok(PeerCoordinationRecord::default_for(plugin_id));
        };
        let record: PeerCoordinationRecord =
            serde_json::from_str(&text).map_err(|_| refusal("host_peer_record_invalid", STAGE))?;
        Ok(record)
    }

    fn save_unlocked(
        &self,
        plugin_id: &str,
        record: &PeerCoordinationRecord,
    ) -> Result<(), ApplicationFailure> {
        let text = serde_json::to_string_pretty(record)
            .map_err(|_| refusal("host_peer_record_invalid", STAGE))?;
        replace_file_atomically(&self.coord_path(plugin_id), &text)
    }

    pub(crate) fn status(
        &self,
        plugin_id: &str,
    ) -> Result<PeerCoordinationRecord, ApplicationFailure> {
        Self::validate_plugin_id(plugin_id)?;
        let path = self.coord_path(plugin_id);
        let Some(text) = read_bounded_text(&path, MAX_COORDINATION_BYTES)? else {
            return Ok(PeerCoordinationRecord::default_for(plugin_id));
        };
        serde_json::from_str(&text).map_err(|_| refusal("host_peer_record_invalid", STAGE))
    }

    pub(crate) fn sync_coordination(
        &self,
        plugin_id: &str,
        request: &HostPeerSyncCoordinationRequest,
    ) -> Result<PeerCoordinationRecord, ApplicationFailure> {
        Self::validate_plugin_id(plugin_id)?;
        request.validate()?;
        self.with_lock(plugin_id, || {
            let mut record = self.load_unlocked(plugin_id)?;
            if let Some(expected) = request.expected_revision
                && record.revision != expected
            {
                return Err(refusal("peer_coordination_conflict", STAGE)
                    .with_field("expectedRevision")
                    .with_presentation_arg("currentRevision", &record.revision.to_string()));
            }
            if let Some(takeover) = request.auto_takeover_by_licoup {
                record.auto_takeover_by_licoup = takeover;
            }
            if let Some(forward) = request.auto_forward_to_licoup {
                record.auto_forward_to_licoup = forward;
            }
            if let Some(updated_by) = request.updated_by.as_deref() {
                record.updated_by = updated_by.to_owned();
            }
            record.revision = record.revision.saturating_add(1);
            record.updated_at_unix_ms = now_unix_ms();
            self.save_unlocked(plugin_id, &record)?;
            Ok(record)
        })
    }

    pub(crate) fn set_carrier_owner(
        &self,
        plugin_id: &str,
        target_owner: &str,
        expected_revision: Option<u64>,
        drain: bool,
        requested_by: &str,
    ) -> Result<PeerHandoffResult, ApplicationFailure> {
        Self::validate_plugin_id(plugin_id)?;
        if !is_valid_carrier_owner(target_owner) || !is_valid_carrier_owner(requested_by) {
            return Err(refusal("host_peer_request_invalid", STAGE).with_field("targetOwner"));
        }
        self.with_lock(plugin_id, || {
            let mut record = self.load_unlocked(plugin_id)?;
            if let Some(expected) = expected_revision
                && record.revision != expected
            {
                return Err(refusal("peer_coordination_conflict", STAGE)
                    .with_field("expectedRevision")
                    .with_presentation_arg("currentRevision", &record.revision.to_string()));
            }
            let previous_owner = record.carrier_owner.clone();
            let transition = format!("{previous_owner}->{target_owner}");
            record.carrier_owner = target_owner.to_owned();
            record.updated_by = requested_by.to_owned();
            record.revision = record.revision.saturating_add(1);
            record.updated_at_unix_ms = now_unix_ms();
            self.save_unlocked(plugin_id, &record)?;
            Ok(PeerHandoffResult {
                ok: true,
                plugin_id: plugin_id.to_owned(),
                previous_owner,
                carrier_owner: record.carrier_owner,
                revision: record.revision,
                drained: drain,
                transition,
            })
        })
    }

    pub(crate) fn request_handoff(
        &self,
        plugin_id: &str,
        request: &HostPeerHandoffRequest,
    ) -> Result<PeerHandoffResult, ApplicationFailure> {
        request.validate()?;
        let requested_by = request.requested_by.as_deref().unwrap_or("licoup-plugin");
        self.set_carrier_owner(
            plugin_id,
            &request.target_owner,
            request.expected_revision,
            request.drain,
            requested_by,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_broker_tracks_revision_cas_and_bidirectional_handoff() {
        let dir = tempfile::tempdir().expect("tempdir");
        let broker = HostPeerBroker::open(dir.path());

        let initial = broker.status("io.example.entry").unwrap();
        assert_eq!(initial.carrier_owner, "none");
        assert_eq!(initial.revision, 0);

        let synced = broker
            .sync_coordination(
                "io.example.entry",
                &HostPeerSyncCoordinationRequest {
                    expected_revision: Some(0),
                    auto_takeover_by_licoup: Some(true),
                    auto_forward_to_licoup: Some(false),
                    updated_by: Some("standalone".to_owned()),
                },
            )
            .unwrap();
        assert_eq!(synced.revision, 1);
        assert!(synced.auto_takeover_by_licoup);

        // Stale CAS fails cleanly.
        assert_eq!(
            broker
                .sync_coordination(
                    "io.example.entry",
                    &HostPeerSyncCoordinationRequest {
                        expected_revision: Some(0),
                        auto_takeover_by_licoup: Some(false),
                        ..Default::default()
                    },
                )
                .unwrap_err()
                .code,
            "peer_coordination_conflict"
        );

        let to_plugin = broker
            .request_handoff(
                "io.example.entry",
                &HostPeerHandoffRequest {
                    target_owner: "licoup-plugin".to_owned(),
                    expected_revision: Some(1),
                    drain: true,
                    requested_by: Some("licoup-plugin".to_owned()),
                },
            )
            .unwrap();
        assert_eq!(to_plugin.transition, "none->licoup-plugin");
        assert_eq!(to_plugin.revision, 2);

        let to_standalone = broker
            .request_handoff(
                "io.example.entry",
                &HostPeerHandoffRequest {
                    target_owner: "standalone".to_owned(),
                    expected_revision: Some(2),
                    drain: true,
                    requested_by: Some("standalone".to_owned()),
                },
            )
            .unwrap();
        assert_eq!(to_standalone.transition, "licoup-plugin->standalone");
        assert_eq!(to_standalone.carrier_owner, "standalone");
    }
}
