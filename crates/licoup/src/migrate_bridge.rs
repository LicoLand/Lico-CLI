//! Pluggable bridge for the `licoup migrate` domain.
//!
//! Connects top-level zero-lock `licoup migrate ...` routing directly to the
//! sandboxed WebAssembly migrator in `licoup-migrator`.

use anyhow::{Result, anyhow};
use licoup_cmd_types::{DomainChannel, DomainDescriptor, DomainId, LockPolicy, RouteSpec};
use serde_json::Value;

const fn route(path: &'static [&'static str], summary: &'static str) -> RouteSpec {
    RouteSpec {
        path,
        legacy_path: &[],
        lock_policy: LockPolicy::None,
        summary,
    }
}

/// Canonical command routes exposed under `licoup migrate`.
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

/// Domain descriptor published in `licoup commands --json`.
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

/// Execute a `licoup migrate <args...>` invocation against the active portable root.
pub fn execute_migrate_cli(args: &[String]) -> Result<Value> {
    let resolution = licoup_cmd_types::validate_domain_args(&descriptor(), args)
        .map_err(|err| anyhow!("{}", err.message))?;
    let root = licoup_foundation::platform::paths::portable_data_dir()?;
    licoup_migrator::execute_migrate_cli(&root, &resolution.canonical_args[1..])
}
