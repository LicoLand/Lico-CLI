use super::*;

/// The inputs one collect needs to release a package's registrations.
pub(super) fn release_inputs(value: &Value) -> Result<ReleaseInputs> {
    let mut inputs = ReleaseInputs::none();
    if let Some(provider) = value.get("providerMcp").filter(|value| !value.is_null()) {
        let kind = match provider.get("kind").and_then(Value::as_str) {
            Some("antigravity") => {
                crate::platform::provider_mcp_registration::ProviderConfigKind::Antigravity
            }
            Some("claude-code") => {
                crate::platform::provider_mcp_registration::ProviderConfigKind::ClaudeCode
            }
            Some("codex") => crate::platform::provider_mcp_registration::ProviderConfigKind::Codex,
            _ => return Err(anyhow!("package_registration_provider_unknown")),
        };
        inputs = inputs.with_provider_mcp(ProviderMcpRelease {
            kind,
            connector: PathBuf::from(
                provider
                    .get("connector")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("package_registration_connector_missing"))?,
            ),
            config_path: PathBuf::from(
                provider
                    .get("configPath")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("package_registration_config_path_missing"))?,
            ),
            approved_digest: provider
                .get("approvedDigest")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("package_registration_approval_missing"))?
                .to_owned(),
        });
    }
    Ok(inputs)
}

/// The data home one route was given.
///
/// It takes the value the handler already read through its own typed accessor:
/// the carrier never travels as a value, so a handler cannot hand its admitted
/// arguments to something that does not know what was admitted.
pub(super) fn resolve_data_home(root: &str) -> Result<PathBuf> {
    let root = PathBuf::from(root);
    if !root.is_absolute() {
        return Err(anyhow!("package_data_root_must_be_absolute"));
    }
    Ok(root)
}

/// Open the package store at the layout owner's root for one data home.
pub(super) fn open_store(data_home: &Path) -> Result<PackageStore> {
    let root = paths::package_store_root(data_home);
    PackageStore::open(&root).map_err(as_handler_error)
}

/// The archive one route was given.
pub(super) fn resolve_archive(path: &str) -> Result<PathBuf> {
    let path = PathBuf::from(path);
    if !path.is_absolute() {
        return Err(anyhow!("package_archive_must_be_absolute"));
    }
    Ok(path)
}

/// Read one local archive, bounded before it is parsed.
pub(super) fn read_archive(path: &Path) -> Result<Vec<u8>> {
    let metadata =
        std::fs::symlink_metadata(path).map_err(|_| anyhow!("package_archive_unavailable"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(anyhow!("package_archive_not_a_file"));
    }
    if metadata.len() > MAX_ARCHIVE_BYTES {
        return Err(anyhow!("package_archive_too_large"));
    }
    std::fs::read(path).map_err(|_| anyhow!("package_archive_unavailable"))
}

/// A digest with its algorithm named, so a token can never be read as bare bytes.
pub(super) fn prefixed_digest(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("sha256:{}", hex(&hasher.finalize()))
}

pub(super) fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
        text.push(char::from_digit(u32::from(byte & 0x0f), 16).unwrap_or('0'));
    }
    text
}

pub(super) fn installed_package(
    package: &crate::platform::extension_packages::InstalledPackage,
    enabled: bool,
) -> Value {
    json!({
        "packageId": package.package_id,
        "version": package.version,
        "digest": package.digest,
        "source": package_source(package),
        "trustChannel": lifecycle_name(package.trust_channel),
        "installedAtUnixMs": package.installed_at_unix_ms,
        "compressedBytes": package.compressed_bytes,
        "expandedBytes": package.expanded_bytes,
        "entryCount": package.entry_count,
        "enabled": enabled,
        "runtimeRef": package.runtime_ref,
        "registrations": package
            .registrations
            .iter()
            .map(|registration| json!({
                "owner": registration.owner.wire_name(),
                "key": registration.key,
                "ownerModule": registration.owner.owner_module(),
            }))
            .collect::<Vec<_>>(),
    })
}

pub(super) fn package_source(
    package: &crate::platform::extension_packages::InstalledPackage,
) -> &'static str {
    use lico_extension_contracts::deployment::PackageSource;
    match package.source {
        PackageSource::LocalImport => "local-import",
        PackageSource::LocalDirectory => "local-directory",
        PackageSource::OfficialDirectory => "official-directory",
        PackageSource::ThirdPartyDirectory => "third-party-directory",
    }
}

pub(super) fn uninstall_plan_json(
    plan: &crate::platform::extension_packages::UninstallPlan,
) -> Value {
    json!({
        "packageId": plan.package_id,
        "version": plan.version,
        "reverseDependencies": plan.reverse_dependencies,
        "runningInstances": plan.running_instances,
        "inFlight": plan.in_flight,
        "exclusiveBytes": plan.exclusive_bytes,
        "sharedRuntimeRef": plan.shared_runtime_ref,
        "registrations": plan
            .registrations
            .iter()
            .map(|registration| json!({
                "owner": registration.owner.wire_name(),
                "key": registration.key,
                "ownerModule": registration.owner.owner_module(),
            }))
            .collect::<Vec<_>>(),
    })
}

pub(super) fn recovery_report(
    report: &crate::platform::extension_packages::RecoveryReport,
) -> Value {
    json!({
        "abandonedStages": report
            .abandoned
            .iter()
            .map(|stage| json!({
                "packageId": stage.package_id,
                "version": stage.version,
                "reclaimedBytes": stage.reclaimed_bytes,
            }))
            .collect::<Vec<_>>(),
        "installedUntouched": report.installed_untouched,
        "reclaimedBytes": report.reclaimed_bytes,
        "removalsFinished": report.finished_removals,
        "clean": report.is_clean(),
    })
}

pub(super) const fn lifecycle_name(state: PackageLifecycle) -> &'static str {
    match state {
        PackageLifecycle::Available => "available",
        PackageLifecycle::Downloaded => "downloaded",
        PackageLifecycle::Verified => "verified",
        PackageLifecycle::LocalApproved => "local-approved",
        PackageLifecycle::Staged => "staged",
        PackageLifecycle::Installed => "installed",
    }
}

/// The envelope every successful package route publishes.
pub(super) fn report(mut body: Value) -> CliExecution {
    if let Some(object) = body.as_object_mut() {
        object.insert("schemaVersion".to_owned(), json!(SCHEMA));
        object.insert("isError".to_owned(), json!(false));
    }
    CliExecution::Json(body)
}

/// The envelope a package refusal publishes.
pub(super) fn refusal(code: &str, reason: &str) -> CliExecution {
    CliExecution::Json(json!({
        "schemaVersion": SCHEMA,
        "isError": true,
        "reasonCode": code,
        "reason": reason,
    }))
}

pub(super) fn failure_report(operation: &str, failure: &ApplicationFailure) -> CliExecution {
    CliExecution::Json(failure_body(operation, failure))
}

/// The envelope one platform refusal publishes, for a route that has already
/// decided its own report shape.
pub(super) fn failure_body(operation: &str, failure: &ApplicationFailure) -> Value {
    json!({
        "schemaVersion": SCHEMA,
        "isError": true,
        "operation": operation,
        "reasonCode": failure.code,
        "stage": failure.stage,
        "component": failure.component.as_ref(),
        "retryable": failure.retryable,
        "effect": match failure.effect {
            lico_application::EffectCertainty::NotAttempted => "not-attempted",
            lico_application::EffectCertainty::Uncertain => "uncertain",
            lico_application::EffectCertainty::Applied => "applied",
        },
        "recovery": failure.recovery.cli_wire(),
    })
}

/// A platform refusal is a fact about the package, so it travels as one.
///
/// The handler's `Result` is for request-shape problems; a package fact is
/// reported in the envelope rather than turned into a transport error.
pub(super) fn as_handler_error(failure: ApplicationFailure) -> anyhow::Error {
    anyhow!("{failure}")
}
