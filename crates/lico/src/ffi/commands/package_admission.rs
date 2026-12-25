use super::*;

/// Serve one requested resource of an installed release.
///
/// The requested kind is read through the host contract's own vocabulary and the
/// requested identity through the contract's own namespaced-identity rule, so a
/// request this client cannot own is refused before any state moves. The release
/// is then entered into served state and the selection asks the host for exactly
/// the resource that was requested: a resource the release does not declare is a
/// refusal, not a default.
pub(super) fn select_release_resource(
    data_home: &Path,
    package_id: &str,
    version: &str,
    kind_text: &str,
    resource_id: &str,
) -> Result<Value, ApplicationFailure> {
    let Some(kind) = ResourceKind::ALL
        .into_iter()
        .find(|kind| kind.as_str() == kind_text)
    else {
        return Err(crate::platform::extension_packages::refusal(
            "package_resource_kind_unknown",
            ACTIVATION_STAGE,
        )
        .with_field("kind")
        .with_presentation_arg("kind", kind_text));
    };
    if !is_namespaced(resource_id) {
        return Err(crate::platform::extension_packages::refusal(
            "package_resource_identity_invalid",
            ACTIVATION_STAGE,
        )
        .with_field("resourceId")
        .with_presentation_arg("resource", resource_id));
    }
    let store = PackageStore::open(&paths::package_store_root(data_home))?;
    if store.installed_version(package_id, version)?.is_none() {
        return Err(crate::platform::extension_packages::refusal(
            "package_not_installed",
            ACTIVATION_STAGE,
        )
        .with_field("packageId")
        .with_presentation_arg("package", package_id));
    }
    if !switched_on(store.root(), package_id, version)? {
        return Err(crate::platform::extension_packages::refusal(
            "package_version_disabled",
            ACTIVATION_STAGE,
        )
        .with_field("version")
        .with_presentation_arg("package", package_id)
        .with_presentation_arg("version", version));
    }
    let resources = store.installed_resources(package_id, version)?;
    // A resource this release does not declare is refused before the host
    // moves: a request that cannot be served must not republish the document
    // the client is already reading.
    let declared = resources
        .iter()
        .find(|resource| resource.id() == resource_id);
    match declared {
        None => {
            return Err(crate::platform::extension_packages::refusal(
                "package_resource_not_installed",
                ACTIVATION_STAGE,
            )
            .with_field("resourceId")
            .with_presentation_arg("resource", resource_id)
            .with_presentation_arg("kind", kind.as_str()));
        }
        Some(resource) if resource.kind() != kind => {
            return Err(crate::platform::extension_packages::refusal(
                "package_resource_kind_mismatch",
                ACTIVATION_STAGE,
            )
            .with_field("resourceId")
            .with_presentation_arg("resource", resource_id)
            .with_presentation_arg("kind", kind.as_str())
            .with_presentation_arg("actualKind", resource.kind().as_str()));
        }
        _ => {}
    }
    let package_generation = store.committed_releases(package_id, version)?;
    let prepared = PreparedGeneration::new(package_id, version, package_generation, resources)?;
    // The route holds the close-admission barrier for the generation it enters
    // into served state.
    let mut host = ResourceHost::with_admission(data_home, Arc::new(HeldBarrier));
    let outcome = host.begin_replacement(&prepared)?.commit();
    // The selection publishes the revision it moved, and a request this release
    // does not declare leaves the host exactly as it was.
    let selection = host.select(kind, resource_id)?;
    Ok(json!({
        "packageId": outcome.package_id,
        "packageGeneration": outcome.package_generation,
        "revision": selection.revision,
        "planPublished": outcome.plan_published && host.document_failure().is_none(),
        "resources": host.available().count(),
    }))
}

/// Take the close-admission barrier for one admitted package operation.
pub(super) fn hold_admission(data_home: &Path) -> Result<(), ApplicationFailure> {
    crate::domain::work_admission::hold_package_activation_admission(data_home)
        .map_err(|code| ApplicationFailure::retryable(code, GUARD_STAGE).with_field("maintenance"))
}

/// Take the close-admission barrier for one admitted package operation and
/// retire it again.
///
/// This is the guard's own package-activation pair — the same two calls the
/// caller that really replaces bytes takes around its change. It runs here
/// because nothing is changed yet: an admitted route must not leave admission
/// closed on a host that was never switched.
pub(super) fn hold_and_retire_admission(data_home: &Path) -> Result<(), ApplicationFailure> {
    hold_admission(data_home)?;
    crate::domain::work_admission::release_maintenance_admission(data_home)
        .map_err(|code| ApplicationFailure::retryable(code, GUARD_STAGE).with_field("maintenance"))
}

/// The native idle guard's verdict for one data home, in the maintenance seam's
/// vocabulary.
///
/// The guard's decision is the domain's and the seam is the platform's, so the
/// composition that knows both reads it here and hands it in. A decision that
/// cannot be read is [`IdleVerdict::Unavailable`], which the seam refuses: a
/// host whose state is unreadable is not an idle host.
pub(super) fn maintenance_verdict(data_home: &Path) -> IdleVerdict {
    let Ok(admission) = crate::domain::work_admission::WorkAdmission::open(data_home).admission()
    else {
        return IdleVerdict::Unavailable;
    };
    match admission.decision {
        crate::domain::work_admission::AdmissionDecision::Idle => IdleVerdict::Idle,
        crate::domain::work_admission::AdmissionDecision::Blocked => IdleVerdict::Busy,
        crate::domain::work_admission::AdmissionDecision::Closed => IdleVerdict::Closed,
    }
}
