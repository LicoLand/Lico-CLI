use anyhow::Result;
use serde_json::{Value, json};

use super::{
    constants::CLIENT_UPDATE_MODE, model::VerifiedUpdateSelection,
    selection::require_available_selection, staging::verify_staged_artifact_to,
};

pub fn verify(params: &Value) -> Result<Value> {
    let root = super::params::optional_data_root(params)?;
    let selection = verify_staged_selection(params)?;
    let (_, production_ready, admission) = super::status::maintenance_admission(root);
    Ok(json!({
        "ok": true,
        "mode": CLIENT_UPDATE_MODE,
        "phase": "verified",
        "runningVersion": selection.running_version,
        "runningReleaseTrack": selection.running_release_track,
        "targetReleaseTrack": selection.target_release_track,
        "availableVersion": selection.version,
        "targetId": selection.artifact.target_id,
        "stagedArtifactId": selection.receipt()["receiptId"],
        "artifactSha256": selection.artifact.sha256,
        "artifactReceipt": selection.receipt(),
        "manifestVerified": true,
        "digestMatched": true,
        "productionReady": production_ready,
        "allowsMaintenance": production_ready,
        "admission": admission,
        "publicMetadataOnly": true,
    }))
}

pub(super) fn verify_staged_selection(params: &Value) -> Result<VerifiedUpdateSelection> {
    let selection = require_available_selection(params)?;
    verify_staged_artifact_to(params, &selection.artifact, std::io::sink())?;
    Ok(selection)
}
