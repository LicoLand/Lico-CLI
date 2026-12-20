//! Pluggable bridge for the `licoup migrate` domain.
//!
//! This module keeps `licoup` routing decoupled from migration internals. When
//! `licoup-migrator` is merged into the workspace, replace the fallback body in
//! [`execute_migrate_cli`] with:
//! ```ignore
//! let root = licoup_foundation::platform::paths::portable_data_dir()?;
//! licoup_migrator::execute_migrate_cli(&root, args)
//! ```

use anyhow::{Result, anyhow};
use licoup_cmd_types::{DomainChannel, DomainDescriptor, DomainId, LockPolicy, RouteSpec};
use serde_json::{Value, json};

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

/// Execute a `licoup migrate <args...>` invocation.
///
/// Coordinator hook: wire `licoup_migrator::execute_migrate_cli(args)` here.
pub fn execute_migrate_cli(args: &[String]) -> Result<Value> {
    let resolution = licoup_cmd_types::validate_domain_args(&descriptor(), args)
        .map_err(|err| anyhow!("{}", err.message))?;
    let action = resolution
        .canonical_args
        .get(1)
        .map(String::as_str)
        .unwrap_or("status");
    Ok(match action {
        "status" => json!({
            "ok": true,
            "domain": "migrate",
            "action": "status",
            "available": false,
            "pending": false,
            "pendingMigrations": [],
            "message": "migrator backend not linked in this build",
        }),
        "patch" => {
            let sub = resolution
                .canonical_args
                .get(2)
                .map(String::as_str)
                .unwrap_or("check");
            json!({
                "ok": true,
                "domain": "migrate",
                "action": format!("patch.{sub}"),
                "available": false,
                "updateAvailable": false,
                "message": "migrator backend not linked in this build",
            })
        }
        "plan" | "run" | "dismiss" => json!({
            "ok": true,
            "domain": "migrate",
            "action": action,
            "available": false,
            "message": "migrator backend not linked in this build",
        }),
        other => return Err(anyhow!("unknown migrate subcommand: {other}")),
    })
}
