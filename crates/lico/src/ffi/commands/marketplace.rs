//! CLI & JSON-RPC handlers for Lico's Unified Plugin Marketplace.

use std::collections::BTreeSet;
use std::path::PathBuf;

use anyhow::{Result, anyhow};
use lico_application::{ApplicationFailure, EffectCertainty};
use lico_extension_contracts::marketplace::MarketSearchFilter;
use lico_extensions_host::marketplace::{InstallOptions, PluginMarketplace, UpdateOptions};
use serde_json::{Value, json};

use super::{AdmittedCommand, CliExecution};

const MARKET_ERROR_SCHEMA: &str = "lico.marketplace.error.v1";

fn failure_envelope(failure: &ApplicationFailure) -> Value {
    json!({
        "schemaVersion": MARKET_ERROR_SCHEMA,
        "reasonCode": &failure.code,
        "stage": &failure.stage,
        "retryable": failure.retryable,
        "recovery": failure.recovery.cli_wire(),
        "effect": match failure.effect {
            EffectCertainty::NotAttempted => "not-attempted",
            EffectCertainty::Uncertain => "uncertain",
            EffectCertainty::Applied => "applied",
        },
        "component": failure.component.as_ref(),
        "isError": true,
    })
}

fn open_market(command: &AdmittedCommand) -> Result<PluginMarketplace, Value> {
    let root = match command.option_text("data-root") {
        Some(raw) => PathBuf::from(raw),
        None => lico_foundation::platform::paths::portable_data_dir()
            .map_err(|err| json!({ "schemaVersion": MARKET_ERROR_SCHEMA, "isError": true, "reasonCode": "marketplace_data_home_unavailable", "detail": err.to_string() }))?,
    };
    PluginMarketplace::open(&root).map_err(|failure| failure_envelope(&failure))
}

fn parse_approved_caps(command: &AdmittedCommand) -> BTreeSet<String> {
    command
        .option_text("approve-capabilities")
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn handle_source_add(command: AdmittedCommand) -> Result<CliExecution> {
    let market = match open_market(&command) {
        Ok(m) => m,
        Err(v) => return Ok(CliExecution::Json(v)),
    };
    let id = command.required_text("source-id").to_owned();
    let url = command.required_text("url").to_owned();
    let require_sig = command.option_text("require-signature") == Some("true");
    match market.add_source(&id, &url, require_sig) {
        Ok(source) => Ok(CliExecution::Json(json!({
            "schemaVersion": "lico.marketplace.source-add.v1",
            "isError": false,
            "source": source,
        }))),
        Err(failure) => Ok(CliExecution::Json(failure_envelope(&failure))),
    }
}

pub(super) fn handle_source_list(command: AdmittedCommand) -> Result<CliExecution> {
    let market = match open_market(&command) {
        Ok(m) => m,
        Err(v) => return Ok(CliExecution::Json(v)),
    };
    match market.list_sources() {
        Ok(sources) => Ok(CliExecution::Json(json!({
            "schemaVersion": "lico.marketplace.source-list.v1",
            "isError": false,
            "sources": sources,
        }))),
        Err(failure) => Ok(CliExecution::Json(failure_envelope(&failure))),
    }
}

pub(super) fn handle_refresh(command: AdmittedCommand) -> Result<CliExecution> {
    let market = match open_market(&command) {
        Ok(m) => m,
        Err(v) => return Ok(CliExecution::Json(v)),
    };
    match market.refresh() {
        Ok(cache) => Ok(CliExecution::Json(json!({
            "schemaVersion": "lico.marketplace.refresh.v1",
            "isError": false,
            "fetchedAtUnixMs": cache.fetched_at_unix_ms,
            "catalogCount": cache.catalogs.len(),
            "pluginCount": cache.catalogs.iter().map(|c| c.plugins.len()).sum::<usize>(),
        }))),
        Err(failure) => Ok(CliExecution::Json(failure_envelope(&failure))),
    }
}

pub(super) fn handle_list(command: AdmittedCommand) -> Result<CliExecution> {
    let market = match open_market(&command) {
        Ok(m) => m,
        Err(v) => return Ok(CliExecution::Json(v)),
    };
    let filter = MarketSearchFilter {
        query: None,
        tag: command.option_text("tag").map(str::to_owned),
        platform: command.option_text("platform").map(str::to_owned),
        compatible_only: command.option_text("compatible-only") == Some("true"),
    };
    match market.search(&filter) {
        Ok(entries) => {
            let plugins: Vec<Value> = entries
                .into_iter()
                .map(|(catalog_id, plugin)| json!({ "catalogId": catalog_id, "plugin": plugin }))
                .collect();
            Ok(CliExecution::Json(json!({
                "schemaVersion": "lico.marketplace.list.v1",
                "isError": false,
                "plugins": plugins,
            })))
        }
        Err(failure) => Ok(CliExecution::Json(failure_envelope(&failure))),
    }
}

pub(super) fn handle_search(command: AdmittedCommand) -> Result<CliExecution> {
    let market = match open_market(&command) {
        Ok(m) => m,
        Err(v) => return Ok(CliExecution::Json(v)),
    };
    let query = command.required_text("query").to_owned();
    let filter = MarketSearchFilter {
        query: Some(query.clone()),
        tag: command.option_text("tag").map(str::to_owned),
        platform: command.option_text("platform").map(str::to_owned),
        compatible_only: command.option_text("compatible-only") == Some("true"),
    };
    match market.search(&filter) {
        Ok(entries) => {
            let plugins: Vec<Value> = entries
                .into_iter()
                .map(|(catalog_id, plugin)| json!({ "catalogId": catalog_id, "plugin": plugin }))
                .collect();
            Ok(CliExecution::Json(json!({
                "schemaVersion": "lico.marketplace.search.v1",
                "isError": false,
                "query": query,
                "plugins": plugins,
            })))
        }
        Err(failure) => Ok(CliExecution::Json(failure_envelope(&failure))),
    }
}

pub(super) fn handle_info(command: AdmittedCommand) -> Result<CliExecution> {
    let market = match open_market(&command) {
        Ok(m) => m,
        Err(v) => return Ok(CliExecution::Json(v)),
    };
    let plugin_id = command.required_text("plugin-id").to_owned();
    match market.info(&plugin_id) {
        Ok((catalog_entry, installed)) => Ok(CliExecution::Json(json!({
            "schemaVersion": "lico.marketplace.info.v1",
            "isError": false,
            "pluginId": plugin_id,
            "catalogId": catalog_entry.as_ref().map(|(c, _)| c),
            "plugin": catalog_entry.as_ref().map(|(_, p)| p),
            "installed": installed,
        }))),
        Err(failure) => Ok(CliExecution::Json(failure_envelope(&failure))),
    }
}

pub(super) fn handle_install(command: AdmittedCommand) -> Result<CliExecution> {
    let market = match open_market(&command) {
        Ok(m) => m,
        Err(v) => return Ok(CliExecution::Json(v)),
    };
    let plugin_id = command.required_text("plugin-id").to_owned();
    let options = InstallOptions {
        version: command.option_text("version").map(str::to_owned),
        platform: command.option_text("platform").map(str::to_owned),
        catalog_id: command.option_text("catalog-id").map(str::to_owned),
        approved_capabilities: parse_approved_caps(&command),
        sandbox_mode: command.option_text("mode").map(str::to_owned),
        expected_digest: command.option_text("expected-digest").map(str::to_owned),
    };
    match market.install(&plugin_id, &options) {
        Ok(outcome) => {
            let mut body = serde_json::to_value(outcome)?;
            if let Some(obj) = body.as_object_mut() {
                obj.insert(
                    "schemaVersion".to_owned(),
                    json!("lico.marketplace.install.v1"),
                );
                obj.insert("isError".to_owned(), json!(false));
            }
            Ok(CliExecution::Json(body))
        }
        Err(failure) => Ok(CliExecution::Json(failure_envelope(&failure))),
    }
}

pub(super) fn handle_update(command: AdmittedCommand) -> Result<CliExecution> {
    let market = match open_market(&command) {
        Ok(m) => m,
        Err(v) => return Ok(CliExecution::Json(v)),
    };
    let options = UpdateOptions {
        platform: command.option_text("platform").map(str::to_owned),
        approved_capabilities: parse_approved_caps(&command),
        expected_digest: command.option_text("expected-digest").map(str::to_owned),
    };
    let all = command.option_text("all") == Some("true");
    let plugin_id = command.option_text("plugin-id").map(str::to_owned);
    if all || plugin_id.is_none() {
        match market.update_all(&options) {
            Ok(outcomes) => Ok(CliExecution::Json(json!({
                "schemaVersion": "lico.marketplace.update.v1",
                "isError": false,
                "updates": outcomes,
            }))),
            Err(failure) => Ok(CliExecution::Json(failure_envelope(&failure))),
        }
    } else {
        let id = plugin_id.ok_or_else(|| anyhow!("marketplace_plugin_id_required"))?;
        match market.update_one(&id, &options, None) {
            Ok(outcome) => Ok(CliExecution::Json(json!({
                "schemaVersion": "lico.marketplace.update.v1",
                "isError": false,
                "updates": [outcome],
            }))),
            Err(failure) => Ok(CliExecution::Json(failure_envelope(&failure))),
        }
    }
}

pub(super) fn handle_rollback(command: AdmittedCommand) -> Result<CliExecution> {
    let market = match open_market(&command) {
        Ok(m) => m,
        Err(v) => return Ok(CliExecution::Json(v)),
    };
    let plugin_id = command.required_text("plugin-id").to_owned();
    match market.rollback(&plugin_id, None) {
        Ok(outcome) => {
            let mut body = serde_json::to_value(outcome)?;
            if let Some(obj) = body.as_object_mut() {
                obj.insert(
                    "schemaVersion".to_owned(),
                    json!("lico.marketplace.rollback.v1"),
                );
                obj.insert("isError".to_owned(), json!(false));
            }
            Ok(CliExecution::Json(body))
        }
        Err(failure) => Ok(CliExecution::Json(failure_envelope(&failure))),
    }
}

pub(super) fn handle_uninstall(command: AdmittedCommand) -> Result<CliExecution> {
    let market = match open_market(&command) {
        Ok(m) => m,
        Err(v) => return Ok(CliExecution::Json(v)),
    };
    let plugin_id = command.required_text("plugin-id").to_owned();
    let purge_data = command.option_text("purge-data") == Some("true");
    match market.uninstall(&plugin_id, purge_data, None) {
        Ok(outcome) => {
            let mut body = serde_json::to_value(outcome)?;
            if let Some(obj) = body.as_object_mut() {
                obj.insert(
                    "schemaVersion".to_owned(),
                    json!("lico.marketplace.uninstall.v1"),
                );
                obj.insert("isError".to_owned(), json!(false));
            }
            Ok(CliExecution::Json(body))
        }
        Err(failure) => Ok(CliExecution::Json(failure_envelope(&failure))),
    }
}
