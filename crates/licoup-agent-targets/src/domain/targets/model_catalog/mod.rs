use super::binaries::find_binary;
use super::parameters::{
    agent_cli_model_lookup_enabled, param_bool, param_paths, param_string, param_u64,
};
use super::platform_paths::default_app_data_dir;
use crate::port::AgentTargetPort;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// The Codex quota-dependent reserve row. It is a live availability signal
/// rather than a durable model, so it is only selectable while the live
/// account response actually offers it.
const CODEX_RESERVE_MODEL: &str = "gpt-reserve";

mod antigravity;
mod builtin;
mod claude;
mod config;
mod deepseek;
mod devin;
mod factory;
mod history;
mod kilo;
mod kimi;
mod merge;
mod normalization;
mod opencode;
mod pi;
mod presentation;
mod provider;
mod reasoning;

use antigravity::{
    collect_antigravity_available_models_from_disk, collect_antigravity_available_models_param,
    collect_antigravity_cli_model_catalog, remove_unsupported_antigravity_reasoning_efforts,
};
use builtin::apply_builtin_model_catalog_overlay;
use claude::claude_code_model_catalog;
use config::{
    collect_json_model_catalog_files, collect_model_catalog_from_config_path,
    collect_model_catalog_from_model_collection_path, extra_model_collection_paths,
    extra_model_config_paths, home_dir_for_model_catalog, parse_model_config_document,
};

use devin::{
    collect_devin_cli_model_catalog, devin_configured_default_model, devin_sessions_default_model,
};
use factory::{
    collect_factory_cli_model_catalog, collect_factory_help_model_catalog,
    collect_factory_model_catalog,
};
use history::collect_model_catalog_from_history;
use kilo::{collect_kilo_code_model_catalog, remove_kilo_session_identities};
use merge::{
    add_model_catalog_entry, add_model_catalog_entry_with_provider, build_model_catalog,
    collapse_kimi_code_qualified_duplicates, merge_model_catalog_value_into,
    model_catalog_fixture_for_target,
};
use normalization::{
    canonical_model_display_name, collect_model_catalog_entries_from_collection_value,
    collect_model_catalog_from_value, default_model_name_from_config_document,
    is_reasoning_option_key, model_display_name_from_object, model_display_name_from_value,
    model_name_from_value, normalize_model_catalog_key, prefer_model_display_name,
    sanitize_model_name, sanitize_option_name,
};
use opencode::collect_opencode_model_catalog;
use pi::collect_pi_cli_model_catalog;
use provider::{
    provider_id_from_model_object, provider_id_from_model_value, provider_label_from_provider_id,
    provider_name_from_model_object, provider_name_from_model_value,
};
use reasoning::{option_names_from_value, reasoning_efforts_from_value};

#[derive(Clone, Debug)]
pub(super) struct ModelCatalogEntry {
    pub(super) name: String,
    pub(super) display_name: String,
    pub(super) provider: Option<String>,
    pub(super) provider_id: Option<String>,
    pub(super) provider_inferred: bool,
    /// Present only while a live source reports it: a bounded picker must not
    /// hide the one model the account can currently use.
    pub(super) ephemeral: bool,
    pub(super) sources: BTreeSet<String>,
    /// Insertion-ordered and deduplicated so the built-in table controls the
    /// picker order for known models.
    pub(super) reasoning_efforts: Vec<String>,
}

impl ModelCatalogEntry {
    pub(super) fn extend_reasoning_efforts(&mut self, efforts: impl IntoIterator<Item = String>) {
        for effort in efforts {
            if !effort.trim().is_empty() && !self.reasoning_efforts.contains(&effort) {
                self.reasoning_efforts.push(effort);
            }
        }
    }
}

pub(super) fn model_catalog_for_target(
    port: &AgentTargetPort,
    target: &str,
    config_path: Option<&Path>,
    params: &Value,
) -> Value {
    if target == "claude-code" {
        return claude_code_model_catalog(port, config_path, params);
    }

    let mut entries = BTreeMap::<String, ModelCatalogEntry>::new();
    let mut global_efforts = BTreeSet::<String>::new();
    let mut sources = BTreeSet::<String>::new();
    let mut diagnostics = Vec::<Value>::new();
    let mut default_model = None::<String>;
    let mut authoritative_native_catalog = false;
    let mut codex_reserve_authorized = false;
    if let Some(fixture) = model_catalog_fixture_for_target(target, params) {
        default_model = fixture
            .get("defaultModel")
            .map(model_name_from_value)
            .filter(|name| !name.trim().is_empty());
        merge_model_catalog_value_into(
            &fixture,
            "fixture",
            &mut entries,
            &mut sources,
            &mut diagnostics,
        );
    }

    // Codex App Server is a live projection, not an exclusive directory.
    // Merge it with ~/.codex/models_cache.json and model-catalogs so custom
    // providers (for example DeepSeek) and cache-only rows stay selectable.
    // Reuse the executable selected by target discovery when present. A stale
    // PATH wrapper can coexist with the packaged ChatGPT Codex binary; doing a
    // second PATH lookup here would make the live account response disappear.
    let codex_binary = if target == "codex" {
        param_string(params, "codexCliPath")
            .map(PathBuf::from)
            .filter(|path| path.is_file())
            .or_else(|| find_binary(&["codex"]))
    } else {
        None
    };
    if target == "codex"
        && model_catalog_fixture_for_target(target, params).is_none()
        && agent_cli_model_lookup_enabled(params)
        && let Some(binary) = codex_binary
        && let Ok(catalog) = (port.codex_app_server_model_catalog)(&binary)
    {
        codex_reserve_authorized = catalog
            .get("models")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|model| {
                model
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| name.eq_ignore_ascii_case(CODEX_RESERVE_MODEL))
                    && model.get("ephemeral").and_then(Value::as_bool) == Some(true)
            });
        if default_model.is_none() {
            default_model = catalog
                .get("defaultModel")
                .map(model_name_from_value)
                .filter(|name| !name.trim().is_empty());
        }
        merge_model_catalog_value_into(
            &catalog,
            "codex-app-server",
            &mut entries,
            &mut sources,
            &mut diagnostics,
        );
    }

    if let Some(path) = config_path {
        let other_app = home_dir_for_model_catalog(params)
            .map(|home| {
                crate::domain::targets::scan_paths::is_other_app_container_under_home(path, &home)
            })
            .unwrap_or_else(|| crate::domain::targets::scan_paths::is_other_app_container(path));
        if agent_cli_model_lookup_enabled(params) || !other_app {
            sources.insert("config".to_string());
            let configured_default = if target == "kimi-code" {
                kimi::collect_kimi_model_config(path, &mut entries, &mut diagnostics)
            } else {
                collect_model_catalog_from_config_path(
                    path,
                    "config",
                    &mut entries,
                    &mut global_efforts,
                    &mut diagnostics,
                )
            };
            if default_model.is_none() {
                default_model = configured_default;
            }
        }
    }
    for path in extra_model_config_paths(target, params) {
        sources.insert("local-settings".to_string());
        let configured_default = collect_model_catalog_from_config_path(
            &path,
            "local-settings",
            &mut entries,
            &mut global_efforts,
            &mut diagnostics,
        );
        if default_model.is_none() {
            default_model = configured_default;
        }
    }
    for path in extra_model_collection_paths(target, params) {
        sources.insert("model-cache".to_string());
        collect_model_catalog_from_model_collection_path(
            &path,
            "model-cache",
            &mut entries,
            &mut diagnostics,
        );
    }
    if target == "kilo-code" {
        authoritative_native_catalog =
            collect_kilo_code_model_catalog(params, &mut entries, &mut sources, &mut diagnostics);
    }

    if target == "opencode" {
        sources.insert("opencode-config".to_string());
        if collect_opencode_model_catalog(config_path, params, &mut entries, &mut diagnostics) {
            sources.insert("opencode-cli:models".to_string());
        }
    }

    if target == "antigravity" {
        let before_available = entries.len();
        collect_antigravity_available_models_param(params, &mut entries, &mut diagnostics);
        if collect_antigravity_available_models_from_disk(params, &mut entries, &mut diagnostics) {
            sources.insert("antigravity-local".to_string());
        }
        let had_available_models = entries.len() > before_available;
        let cli_ok = collect_antigravity_cli_model_catalog(
            params,
            &mut entries,
            &mut diagnostics,
            !had_available_models,
        );
        authoritative_native_catalog = cli_ok || had_available_models;
        if cli_ok {
            sources.insert("antigravity-cli".to_string());
        }
        if authoritative_native_catalog && !had_available_models {
            sources.clear();
            sources.insert("antigravity-cli".to_string());
        }
    }

    if target == "pi" && collect_pi_cli_model_catalog(params, &mut entries, &mut diagnostics) {
        sources.insert("pi-cli:list-models".to_string());
    }

    let mut devin_fusion = BTreeMap::new();
    if target == "devin" {
        if collect_devin_cli_model_catalog(
            params,
            &mut entries,
            &mut devin_fusion,
            &mut diagnostics,
        ) {
            sources.insert(devin::DEVIN_CLI_SOURCE.to_string());
        }
        if default_model.is_none() {
            default_model = devin_configured_default_model(params).or_else(|| {
                if param_bool(params, "includeHistoryModelCatalog") == Some(false) {
                    None
                } else {
                    devin_sessions_default_model(params)
                }
            });
            if param_bool(params, "nativeModelIds") == Some(true)
                && entries.is_empty()
                && let Some(name) = default_model
                    .as_ref()
                    .filter(|name| !name.eq_ignore_ascii_case("default"))
            {
                add_model_catalog_entry(&mut entries, name, "local-settings", BTreeSet::new());
            }
        }
    }

    if target == "factory" {
        let configured_default =
            collect_factory_model_catalog(params, &mut entries, &mut sources, &mut diagnostics);
        if default_model.is_none() {
            default_model = configured_default;
        }
        // The native `droid.list_models` catalog is authoritative: it replaces
        // every local row (settings, cache, config, history) because `droid`
        // itself refuses models the installed account cannot use. Offline or
        // disabled lookups keep those rows and fall back to `droid exec
        // --help` for per-model reasoning efforts.
        if collect_factory_cli_model_catalog(params, &mut entries, &mut sources, &mut diagnostics) {
            authoritative_native_catalog = true;
        } else if let Some(help_default) =
            collect_factory_help_model_catalog(params, &mut entries, &mut sources, &mut diagnostics)
            && default_model.is_none()
        {
            default_model = Some(help_default);
        }
    }

    if target == "deepseek-harness"
        && model_catalog_fixture_for_target(target, params).is_none()
        && deepseek::collect_installed_model_catalog(params, &mut entries, &mut diagnostics)
    {
        sources.insert(deepseek::SOURCE.to_owned());
    }

    if target == "grok" && model_catalog_fixture_for_target(target, params).is_none() {
        let mut grok_added = false;
        let grok_efforts = ["low", "medium", "high", "xhigh"]
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        if let Some(home) = home_dir_for_model_catalog(params) {
            let cache_path = home.join(".grok").join("models_cache.json");
            if cache_path.is_file() {
                collect_model_catalog_from_model_collection_path(
                    &cache_path,
                    "grok-models-cache",
                    &mut entries,
                    &mut diagnostics,
                );
                if !entries.is_empty() {
                    sources.insert("grok-models-cache".to_string());
                    grok_added = true;
                }
            }
        }
        for fallback_model in ["grok-4.7", "grok-4.6", "grok-4.5"] {
            add_model_catalog_entry(
                &mut entries,
                fallback_model,
                "grok-cli:models",
                grok_efforts.clone(),
            );
            grok_added = true;
        }
        if grok_added {
            sources.insert("grok-cli:models".to_string());
            if default_model.is_none() {
                default_model = Some("grok-4.6".to_string());
            }
        }
    }

    if target == "command-code"
        && model_catalog_fixture_for_target(target, params).is_none()
        && let Some(home) = home_dir_for_model_catalog(params)
    {
        for rel in [".commandcode/config.json", ".commandcode/settings.json"] {
            let p = home.join(rel);
            if p.is_file() {
                let d = collect_model_catalog_from_config_path(
                    &p,
                    "command-code-config",
                    &mut entries,
                    &mut global_efforts,
                    &mut diagnostics,
                );
                if default_model.is_none() {
                    default_model = d;
                }
                sources.insert("command-code-config".to_string());
            }
        }
    }

    if !authoritative_native_catalog
        && param_bool(params, "includeHistoryModelCatalog") == Some(true)
    {
        sources.insert("history".to_string());
        collect_model_catalog_from_history(port, target, params, &mut entries, &mut diagnostics);
    }

    if target == "kilo-code" {
        remove_kilo_session_identities(&mut entries);
    }
    if !global_efforts.is_empty() {
        for entry in entries.values_mut() {
            entry.extend_reasoning_efforts(global_efforts.iter().cloned());
        }
    }

    if authoritative_native_catalog
        && default_model.as_ref().is_some_and(|configured| {
            !entries
                .values()
                .any(|entry| entry.name.eq_ignore_ascii_case(configured))
        })
    {
        default_model = None;
    }

    entries.retain(|_, entry| !entry.name.eq_ignore_ascii_case("default"));
    default_model = default_model.filter(|name| !name.eq_ignore_ascii_case("default"));
    apply_builtin_model_catalog_overlay(target, &mut entries, &mut sources);
    if target == "kimi-code" {
        collapse_kimi_code_qualified_duplicates(&mut entries);
        if let Some(configured_default) = default_model.as_mut()
            && let Some((provider, model)) = configured_default.split_once('/')
            && provider.eq_ignore_ascii_case("kimi-code")
            && entries
                .values()
                .any(|entry| entry.name.eq_ignore_ascii_case(model))
        {
            *configured_default = model.to_string();
        }
    }
    if target == "antigravity" {
        remove_unsupported_antigravity_reasoning_efforts(&mut entries);
    }
    if target == "codex" && !codex_reserve_authorized {
        if default_model
            .as_deref()
            .is_some_and(|name| name.eq_ignore_ascii_case(CODEX_RESERVE_MODEL))
        {
            default_model = None;
        }
        entries.retain(|_, entry| !entry.name.eq_ignore_ascii_case(CODEX_RESERVE_MODEL));
    }

    let mut catalog =
        build_model_catalog(port, target, entries, sources, diagnostics, default_model);
    if target == "devin" && !devin_fusion.is_empty() {
        let lead_models = devin_fusion.keys().cloned().collect::<Vec<_>>();
        let sidekick_models = devin_fusion
            .values()
            .flat_map(|entry| entry.reasoning_efforts.iter().cloned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        catalog["fusion"] = json!({
            "supported": true,
            "leadModels": lead_models,
            "sidekickModels": sidekick_models,
        });
    }
    catalog
}

pub(super) fn empty_model_catalog(status: &str, source: &str) -> Value {
    json!({
        "schemaVersion": 1,
        "status": status,
        "sources": [source],
        "models": [],
        "diagnostics": [],
    })
}

#[cfg(test)]
mod tests;
