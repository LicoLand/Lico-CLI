//! Command routing and bulkhead owner for `licoup system`.

use licoup_cmd_types::{
    CommandError, CommandResponse, DomainChannel, DomainDescriptor, DomainId, LockPolicy,
    RouteResolution, RouteSpec, map_legacy_by_routes, run_with_bulkhead, validate_domain_args,
};

const fn route(
    path: &'static [&'static str],
    legacy_path: &'static [&'static str],
    lock_policy: LockPolicy,
    summary: &'static str,
) -> RouteSpec {
    RouteSpec {
        path,
        legacy_path,
        lock_policy,
        summary,
    }
}

pub const ROUTES: &[RouteSpec] = &[
    route(
        &["system", "state", "get"],
        &["state", "get"],
        LockPolicy::None,
        "Read client state collection",
    ),
    route(
        &["system", "state", "set"],
        &["state", "set"],
        LockPolicy::None,
        "Write client state collection",
    ),
    route(
        &["system", "data-home", "status"],
        &[],
        LockPolicy::None,
        "Inspect portable data-home status",
    ),
    route(
        &["system", "data-home", "relocate"],
        &[],
        LockPolicy::ExclusiveDataHome,
        "Relocate portable data home",
    ),
    route(
        &["system", "data-home", "recover"],
        &[],
        LockPolicy::ExclusiveDataHome,
        "Recover portable data-home selection",
    ),
    route(
        &["system", "data-home", "cleanup"],
        &[],
        LockPolicy::ExclusiveDataHome,
        "Clean up previous portable data home",
    ),
    route(
        &["system", "snapshots", "list"],
        &["snapshots", "list"],
        LockPolicy::None,
        "List snapshots",
    ),
    route(
        &["system", "snapshots", "restore"],
        &["snapshots", "restore"],
        LockPolicy::None,
        "Restore a snapshot",
    ),
    route(
        &["system", "snapshots", "collect"],
        &["snapshots", "collect"],
        LockPolicy::None,
        "Collect a snapshot",
    ),
    route(
        &["system", "snapshots", "root", "get"],
        &["snapshots", "root", "get"],
        LockPolicy::None,
        "Get snapshot root",
    ),
    route(
        &["system", "snapshots", "root", "set"],
        &["snapshots", "root", "set"],
        LockPolicy::None,
        "Set snapshot root",
    ),
    route(
        &["system", "snapshots", "profiles", "list"],
        &["snapshots", "profiles", "list"],
        LockPolicy::None,
        "List snapshot profiles",
    ),
    route(
        &["system", "snapshots", "profiles", "get"],
        &["snapshots", "profiles", "get"],
        LockPolicy::None,
        "Get snapshot profile",
    ),
    route(
        &["system", "snapshots", "profiles", "import"],
        &["snapshots", "profiles", "import"],
        LockPolicy::None,
        "Import snapshot profile",
    ),
    route(
        &["system", "snapshots", "archive", "collect"],
        &["snapshots", "archive", "collect"],
        LockPolicy::None,
        "Collect archive",
    ),
    route(
        &["system", "snapshots", "archive", "run"],
        &["snapshots", "archive", "run"],
        LockPolicy::None,
        "Run archive",
    ),
    route(
        &["system", "snapshots", "archive", "verify"],
        &["snapshots", "archive", "verify"],
        LockPolicy::None,
        "Verify archive",
    ),
    route(
        &["system", "snapshots", "archive", "report"],
        &["snapshots", "archive", "report"],
        LockPolicy::None,
        "Report archive status",
    ),
    route(
        &["system", "snapshots", "archive", "jobs", "preview"],
        &["snapshots", "archive", "jobs", "preview"],
        LockPolicy::None,
        "Preview archive job",
    ),
    route(
        &["system", "snapshots", "archive", "jobs", "create"],
        &["snapshots", "archive", "jobs", "create"],
        LockPolicy::None,
        "Create archive job",
    ),
    route(
        &["system", "snapshots", "archive", "jobs", "status"],
        &["snapshots", "archive", "jobs", "status"],
        LockPolicy::None,
        "Archive job status",
    ),
    route(
        &["system", "snapshots", "archive", "jobs", "list"],
        &["snapshots", "archive", "jobs", "list"],
        LockPolicy::None,
        "List archive jobs",
    ),
    route(
        &["system", "snapshots", "archive", "jobs", "events"],
        &["snapshots", "archive", "jobs", "events"],
        LockPolicy::None,
        "List archive job events",
    ),
    route(
        &["system", "snapshots", "archive", "jobs", "cancel"],
        &["snapshots", "archive", "jobs", "cancel"],
        LockPolicy::None,
        "Cancel archive job",
    ),
    route(
        &["system", "snapshots", "archive", "jobs", "drain"],
        &["snapshots", "archive", "jobs", "drain"],
        LockPolicy::None,
        "Drain archive job",
    ),
    route(
        &["system", "snapshots", "collections", "list"],
        &["snapshots", "collections", "list"],
        LockPolicy::None,
        "List snapshot collections",
    ),
    route(
        &["system", "backup", "export"],
        &["backup", "export"],
        LockPolicy::ExclusiveDataHome,
        "Export full backup archive",
    ),
    route(
        &["system", "backup", "import"],
        &["backup", "import"],
        LockPolicy::ExclusiveDataHome,
        "Import full backup archive",
    ),
    route(
        &["system", "autostart", "status"],
        &["autostart", "status"],
        LockPolicy::None,
        "Inspect autostart status",
    ),
    route(
        &["system", "autostart", "set"],
        &["autostart", "set"],
        LockPolicy::None,
        "Configure autostart",
    ),
    route(
        &["system", "autostart", "prepare-mcp"],
        &["autostart", "prepare-mcp"],
        LockPolicy::None,
        "Prepare MCP autostart",
    ),
    route(
        &["system", "update", "status"],
        &["update", "status"],
        LockPolicy::None,
        "Inspect client update status",
    ),
    route(
        &["system", "update", "check"],
        &["update", "check"],
        LockPolicy::None,
        "Check for client updates",
    ),
    route(
        &["system", "update", "download"],
        &["update", "download"],
        LockPolicy::None,
        "Download client update",
    ),
    route(
        &["system", "update", "verify"],
        &["update", "verify"],
        LockPolicy::None,
        "Verify downloaded client update",
    ),
    route(
        &["system", "update", "apply"],
        &["update", "apply"],
        LockPolicy::None,
        "Apply downloaded client update",
    ),
    route(
        &["system", "self-update"],
        &["self-update"],
        LockPolicy::None,
        "Check or apply CLI self-update",
    ),
];

pub const fn descriptor() -> DomainDescriptor {
    DomainDescriptor {
        id: DomainId::System,
        prefix: "system",
        channel: DomainChannel::OneShot,
        default_lock_policy: LockPolicy::None,
        summary: "Client state, portable data-home operations, snapshots, backups, autostart, and updates.",
        routes: ROUTES,
    }
}

pub fn resolve_canonical(sub_args: &[String]) -> Result<RouteResolution, CommandError> {
    validate_domain_args(&descriptor(), sub_args)
}

pub fn map_legacy(args: &[String]) -> Option<Vec<String>> {
    map_legacy_by_routes(ROUTES, args)
}

pub fn execute_bulkhead<F>(sub_args: &[String], runner: F) -> Result<CommandResponse, CommandError>
where
    F: FnOnce(RouteResolution) -> Result<CommandResponse, CommandError>,
{
    run_with_bulkhead(DomainId::System, || {
        let resolution = resolve_canonical(sub_args)?;
        runner(resolution)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|i| (*i).to_owned()).collect()
    }

    #[test]
    fn enforces_exclusive_lock_policy_only_for_relocation_and_backup() {
        assert_eq!(
            resolve_canonical(&s(&["state", "get"]))
                .unwrap()
                .lock_policy,
            LockPolicy::None
        );
        assert_eq!(
            resolve_canonical(&s(&["data-home", "status"]))
                .unwrap()
                .lock_policy,
            LockPolicy::None
        );
        assert_eq!(
            resolve_canonical(&s(&["data-home", "relocate"]))
                .unwrap()
                .lock_policy,
            LockPolicy::ExclusiveDataHome
        );
        assert_eq!(
            resolve_canonical(&s(&["backup", "export"]))
                .unwrap()
                .lock_policy,
            LockPolicy::ExclusiveDataHome
        );
    }
}
