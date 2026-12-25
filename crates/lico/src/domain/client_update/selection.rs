use anyhow::{Result, anyhow, ensure};
use serde_json::Value;

use super::{
    constants::CLIENT_UPDATE_MANIFEST_SCHEMA,
    keys::load_public_keys,
    metadata::{load_manifest, load_revocation_list},
    model::VerifiedManifest,
    params::{
        product_version, selected_target_id, target_release_track, validate_public_identifier,
    },
    release::select_highest_release,
    revocation::enforce_revocation_policy,
    signature::verify_manifest_role_signatures,
};

pub(super) fn verify_update_selection(params: &Value) -> Result<VerifiedManifest> {
    let running_track = crate::domain::product_identity::ReleaseTrack::running()?;
    let target_track = target_release_track(params)?;
    let current_version = product_version(params)?;
    let target_id = selected_target_id(params)?;
    let manifest = load_manifest(params)?;
    ensure!(
        manifest.is_object(),
        "client update manifest must be an object"
    );
    ensure_exact_object_keys(
        &manifest,
        &[
            "schemaVersion",
            "releaseTrack",
            "releaseTrackPolicy",
            "releases",
            "signatures",
        ],
        "client update manifest contract is not closed",
    )?;
    ensure!(
        manifest.get("schemaVersion").and_then(Value::as_str)
            == Some(CLIENT_UPDATE_MANIFEST_SCHEMA),
        "client update manifest schema is unsupported"
    );
    ensure!(
        manifest.get("releaseTrack").and_then(Value::as_str) == Some(target_track.as_str()),
        "client update manifest release track does not match the selected track"
    );
    let offline_root_key_id = manifest
        .pointer("/releaseTrackPolicy/offlineRootKeyId")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("client update offlineRootKeyId is required"))?;
    let online_signing_key_id = manifest
        .pointer("/releaseTrackPolicy/onlineSigningKeyId")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("client update onlineSigningKeyId is required"))?;
    validate_public_identifier(offline_root_key_id, "client update offlineRootKeyId")?;
    validate_public_identifier(online_signing_key_id, "client update onlineSigningKeyId")?;
    ensure!(
        offline_root_key_id != online_signing_key_id,
        "client update offline root and online signing keys must be distinct"
    );
    let public_keys = load_public_keys(params)?;
    let verified_key_ids = verify_manifest_role_signatures(
        &manifest,
        &public_keys,
        offline_root_key_id,
        online_signing_key_id,
    )?;
    let selected_release = select_highest_release(
        &manifest,
        &current_version,
        &target_id,
        target_track == crate::domain::product_identity::ReleaseTrack::Stable,
    )?;
    let verified = VerifiedManifest::from_selection(
        running_track.as_str().to_owned(),
        target_track.as_str().to_owned(),
        current_version,
        verified_key_ids,
        &manifest,
        selected_release
            .as_ref()
            .map(|selected| (selected.artifact.clone(), selected.release)),
    );
    let revocation = load_revocation_list(params)?;
    enforce_revocation_policy(
        &manifest,
        revocation.as_ref(),
        &public_keys,
        offline_root_key_id,
        online_signing_key_id,
        target_track.as_str(),
        verified.selected.as_ref(),
    )?;
    Ok(verified)
}

pub(super) fn ensure_exact_object_keys(
    value: &Value,
    expected: &[&str],
    message: &'static str,
) -> Result<()> {
    let object = value.as_object().ok_or_else(|| anyhow!(message))?;
    ensure!(
        object.len() == expected.len() && expected.iter().all(|field| object.contains_key(*field)),
        message
    );
    Ok(())
}

pub(super) fn require_available_selection(
    params: &Value,
) -> Result<super::model::VerifiedUpdateSelection> {
    let (effective, receipt_id) = super::receipt::params_with_bound_track(params)?;
    let selection = verify_update_selection(&effective)?
        .selected
        .ok_or_else(|| anyhow!("client update has no eligible signed release for this client"))?;
    super::receipt::ensure_selection_matches(&selection, &receipt_id)?;
    Ok(selection)
}
