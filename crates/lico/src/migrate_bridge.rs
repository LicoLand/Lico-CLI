//! Pluggable bridge for the `lico migrate` domain.
//!
//! Connects top-level zero-lock `lico migrate ...` routing directly to the
//! sandboxed WebAssembly migrator in `lico-migrator`, reusing the canonical L0
//! route contract in `lico-contracts`.

use anyhow::{Result, anyhow};
use lico_contracts::domains::{DomainDescriptor, RouteSpec};
use serde_json::Value;

/// Canonical command routes exposed under `lico migrate`.
pub const ROUTES: &[RouteSpec] = lico_contracts::routes::migrate::ROUTES;

/// Domain descriptor published in `lico commands --json`.
pub const fn descriptor() -> DomainDescriptor {
    lico_contracts::routes::migrate::descriptor()
}

/// Execute a `lico migrate <args...>` invocation against the active portable root.
pub fn execute_migrate_cli(args: &[String]) -> Result<Value> {
    let resolution = lico_contracts::routes::migrate::resolve_canonical(args)
        .map_err(|err| anyhow!("{}", err.message))?;
    let root = lico_foundation::platform::paths::portable_data_dir()?;
    lico_migrator::execute_migrate_cli(&root, &resolution.canonical_args[1..])
}
