use super::merge::merge_adapter_rows;
use super::*;
use a4aa_devin::models::{configured_default_model_from_config_json, parse_models_output};
use licoup_foundation::platform::process_supervisor::run_bounded_untrusted_agent_output;
use std::time::Duration;

const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const DEVIN_CLI_MODEL_LOOKUP_TIMEOUT_MS: u64 = 60_000;
pub(super) const DEVIN_CLI_SOURCE: &str = "devin-cli:models";

pub(super) fn collect_devin_cli_model_catalog(
    params: &Value,
    entries: &mut BTreeMap<String, ModelCatalogEntry>,
    fusion: &mut BTreeMap<String, ModelCatalogEntry>,
    diagnostics: &mut Vec<Value>,
) -> bool {
    if !agent_cli_model_lookup_enabled(params) {
        diagnostics.push(json!({"source": DEVIN_CLI_SOURCE, "status": "disabled"}));
        return false;
    }
    let program = param_string(params, "devinCliPath")
        .map(PathBuf::from)
        .or_else(|| find_binary(&["devin"]));
    let Some(program) = program else {
        return false;
    };
    if !crate::domain::targets::scan_paths::discovered_agent_may_execute(&program, true) {
        diagnostics.push(json!({"source": DEVIN_CLI_SOURCE, "status": "execution-denied"}));
        return false;
    }
    let mut command = Command::new(program);
    command.arg("models");
    crate::platform::user_shell_environment::apply_to_command(&mut command);
    let Ok(output) = run_bounded_untrusted_agent_output(
        &mut command,
        Duration::from_millis(
            param_u64(params, "agentCliModelLookupTimeoutMs")
                .unwrap_or(DEVIN_CLI_MODEL_LOOKUP_TIMEOUT_MS)
                .clamp(100, DEVIN_CLI_MODEL_LOOKUP_TIMEOUT_MS),
        ),
        MAX_OUTPUT_BYTES,
    ) else {
        diagnostics.push(json!({"source": DEVIN_CLI_SOURCE, "status": "command-failed"}));
        return false;
    };
    if output.timed_out || output.truncated || !output.status.is_some_and(|status| status.success())
    {
        diagnostics.push(json!({"source": DEVIN_CLI_SOURCE, "status": "unavailable"}));
        return false;
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let catalog = if param_bool(params, "nativeModelIds") == Some(true) {
        dispatch_catalog(&raw)
    } else {
        parse_models_output(&raw)
    };
    if merge_devin_catalog(catalog, entries, fusion) == 0 {
        diagnostics.push(json!({"source": DEVIN_CLI_SOURCE, "status": "empty"}));
        return false;
    }
    true
}

// The picker groups effort variants, but Devin's ACP --model argument takes
// the original table ID. Preserve only rows recognized by the adapter, never
// synthesize a variant or flatten a Fusion sidekick into a dispatch target.
fn dispatch_catalog(raw: &str) -> a4aa_devin::models::DevinModelsCatalog {
    let mut catalog = parse_models_output("");
    for line in raw.lines() {
        let Some(id) = line
            .strip_prefix("  ")
            .and_then(|row| row.split_whitespace().next())
        else {
            continue;
        };
        if id.starts_with("fusion-") {
            continue;
        }
        if let Some(mut model) = parse_models_output(line).models.into_iter().next() {
            model.id = id.to_owned();
            model.reasoning_efforts.clear();
            catalog.models.push(model);
        }
    }
    catalog
}

/// Fusion leads keep their effort/speed selectors; compatible sidekicks
/// belong to the lead, never to the flat model picker.
fn merge_devin_catalog(
    catalog: a4aa_devin::models::DevinModelsCatalog,
    entries: &mut BTreeMap<String, ModelCatalogEntry>,
    fusion: &mut BTreeMap<String, ModelCatalogEntry>,
) -> usize {
    for (lead, sidekicks) in catalog.fusion_sidekicks {
        let entry = fusion
            .entry(lead.clone())
            .or_insert_with(|| ModelCatalogEntry {
                display_name: canonical_model_display_name(&lead),
                name: lead,
                provider: Some("devin".to_string()),
                provider_id: None,
                provider_inferred: false,
                ephemeral: false,
                sources: BTreeSet::from([DEVIN_CLI_SOURCE.to_string()]),
                reasoning_efforts: Vec::new(),
            });
        entry.extend_reasoning_efforts(sidekicks);
    }
    merge_adapter_rows(entries, catalog.models, DEVIN_CLI_SOURCE)
}

/// The user's explicit model selection in `~/.config/devin/config.json`. Only
/// non-secret selection keys are read; the file frequently carries no model
/// key at all, in which case the CLI catalog stands on its own.
pub(super) fn devin_configured_default_model(params: &Value) -> Option<String> {
    let home = home_dir_for_model_catalog(params)?;
    let path = home.join(".config").join("devin").join("config.json");
    if !crate::domain::targets::scan_paths::probe_exists_under_home(&path, &home) {
        return None;
    }
    let document = fs::read_to_string(path).ok()?;
    let value = serde_json::from_str::<Value>(&document).ok()?;
    configured_default_model_from_config_json(&value)
}

/// Most recent non-empty model recorded in the Devin CLI session store
/// (`~/.local/share/devin/cli/sessions.db`). The database can reach tens of
/// gigabytes, so the lookup is one indexed read: `idx_sessions_activity`
/// serves the `ORDER BY last_activity_at DESC LIMIT 1` ordering and the file
/// is opened strictly read-only. Nothing is invented when the store is
/// absent.
pub(super) fn devin_sessions_default_model(params: &Value) -> Option<String> {
    let home = home_dir_for_model_catalog(params)?;
    let path = home
        .join(".local")
        .join("share")
        .join("devin")
        .join("cli")
        .join("sessions.db");
    if !crate::domain::targets::scan_paths::probe_exists_under_home(&path, &home) {
        return None;
    }
    let connection = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = connection.busy_timeout(Duration::from_millis(1000));
    let model = connection
        .query_row(
            "SELECT model FROM sessions WHERE hidden = 0 AND model != '' \
             ORDER BY last_activity_at DESC LIMIT 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()?;
    sanitize_model_name(&model)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_ids_preserve_actual_effort_and_speed_without_creating_extra_variants() {
        let catalog = dispatch_catalog(
            "SWE-2 Flash (swe-2-flash)\n  aliases: swe\n  swe-2-flash-high    SWE-2 Flash High [262K]\n  swe-2-flash-max-lightning    SWE-2 Flash Max [262K]\n  swe-2-1    SWE 2.1 [262K]\n  fusion-example-sidekick-swe-2-flash-max    Fusion",
        );
        assert_eq!(
            catalog
                .models
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            ["swe-2-flash-high", "swe-2-flash-max-lightning", "swe-2-1"]
        );
    }

    #[test]
    fn parses_devin_models_output() {
        let raw = "Available models (2 families)\n\
                   \n\
                   SWE-2.1 (swe-2.1)\n\
                   \x20 swe-2-1-medium                                                             SWE-2.1 Medium  [262K context, Free]\n\
                   \x20 swe-2-1                                                                    SWE-2.1  [262K context, Free]\n\
                   \n\
                   SWE-2 (swe-2)\n\
                   \x20 aliases: swe\n\
                   \x20 swe-2-high                                                                 SWE-2 High  [262K context, Free]\n";
        let mut entries = BTreeMap::new();
        let mut fusion = BTreeMap::new();
        let count = merge_devin_catalog(parse_models_output(raw), &mut entries, &mut fusion);
        assert_eq!(count, 2);
        let names = entries
            .values()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>();
        assert!(names.contains(&"swe-2-1"));
        assert!(names.contains(&"swe-2"));
        assert!(!names.contains(&"swe-2-1-medium"));
        assert!(!names.contains(&"swe-2-high"));
        assert!(!names.contains(&"swe"));
        let swe_2_1 = entries
            .values()
            .find(|entry| entry.name == "swe-2-1")
            .unwrap();
        assert_eq!(swe_2_1.reasoning_efforts, vec!["medium".to_string()]);
        assert_eq!(swe_2_1.provider_id.as_deref(), Some("devin"));
        assert_eq!(
            swe_2_1.display_name,
            canonical_model_display_name("SWE-2.1")
        );
        assert!(
            entries
                .values()
                .all(|entry| entry.sources.contains(DEVIN_CLI_SOURCE))
        );
    }

    #[test]
    fn fusion_combinations_collapse_into_structured_sidekick_metadata() {
        let raw = "Available models (2 families)\n\
                   \n\
                   Claude Opus 5.5 (claude-opus-5.5)\n\
                   \x20 claude-opus-5-5-medium                                                     Claude Opus 5.5 Medium  [1M context]\n\
                   \x20 claude-opus-5-5-high                                                       Claude Opus 5.5 High  [1M context]\n\
                   \n\
                   Fusion (fusion)\n\
                   \x20 fusion-claude-opus-5-5-medium-sidekick-swe-2-medium                        Fusion (Claude Opus 5.5 Medium + SWE-2 Medium)  [1M context]\n\
                   \x20 fusion-claude-opus-5-5-high-sidekick-swe-2-1-medium                        Fusion (Claude Opus 5.5 High + SWE-2.1 Medium)  [1M context]\n\
                   \x20 fusion-claude-opus-5-5-medium-sidekick-swe-2-1-medium                      Fusion (Claude Opus 5.5 Medium + SWE-2.1 Medium)  [1M context]\n";
        let mut entries = BTreeMap::new();
        let mut fusion = BTreeMap::new();
        let count = merge_devin_catalog(parse_models_output(raw), &mut entries, &mut fusion);
        assert_eq!(count, 1);
        assert!(
            entries
                .values()
                .all(|entry| !entry.name.starts_with("fusion-"))
        );
        let lead = fusion.get("claude-opus-5-5-medium").unwrap();
        assert_eq!(lead.provider.as_deref(), Some("devin"));
        assert!(lead.sources.contains(DEVIN_CLI_SOURCE));
        assert_eq!(
            lead.reasoning_efforts,
            vec!["swe-2-medium".to_string(), "swe-2-1-medium".to_string()]
        );
        assert!(fusion.contains_key("claude-opus-5-5-high"));
    }

    #[test]
    fn reads_configured_default_model_without_secret_keys() {
        let dir = std::env::temp_dir().join(format!("licoup-devin-home-{}", uuid::Uuid::new_v4()));
        let config_dir = dir.join(".config").join("devin");
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(
            config_dir.join("config.json"),
            json!({"version": 1, "model": "swe-2-1-medium", "api_key": "redacted"}).to_string(),
        )
        .unwrap();
        let default =
            devin_configured_default_model(&json!({"homeDir": dir.display().to_string()}));
        assert_eq!(default.as_deref(), Some("swe-2-1-medium"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reads_latest_model_from_sessions_db_when_config_silent() {
        let dir = std::env::temp_dir().join(format!("licoup-devin-home-{}", uuid::Uuid::new_v4()));
        let cli_dir = dir.join(".local").join("share").join("devin").join("cli");
        fs::create_dir_all(&cli_dir).unwrap();
        let connection = rusqlite::Connection::open(cli_dir.join("sessions.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE sessions(id TEXT PRIMARY KEY, model TEXT, hidden INTEGER, last_activity_at INTEGER);",
            )
            .unwrap();
        connection
            .execute("INSERT INTO sessions VALUES('a', 'swe-2', 0, 100)", [])
            .unwrap();
        connection
            .execute(
                "INSERT INTO sessions VALUES('b', 'swe-2-1-medium', 0, 200)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO sessions VALUES('c', 'hidden-model', 1, 300)",
                [],
            )
            .unwrap();
        drop(connection);
        let default = devin_sessions_default_model(&json!({"homeDir": dir.display().to_string()}));
        assert_eq!(default.as_deref(), Some("swe-2-1-medium"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_sessions_db_yields_no_invented_default() {
        let dir = std::env::temp_dir().join(format!("licoup-devin-home-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let default = devin_sessions_default_model(&json!({"homeDir": dir.display().to_string()}));
        assert_eq!(default, None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_config_yields_no_invented_default() {
        let dir = std::env::temp_dir().join(format!("licoup-devin-home-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let default =
            devin_configured_default_model(&json!({"homeDir": dir.display().to_string()}));
        assert_eq!(default, None);
        fs::remove_dir_all(dir).unwrap();
    }
}
