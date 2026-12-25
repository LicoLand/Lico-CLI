//! Verification precedes dispatch to the native macOS launcher or portable update script.

pub(in crate::domain::client_update) mod macos_integrity;
pub(super) mod plan;
pub(super) mod script;
#[cfg(not(target_os = "macos"))]
mod spawn;

use std::{fs, path::Path};

#[cfg(not(target_os = "macos"))]
use anyhow::{Context, anyhow};
use anyhow::{Result, ensure};
use serde_json::{Value, json};

use super::{
    archive::extract_signed_archive, constants::CLIENT_UPDATE_MODE, model::VerifiedUpdateSelection,
    tree::checked_app_directory,
};
use plan::ApplyPlan;
use script::{ScriptAction, validate_bundle_id_arg, validate_script_paths};
#[cfg(not(target_os = "macos"))]
use script::{apply_script, validate_script_args};
#[cfg(not(target_os = "macos"))]
use spawn::spawn_apply_script;

pub(super) fn apply_live(
    selection: &VerifiedUpdateSelection,
    staged: fs::File,
    params: &Value,
) -> Result<Value> {
    let data_root = super::params::live_data_root(params)?;
    let workspace = super::workspace::attempt(&data_root)?;
    let plan = build_plan(selection, workspace.path(), params, ScriptAction::Apply)?;
    fs::create_dir(&plan.expanded_dir)?;
    extract_signed_archive(selection, staged, &plan.expanded_dir)?;
    validate_expanded_layout(&plan)?;
    let platform_authenticity_verified =
        macos_integrity::verify_platform_update_authenticity(&plan)?;
    #[cfg(target_os = "macos")]
    {
        super::mac_swap::dispatch(&data_root, &plan, selection.receipt(), workspace)?;
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut plan = plan;
        use super::handoff::{BACKUP, HANDOFF, prepare};
        let handoff_path = data_root.join(HANDOFF);
        let backup_path = data_root.join(BACKUP);
        match fs::create_dir(&backup_path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                ensure!(
                    fs::symlink_metadata(&backup_path)?.is_dir()
                        && fs::read_dir(&backup_path)?.next().is_none(),
                    "client update backup is not an empty directory"
                );
            }
            Err(err) => return Err(err).context("client update backup directory failed"),
        }
        let mut receipt = selection.receipt();
        receipt["workspace"] = workspace
            .path()
            .file_name()
            .and_then(|s| s.to_str())
            .context("invalid update workspace")?
            .into();
        let ticket = prepare(&data_root, receipt)?;
        plan.ticket_path = Some(ticket.clone());
        plan.handoff_path = Some(handoff_path.clone());
        plan.backup_path = Some(backup_path);
        let dispatch =
            validate_plan_args(&plan, ScriptAction::Apply).and_then(|()| dispatch_script(&plan));
        if let Err(error) = dispatch {
            // Dispatch failed before ownership could pass to the candidate. The
            // current binary remains authoritative and may clear this pre-handoff
            // claim; after successful dispatch only forward repair is allowed.
            let _lock = super::handoff::lock(&data_root)?;
            if licoup_foundation::platform::file_security::remove_private_state_marker(&ticket)? {
                licoup_foundation::platform::file_security::remove_private_state_marker(
                    &handoff_path,
                )
                .context("failed to clear the pre-dispatch client update handoff")?;
            }
            return Err(error);
        }
        let _ = workspace.keep();
    }
    Ok(json!({
        "ok": true,
        "mode": CLIENT_UPDATE_MODE,
        "phase": "applied",
        "runningVersion": selection.running_version,
        "runningReleaseTrack": selection.running_release_track,
        "targetReleaseTrack": selection.target_release_track,
        "availableVersion": selection.version,
        "targetId": selection.artifact.target_id,
        "installerStrategy": selection.artifact.installer_strategy,
        "installedArtifactId": selection.receipt()["receiptId"],
        "artifactSha256": selection.artifact.sha256,
        "artifactReceipt": selection.receipt(),
        "executed": true,
        "scriptDispatched": true,
        "platformAuthenticityVerified": platform_authenticity_verified,
        "restartRequired": true,
        "preUpdateStateRecord": {
            "runningVersion": selection.running_version,
            "recorded": true,
            "pathRedacted": true,
        },
        "productionReady": false,
        "publicMetadataOnly": true,
        "storeCredentialsRequired": false,
    }))
}

fn build_plan(
    selection: &VerifiedUpdateSelection,
    staged_path: &Path,
    params: &Value,
    action: ScriptAction,
) -> Result<ApplyPlan> {
    let plan = plan::build_apply_plan(selection, staged_path, params, action)?;
    let target = fs::canonicalize(&plan.target_path)?;
    let work = fs::canonicalize(staged_path)?;
    ensure!(
        !work.starts_with(&target) && !target.starts_with(&work),
        "update workspace overlaps installation"
    );
    #[cfg(not(target_os = "macos"))]
    super::workspace::trusted_directory(&plan.install_root)?;
    let path_args = [
        plan.install_root.to_string_lossy().to_string(),
        plan.expanded_dir.to_string_lossy().to_string(),
    ];
    let path_refs = path_args.iter().map(String::as_str).collect::<Vec<_>>();
    validate_script_paths(&path_refs)?;
    if let Some(bundle_id) = plan.bundle_id.as_deref() {
        validate_bundle_id_arg(bundle_id)?;
    }
    Ok(plan)
}

#[cfg(not(target_os = "macos"))]
fn validate_plan_args(plan: &ApplyPlan, action: ScriptAction) -> Result<()> {
    let argv = script_argv(plan, action)?;
    let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    // The macOS app_dir is a signed relative file name, the pid is validated
    // by the plan builder and the bundle id by its own rule; every remaining
    // argv value is a path that must be absolute.
    let mut path_args = vec![plan.install_root.to_string_lossy().to_string()];
    if action == ScriptAction::Apply {
        path_args.push(plan.expanded_dir.to_string_lossy().to_string());
    }
    if let Some(path) = plan.backup_path.as_ref() {
        path_args.push(path.to_string_lossy().to_string());
    }
    if let Some(path) = plan.handoff_path.as_ref() {
        path_args.push(path.to_string_lossy().to_string());
    }
    if let Some(ticket) = &plan.ticket_path {
        path_args.push(ticket.to_string_lossy().into_owned());
    }
    let path_refs: Vec<&str> = path_args.iter().map(String::as_str).collect();
    validate_script_paths(&path_refs)?;
    validate_script_args(&argv_refs)?;
    if let Some(bundle_id) = plan.bundle_id.as_deref() {
        validate_bundle_id_arg(bundle_id)?;
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn dispatch_script(plan: &ApplyPlan) -> Result<()> {
    let template = apply_script(plan.action);
    let script_parent = plan
        .script_path
        .parent()
        .context("client update script path is invalid")?;
    fs::create_dir_all(script_parent).context("failed to create client update script directory")?;
    fs::write(&plan.script_path, template).context("failed to write client update script")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&plan.script_path)?.permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(&plan.script_path, permissions)?;
    }
    let argv = script_argv(plan, plan.action)?;
    spawn_apply_script(plan, &argv)
}

fn validate_expanded_layout(plan: &ApplyPlan) -> Result<()> {
    match &plan.app_dir {
        Some(app_dir) => {
            let _ = checked_app_directory(&plan.expanded_dir, app_dir)?;
        }
        None => {
            let executable_name = if cfg!(windows) { "lico.exe" } else { "lico" };
            let executable = plan.expanded_dir.join(executable_name);
            ensure!(
                executable.is_file(),
                "client update expanded bundle is missing its client executable"
            );
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn script_argv(plan: &ApplyPlan, action: ScriptAction) -> Result<Vec<String>> {
    let mut args = vec![
        plan.install_root.to_string_lossy().into_owned(),
        plan.expanded_dir.to_string_lossy().into_owned(),
        plan.gui_pid.clone(),
    ];
    if action == ScriptAction::Apply {
        args.push(
            plan.backup_path
                .as_ref()
                .ok_or_else(|| anyhow!("client update pre-claim backup path is missing"))?
                .to_string_lossy()
                .to_string(),
        );
        args.push(
            plan.handoff_path
                .as_ref()
                .ok_or_else(|| anyhow!("client update handoff path is missing"))?
                .to_string_lossy()
                .to_string(),
        );
        args.push(
            plan.ticket_path
                .as_ref()
                .context("client update claim ticket is missing")?
                .to_string_lossy()
                .into_owned(),
        );
    }
    Ok(args)
}
