//! Standalone out-of-band hot-patchable Wasm migrator for LicoUp.
//!
//! Executes deterministic WebAssembly migrator modules inside a capability-safe
//! `wasmi` 2.0 sandbox to import prior-generation SQLite stores (strictly
//! read-only) into the active generation-isolated store without touching prior
//! files or overwriting new conversations created in the current generation.

pub mod discovery;
pub mod manifest;
pub mod sandbox;
pub mod verify;

use crate::discovery::{
    DOMAIN_CONVERSATION, discover_conversation_sources, dismiss_migration, is_dismissed,
    load_dismissed, load_watermarks, source_matches_filter,
};
use crate::manifest::{load_bundle, load_manifest_only, sha256_hex};
use crate::sandbox::{MigrationRunReport, run_wasm_migration};
use crate::verify::{TrustKeySet, load_active_patch, verify_and_install_bundle};
use anyhow::{Result, anyhow, ensure};
use lico_conversation::store::CURRENT_SCHEMA_VERSION;
use semver::Version;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;

pub const BUILTIN_PATCH_VERSION: &str =
    include_str!("../assets/builtin-patch.version").trim_ascii();
pub const BUILTIN_MIGRATOR_WASM: &[u8] = include_bytes!("../assets/builtin_migrator.wasm");

pub const MIGRATE_STATUS_SCHEMA: &str = "licoup.migrate.status.v1";
pub const MIGRATE_RUN_SCHEMA: &str = "licoup.migrate.run.v1";
pub const MIGRATE_PLAN_SCHEMA: &str = "licoup.migrate.plan.v1";
pub const MIGRATE_PATCH_CHECK_SCHEMA: &str = "licoup.migrate.patch-check.v1";
pub const MIGRATE_PATCH_UPDATE_SCHEMA: &str = "licoup.migrate.patch-update.v1";
pub const MIGRATE_DISMISS_SCHEMA: &str = "licoup.migrate.dismiss.v1";

/// Return the currently active migrator patch version, whether it is an
/// out-of-band hot patch, and the verified Wasm module bytes to run.
pub fn resolve_active_migrator(portable_root: &Path) -> Result<(String, bool, Vec<u8>)> {
    if let Some((record, wasm)) = load_active_patch(portable_root)? {
        Ok((record.patch_version, true, wasm))
    } else {
        Ok((
            BUILTIN_PATCH_VERSION.to_owned(),
            false,
            BUILTIN_MIGRATOR_WASM.to_vec(),
        ))
    }
}

/// CLI entrypoint for `licoup migrate <subcommand> ...`.
///
/// Supported subcommands:
/// - `status`
/// - `patch check [--manifest <path-or-url>]`
/// - `patch update --bundle <path-or-url> [--trust-keys <path>]`
/// - `plan [--domain conversation] [--from <gen>]`
/// - `run [--domain conversation] [--from <gen>] [--dry-run]`
/// - `dismiss --domain <domain> --from <gen>`
pub fn execute_migrate_cli(portable_root: &Path, args: &[String]) -> Result<Value> {
    let client_version = env!("CARGO_PKG_VERSION");
    let Some(first) = args.first().map(String::as_str) else {
        return cmd_status(portable_root);
    };

    match first {
        "status" => cmd_status(portable_root),
        "patch" => {
            let sub = args.get(1).map(String::as_str).unwrap_or("");
            let rest = if args.len() > 2 { &args[2..] } else { &[] };
            match sub {
                "check" => cmd_patch_check(portable_root, rest, client_version),
                "update" => cmd_patch_update(portable_root, rest, client_version),
                other => Err(anyhow!(
                    "unknown `migrate patch` subcommand `{other}` (expected `check` or `update`)"
                )),
            }
        }
        "plan" => cmd_plan(portable_root, &args[1..]),
        "run" => cmd_run(portable_root, &args[1..]),
        "dismiss" => cmd_dismiss(portable_root, &args[1..]),
        other => Err(anyhow!(
            "unknown `migrate` subcommand `{other}` (expected status, patch, plan, run, or dismiss)"
        )),
    }
}

fn cmd_status(portable_root: &Path) -> Result<Value> {
    let (active_patch_version, hot_patch_installed, active_wasm) =
        resolve_active_migrator(portable_root)?;
    let discovered = discover_conversation_sources(portable_root);
    let watermarks = load_watermarks(portable_root)?;
    let dismissed = load_dismissed(portable_root)?;

    let completed_keys: BTreeSet<(String, String)> = watermarks
        .iter()
        .map(|w| (w.domain.clone(), w.source_id.clone()))
        .collect();

    let mut pending = Vec::new();
    let mut dismissed_list = Vec::new();
    for src in discovered {
        if completed_keys.contains(&(src.domain.clone(), src.source_id.clone())) {
            continue;
        }
        if is_dismissed(&dismissed, &src) {
            dismissed_list.push(src);
            continue;
        }
        pending.push(src);
    }

    Ok(json!({
        "ok": true,
        "domain": "migrate",
        "schemaVersion": MIGRATE_STATUS_SCHEMA,
        "currentSchemaVersion": CURRENT_SCHEMA_VERSION,
        "activePatchVersion": active_patch_version,
        "hotPatchInstalled": hot_patch_installed,
        "activeWasmSha256": sha256_hex(&active_wasm),
        "pendingMigrations": pending,
        "completedMigrations": watermarks,
        "dismissedMigrations": dismissed_list,
    }))
}

fn cmd_patch_check(portable_root: &Path, args: &[String], client_version: &str) -> Result<Value> {
    let (active_patch_version, hot_patch_installed, _) = resolve_active_migrator(portable_root)?;
    let manifest_source = parse_opt_value(args, "--manifest")?;

    let Some(source) = manifest_source else {
        return Ok(json!({
            "ok": true,
            "domain": "migrate",
            "schemaVersion": MIGRATE_PATCH_CHECK_SCHEMA,
            "activePatchVersion": active_patch_version,
            "hotPatchInstalled": hot_patch_installed,
            "updateAvailable": false,
            "reason": "no manifest source specified",
        }));
    };

    let manifest = load_manifest_only(&source)?;
    let min_ver = Version::parse(&manifest.min_client_version)?;
    let cur_ver = Version::parse(client_version)?;
    let compatible = cur_ver >= min_ver;
    let update_available = compatible && manifest.patch_version != active_patch_version;

    Ok(json!({
        "ok": true,
        "domain": "migrate",
        "schemaVersion": MIGRATE_PATCH_CHECK_SCHEMA,
        "activePatchVersion": active_patch_version,
        "hotPatchInstalled": hot_patch_installed,
        "candidatePatchVersion": manifest.patch_version,
        "minClientVersion": manifest.min_client_version,
        "domains": manifest.domains,
        "wasmSha256": manifest.wasm_sha256,
        "compatible": compatible,
        "updateAvailable": update_available,
    }))
}

fn cmd_patch_update(portable_root: &Path, args: &[String], client_version: &str) -> Result<Value> {
    let bundle_source = parse_opt_value(args, "--bundle")?
        .ok_or_else(|| anyhow!("`migrate patch update` requires --bundle <path-or-url>"))?;
    let trust_keys_path = parse_opt_value(args, "--trust-keys")?;

    let trust_keys = match trust_keys_path {
        Some(path) => TrustKeySet::from_json_file(Path::new(&path))?,
        None => TrustKeySet::production_roots(),
    };
    let bundle = load_bundle(&bundle_source)?;
    let active = verify_and_install_bundle(portable_root, &bundle, &trust_keys, client_version)?;

    Ok(json!({
        "ok": true,
        "domain": "migrate",
        "schemaVersion": MIGRATE_PATCH_UPDATE_SCHEMA,
        "activePatchVersion": active.patch_version,
        "hotPatchInstalled": true,
        "wasmSha256": active.wasm_sha256,
        "domains": active.domains,
        "installedAtUnixMs": active.installed_at_unix_ms,
    }))
}

fn cmd_plan(portable_root: &Path, args: &[String]) -> Result<Value> {
    let domain =
        parse_opt_value(args, "--domain")?.unwrap_or_else(|| DOMAIN_CONVERSATION.to_owned());
    ensure!(
        domain == DOMAIN_CONVERSATION,
        "unsupported migration domain: {domain}"
    );
    let from_filter = parse_opt_value(args, "--from")?;
    let (patch_version, hot_patch_installed, wasm_bytes) = resolve_active_migrator(portable_root)?;

    let sources = select_sources(portable_root, from_filter.as_deref())?;
    let mut plans = Vec::new();
    for src in &sources {
        let report = run_wasm_migration(portable_root, src, &wasm_bytes, &patch_version, true)?;
        plans.push(report);
    }

    Ok(json!({
        "ok": true,
        "domain": "migrate",
        "schemaVersion": MIGRATE_PLAN_SCHEMA,
        "patchVersion": patch_version,
        "hotPatchInstalled": hot_patch_installed,
        "targetDomain": domain,
        "plannedSources": plans,
    }))
}

fn cmd_run(portable_root: &Path, args: &[String]) -> Result<Value> {
    let domain =
        parse_opt_value(args, "--domain")?.unwrap_or_else(|| DOMAIN_CONVERSATION.to_owned());
    ensure!(
        domain == DOMAIN_CONVERSATION,
        "unsupported migration domain: {domain}"
    );
    let from_filter = parse_opt_value(args, "--from")?;
    let dry_run = has_flag(args, "--dry-run");
    let (patch_version, hot_patch_installed, wasm_bytes) = resolve_active_migrator(portable_root)?;

    let sources = select_sources(portable_root, from_filter.as_deref())?;
    let mut results: Vec<MigrationRunReport> = Vec::new();
    let mut migrated_domains = BTreeSet::new();

    for src in &sources {
        let report = run_wasm_migration(portable_root, src, &wasm_bytes, &patch_version, dry_run)?;
        migrated_domains.insert(report.domain.clone());
        results.push(report);
    }

    Ok(json!({
        "ok": true,
        "domain": "migrate",
        "schemaVersion": MIGRATE_RUN_SCHEMA,
        "patchVersion": patch_version,
        "hotPatchInstalled": hot_patch_installed,
        "dryRun": dry_run,
        "migratedDomains": migrated_domains.into_iter().collect::<Vec<_>>(),
        "results": results,
    }))
}

fn cmd_dismiss(portable_root: &Path, args: &[String]) -> Result<Value> {
    let domain = parse_opt_value(args, "--domain")?
        .ok_or_else(|| anyhow!("`migrate dismiss` requires --domain <domain>"))?;
    let from = parse_opt_value(args, "--from")?
        .ok_or_else(|| anyhow!("`migrate dismiss` requires --from <gen>"))?;
    dismiss_migration(portable_root, &domain, &from)?;
    Ok(json!({
        "ok": true,
        "domain": "migrate",
        "schemaVersion": MIGRATE_DISMISS_SCHEMA,
        "targetDomain": domain,
        "source": from,
        "dismissed": true,
    }))
}

fn select_sources(
    portable_root: &Path,
    from_filter: Option<&str>,
) -> Result<Vec<discovery::DiscoveredSource>> {
    let discovered = discover_conversation_sources(portable_root);
    let selected: Vec<_> = match from_filter {
        Some(filter) => discovered
            .into_iter()
            .filter(|s| source_matches_filter(s, filter))
            .collect(),
        None => discovered,
    };
    Ok(selected)
}

fn parse_opt_value(args: &[String], flag: &str) -> Result<Option<String>> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag {
            let val = args
                .get(i + 1)
                .ok_or_else(|| anyhow!("missing value for {flag}"))?;
            return Ok(Some(val.clone()));
        }
        if let Some(rest) = args[i].strip_prefix(flag)
            && let Some(val) = rest.strip_prefix('=')
        {
            return Ok(Some(val.to_owned()));
        }
        i += 1;
    }
    Ok(None)
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}
