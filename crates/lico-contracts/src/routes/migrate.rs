//! Canonical route specification for `lico migrate`.

use crate::domains::{
    CommandError, CommandResponse, DomainChannel, DomainDescriptor, DomainId, LockPolicy,
    RouteResolution, RouteSpec, run_with_bulkhead, validate_domain_args,
};

const fn route(path: &'static [&'static str], summary: &'static str) -> RouteSpec {
    RouteSpec {
        path,
        legacy_path: &[],
        lock_policy: LockPolicy::None,
        summary,
    }
}

pub const ROUTES: &[RouteSpec] = &[
    route(
        &["migrate", "status"],
        "Inspect pending migrations and backup status",
    ),
    route(
        &["migrate", "patch", "check"],
        "Check for available hot-patch updates",
    ),
    route(
        &["migrate", "patch", "update"],
        "Apply a hot-patch bundle update",
    ),
    route(
        &["migrate", "plan"],
        "Preview migration actions without applying changes",
    ),
    route(
        &["migrate", "run"],
        "Execute pending historical data migrations",
    ),
    route(
        &["migrate", "dismiss"],
        "Dismiss the pending migration banner",
    ),
];

pub const fn descriptor() -> DomainDescriptor {
    DomainDescriptor {
        id: DomainId::Migrate,
        prefix: "migrate",
        channel: DomainChannel::OneShot,
        default_lock_policy: LockPolicy::None,
        summary: "Standalone historical data migration and hot-patch management.",
        routes: ROUTES,
    }
}

pub fn resolve_canonical(sub_args: &[String]) -> Result<RouteResolution, CommandError> {
    validate_domain_args(&descriptor(), sub_args)
}

pub fn execute_bulkhead<F>(sub_args: &[String], runner: F) -> Result<CommandResponse, CommandError>
where
    F: FnOnce(RouteResolution) -> Result<CommandResponse, CommandError>,
{
    run_with_bulkhead(DomainId::Migrate, || {
        let resolution = resolve_canonical(sub_args)?;
        runner(resolution)
    })
}
