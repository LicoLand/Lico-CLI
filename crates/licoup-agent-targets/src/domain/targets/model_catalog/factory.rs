use super::merge::merge_adapter_rows;
use super::*;
use a4aa::catalog::CatalogModelRow;
use a4aa_factory::models::{
    LIST_MODELS_SPAWN_ARGS, collect_cached_provider_models, collect_settings_models,
    list_models_request_line, parse_exec_help_models, parse_list_models_response_line,
};
use licoup_foundation::platform::process_supervisor::{
    run_bounded_command_input, run_bounded_untrusted_agent_output,
};
use std::time::Duration;

pub(super) const FACTORY_SETTINGS_SOURCE: &str = "factory-settings";
pub(super) const FACTORY_CACHE_SOURCE: &str = "factory-model-cache";
pub(super) const FACTORY_CLI_LIST_MODELS_SOURCE: &str = "factory-cli:list-models";
pub(super) const FACTORY_CLI_HELP_SOURCE: &str = "factory-cli:help";

// The native `droid.list_models` probe answers without opening a session
// (measured ~2-3s including process startup); the bounded defaults leave
// generous headroom for a cold, unauthenticated CLI.
const DEFAULT_FACTORY_CLI_MODEL_LOOKUP_TIMEOUT_MS: u64 = 15_000;
const MIN_FACTORY_CLI_MODEL_LOOKUP_TIMEOUT_MS: u64 = 100;
const MAX_FACTORY_CLI_MODEL_LOOKUP_TIMEOUT_MS: u64 = 60_000;
const MAX_FACTORY_CLI_MODEL_LOOKUP_OUTPUT_BYTES: usize = 1024 * 1024;

/// Collects the models Factory actually knows about on this host from local
/// state: the ones the user configured in `~/.factory/settings.json`
/// (session default, per-provider choices, custom models, subagent and
/// mission roles) plus the connected provider model cache under
/// `~/.factory/cache`. Nothing is invented — an install with no configured
/// or cached models yields an empty catalog. This is the cold-start path and
/// the fallback while the live `droid.list_models` probe is unavailable.
///
/// Returns the explicitly configured session default model, when present.
pub(super) fn collect_factory_model_catalog(
    params: &Value,
    entries: &mut BTreeMap<String, ModelCatalogEntry>,
    sources: &mut BTreeSet<String>,
    diagnostics: &mut Vec<Value>,
) -> Option<String> {
    let home = home_dir_for_model_catalog(params)?;
    let mut default_model = None::<String>;
    let settings = home.join(".factory").join("settings.json");
    if crate::domain::targets::scan_paths::probe_exists_under_home(&settings, &home) {
        match fs::read_to_string(&settings)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        {
            Some(document) => {
                let catalog = collect_settings_models(&document);
                default_model = catalog.default_model;
                let added = merge_adapter_rows(entries, catalog.models, FACTORY_SETTINGS_SOURCE);
                sources.insert(FACTORY_SETTINGS_SOURCE.to_string());
                if added == 0 && default_model.is_none() {
                    diagnostics.push(json!({"source": FACTORY_SETTINGS_SOURCE, "status": "empty"}));
                }
            }
            None => diagnostics
                .push(json!({"source": FACTORY_SETTINGS_SOURCE, "status": "unparseable"})),
        }
    }
    let cache_root = home
        .join(".factory")
        .join("cache")
        .join("connected-model-provider-models");
    let mut cache_files = Vec::<PathBuf>::new();
    collect_json_model_catalog_files(&cache_root, &mut cache_files);
    for path in cache_files {
        if !crate::domain::targets::scan_paths::probe_exists_under_home(&path, &home) {
            continue;
        }
        let Some(document) = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        else {
            continue;
        };
        if merge_adapter_rows(
            entries,
            collect_cached_provider_models(&document),
            FACTORY_CACHE_SOURCE,
        ) > 0
        {
            sources.insert(FACTORY_CACHE_SOURCE.to_string());
        }
    }
    default_model
}

/// Live native catalog: one `droid.list_models` request over the
/// `stream-jsonrpc` session protocol. On success the response is the
/// authoritative catalog — every retired settings or history row is
/// replaced, because `droid` itself refuses models the account cannot use.
/// Returns `true` only when the live rows replaced the catalog.
pub(super) fn collect_factory_cli_model_catalog(
    params: &Value,
    entries: &mut BTreeMap<String, ModelCatalogEntry>,
    sources: &mut BTreeSet<String>,
    diagnostics: &mut Vec<Value>,
) -> bool {
    if !agent_cli_model_lookup_enabled(params) {
        diagnostics.push(json!({
            "source": FACTORY_CLI_LIST_MODELS_SOURCE,
            "status": "disabled",
        }));
        return false;
    }
    let Some(program) = factory_cli_program(params) else {
        diagnostics.push(json!({
            "source": FACTORY_CLI_LIST_MODELS_SOURCE,
            "status": "binary-unavailable",
        }));
        return false;
    };
    if !crate::domain::targets::scan_paths::discovered_agent_may_execute(&program, true) {
        diagnostics.push(json!({
            "source": FACTORY_CLI_LIST_MODELS_SOURCE,
            "status": "execution-denied",
        }));
        return false;
    }
    match probe_factory_list_models(params, &program) {
        Ok(rows) if !rows.is_empty() => {
            replace_with_live_catalog(rows, entries, sources);
            true
        }
        Ok(_) => {
            diagnostics.push(json!({
                "source": FACTORY_CLI_LIST_MODELS_SOURCE,
                "status": "empty",
            }));
            false
        }
        Err(status) => {
            diagnostics.push(json!({
                "source": FACTORY_CLI_LIST_MODELS_SOURCE,
                "status": status,
            }));
            false
        }
    }
}

/// Offline fallback for an unauthenticated or broken CLI: the `droid exec
/// --help` text carries the built-in and custom model tables with per-model
/// reasoning lists. Rows merge into (not replace) the local catalog.
///
/// Returns the help text's `(default)` model, when marked.
pub(super) fn collect_factory_help_model_catalog(
    params: &Value,
    entries: &mut BTreeMap<String, ModelCatalogEntry>,
    sources: &mut BTreeSet<String>,
    diagnostics: &mut Vec<Value>,
) -> Option<String> {
    if !agent_cli_model_lookup_enabled(params) {
        return None;
    }
    let Some(program) = factory_cli_program(params) else {
        diagnostics.push(json!({
            "source": FACTORY_CLI_HELP_SOURCE,
            "status": "binary-unavailable",
        }));
        return None;
    };
    if !crate::domain::targets::scan_paths::discovered_agent_may_execute(&program, true) {
        diagnostics.push(json!({
            "source": FACTORY_CLI_HELP_SOURCE,
            "status": "execution-denied",
        }));
        return None;
    }
    let mut command = Command::new(&program);
    command.arg("exec").arg("--help");
    // This lookup runs only after the user selects Factory. The child
    // observes the user shell environment (ADR 0007): `droid` reads the same
    // auth and configuration it has in the user's terminal.
    crate::platform::user_shell_environment::apply_to_command(&mut command);
    let output = run_bounded_untrusted_agent_output(
        &mut command,
        Duration::from_millis(factory_cli_lookup_timeout_ms(params)),
        MAX_FACTORY_CLI_MODEL_LOOKUP_OUTPUT_BYTES,
    );
    let Ok(output) = output else {
        diagnostics.push(json!({
            "source": FACTORY_CLI_HELP_SOURCE,
            "status": "command-failed",
        }));
        return None;
    };
    if output.timed_out || output.truncated || !output.status.is_some_and(|status| status.success())
    {
        diagnostics.push(json!({
            "source": FACTORY_CLI_HELP_SOURCE,
            "status": "unavailable",
        }));
        return None;
    }
    let catalog = parse_exec_help_models(&String::from_utf8_lossy(&output.stdout));
    let default_model = catalog
        .default_model
        .and_then(|default| sanitize_model_name(&default));
    if merge_adapter_rows(entries, catalog.models, FACTORY_CLI_HELP_SOURCE) == 0 {
        diagnostics.push(json!({
            "source": FACTORY_CLI_HELP_SOURCE,
            "status": "empty",
        }));
        return None;
    }
    sources.insert(FACTORY_CLI_HELP_SOURCE.to_string());
    default_model
}

/// The live catalog replaces every previously collected row: settings and
/// cache state may name models the installed `droid` no longer accepts.
fn replace_with_live_catalog(
    rows: Vec<CatalogModelRow>,
    entries: &mut BTreeMap<String, ModelCatalogEntry>,
    sources: &mut BTreeSet<String>,
) {
    let mut live = BTreeMap::new();
    merge_adapter_rows(&mut live, rows, FACTORY_CLI_LIST_MODELS_SOURCE);
    *entries = live;
    sources.clear();
    sources.insert(FACTORY_CLI_LIST_MODELS_SOURCE.to_string());
}

fn factory_cli_program(params: &Value) -> Option<PathBuf> {
    param_string(params, "factoryCliPath")
        .or_else(|| param_string(params, "droidCliPath"))
        .map(PathBuf::from)
        .or_else(|| {
            crate::domain::targets::catalog::target_def("factory")
                .ok()
                .and_then(|def| crate::domain::targets::binaries::find_target_binary(&def, params))
        })
}

fn factory_cli_lookup_timeout_ms(params: &Value) -> u64 {
    param_u64(params, "factoryCliModelLookupTimeoutMs")
        .or_else(|| param_u64(params, "agentCliModelLookupTimeoutMs"))
        .unwrap_or(DEFAULT_FACTORY_CLI_MODEL_LOOKUP_TIMEOUT_MS)
        .clamp(
            MIN_FACTORY_CLI_MODEL_LOOKUP_TIMEOUT_MS,
            MAX_FACTORY_CLI_MODEL_LOOKUP_TIMEOUT_MS,
        )
}

fn probe_factory_list_models(
    params: &Value,
    program: &Path,
) -> Result<Vec<CatalogModelRow>, &'static str> {
    let mut command = Command::new(program);
    command.args(LIST_MODELS_SPAWN_ARGS);
    crate::platform::user_shell_environment::apply_to_command(&mut command);
    let request = format!("{}\n", list_models_request_line("1"));
    let output = run_bounded_command_input(
        &mut command,
        request.as_bytes(),
        Duration::from_millis(factory_cli_lookup_timeout_ms(params)),
        MAX_FACTORY_CLI_MODEL_LOOKUP_OUTPUT_BYTES,
    )
    .map_err(|_| "command-failed")?;
    if output.timed_out {
        return Err("timeout");
    }
    if output.truncated {
        return Err("output-too-large");
    }
    if !output.status.is_some_and(|status| status.success()) {
        return Err("command-exited");
    }
    parse_factory_list_models_stdout(&String::from_utf8_lossy(&output.stdout))
}

/// The request id the probe binds ("1") echoed by the native response gate.
const LIST_MODELS_REQUEST_ID: &str = "1";

fn parse_factory_list_models_stdout(raw: &str) -> Result<Vec<CatalogModelRow>, &'static str> {
    for line in raw.lines() {
        if let Some(rows) = parse_list_models_response_line(line, LIST_MODELS_REQUEST_ID) {
            return Ok(rows);
        }
    }
    Err("no-models-response")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_settings() -> Value {
        json!({
            "sessionDefaultSettings": {"model": "gemini-test-carbon", "reasoningEffort": "high"},
            "modelProviderChoices": {"gpt-test-astra": "custom:chatgpt/gpt-test-astra"},
            "compactionModel": "current-model",
            "missionOrchestratorModel": "gemini-test-carbon",
            "missionModelSettings": {
                "workerModel": "custom:chatgpt/gpt-test-sol",
                "validationWorkerModel": "gemini-test-hydrogen",
            },
            "subagentModelSettings": {
                "heavyModel": "inherit",
                "mediumModel": "custom:chatgpt/gpt-test-sol",
                "lightModel": "custom:chatgpt/gpt-test-luna",
            },
            "customModels": [
                {
                    "id": "custom:opencode-test-deepseek-fast",
                    "displayName": "OpenCode Test · DeepSeek Fast",
                    "provider": "generic-chat-completion-api",
                    "reasoningEffort": "max"
                }
            ],
        })
    }

    #[test]
    fn parses_settings_models_and_default() {
        let mut entries = BTreeMap::new();
        let catalog = collect_settings_models(&synthetic_settings());
        let default = catalog.default_model;
        merge_adapter_rows(&mut entries, catalog.models, FACTORY_SETTINGS_SOURCE);
        assert_eq!(default.as_deref(), Some("gemini-test-carbon"));
        let names = entries
            .values()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>();
        for expected in [
            "gemini-test-carbon",
            "gpt-test-astra",
            "gpt-test-sol",
            "gemini-test-hydrogen",
            "gpt-test-luna",
        ] {
            assert!(names.contains(&expected), "missing {expected}");
        }
        assert!(!names.contains(&"current-model"));
        // The `inherit` sentinel never becomes a selectable row.
        assert!(
            !names
                .iter()
                .any(|name| name.eq_ignore_ascii_case("inherit"))
        );
        let sol = entries
            .values()
            .find(|entry| entry.name == "gpt-test-sol")
            .unwrap();
        assert_eq!(sol.provider_id.as_deref(), Some("chatgpt"));
        // customModels rows keep the exact native selector and metadata.
        let custom = entries
            .values()
            .find(|entry| entry.name == "custom:opencode-test-deepseek-fast")
            .expect("custom model row");
        assert_eq!(
            custom.display_name,
            canonical_model_display_name("OpenCode Test · DeepSeek Fast")
        );
        assert_eq!(
            custom.provider_id.as_deref(),
            Some("generic-chat-completion-api")
        );
        assert_eq!(custom.reasoning_efforts, vec!["max"]);
    }

    #[test]
    fn parses_connected_provider_cache_rows() {
        let mut entries = BTreeMap::new();
        merge_adapter_rows(
            &mut entries,
            collect_cached_provider_models(&json!({
                "checkedAt": 1,
                "availableModels": {
                    "gemini-cache-one": {"id": "gemini-cache-one"},
                    "gemini-cache-two": {},
                },
            })),
            FACTORY_CACHE_SOURCE,
        );
        let names = entries
            .values()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>();
        assert!(names.contains(&"gemini-cache-one"));
        assert!(names.contains(&"gemini-cache-two"));
    }

    #[test]
    fn empty_factory_home_yields_no_invented_models() {
        let dir =
            std::env::temp_dir().join(format!("licoup-factory-home-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let mut entries = BTreeMap::new();
        let mut sources = BTreeSet::new();
        let mut diagnostics = Vec::new();
        let default = collect_factory_model_catalog(
            &json!({"homeDir": dir.display().to_string()}),
            &mut entries,
            &mut sources,
            &mut diagnostics,
        );
        assert_eq!(default, None);
        assert!(entries.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn collects_from_synthetic_factory_home() {
        let dir =
            std::env::temp_dir().join(format!("licoup-factory-home-{}", uuid::Uuid::new_v4()));
        let factory = dir.join(".factory");
        fs::create_dir_all(
            factory
                .join("cache")
                .join("connected-model-provider-models"),
        )
        .unwrap();
        fs::write(
            factory.join("settings.json"),
            synthetic_settings().to_string(),
        )
        .unwrap();
        fs::write(
            factory
                .join("cache")
                .join("connected-model-provider-models")
                .join("abc.json"),
            json!({"checkedAt": 1, "availableModels": {"gemini-cache-one": {}}}).to_string(),
        )
        .unwrap();
        let mut entries = BTreeMap::new();
        let mut sources = BTreeSet::new();
        let mut diagnostics = Vec::new();
        let default = collect_factory_model_catalog(
            &json!({"homeDir": dir.display().to_string()}),
            &mut entries,
            &mut sources,
            &mut diagnostics,
        );
        assert_eq!(default.as_deref(), Some("gemini-test-carbon"));
        assert!(sources.contains(FACTORY_SETTINGS_SOURCE));
        assert!(sources.contains(FACTORY_CACHE_SOURCE));
        assert!(
            entries
                .values()
                .any(|entry| entry.name == "gemini-cache-one")
        );
        // The picker row is provider-scoped but the configured default is
        // the exact native selector, not its unqualified model component.
        fs::write(
            factory.join("settings.json"),
            json!({"sessionDefaultSettings": {"model": "  custom:chatgpt/gpt-test-sol  "}})
                .to_string(),
        )
        .unwrap();
        entries.clear();
        let default = collect_factory_model_catalog(
            &json!({"homeDir": dir}),
            &mut entries,
            &mut sources,
            &mut diagnostics,
        );
        assert_eq!(default.as_deref(), Some("custom:chatgpt/gpt-test-sol"));
        assert!(entries.values().any(|entry| entry.name == "gpt-test-sol"
            && entry.provider_id.as_deref() == Some("chatgpt")
            && entry.sources.contains(FACTORY_SETTINGS_SOURCE)));
        fs::remove_dir_all(dir).unwrap();
    }

    fn live_response_line() -> String {
        concat!(
            r#"{"jsonrpc":"2.0","type":"response","factoryProtocolVersion":"1.475.0","id":"1","result":{"models":["#,
            r#"{"id":"gemini-4-carbon","modelId":"gemini-4-carbon","modelProvider":"google","displayName":"Gemini 4 Carbon","supportedReasoningEfforts":["low","medium","high"],"isCustom":false,"disabled":false},"#,
            r#"{"id":"gpt-6.2-sol","modelId":"gpt-6.2-sol","modelProvider":"openai","displayName":"GPT-6.2 Sol","supportedReasoningEfforts":["low","medium","high","xhigh","max"],"isCustom":false,"disabled":false},"#,
            r#"{"id":"custom:chatgpt/gpt-6.2-sol","modelId":null,"modelProvider":"openai","displayName":"GPT-6.2 Sol · ChatGPT","supportedReasoningEfforts":["low","medium","high","xhigh","max"],"isCustom":true,"disabled":false},"#,
            r#"{"id":"auto","modelProvider":"factory","displayName":"Auto Model","supportedReasoningEfforts":["none"],"isCustom":false,"disabled":false}"#,
            r#"]}}"#
        )
        .to_string()
    }

    #[test]
    fn live_stdout_yields_native_rows_in_native_order() {
        let rows = parse_factory_list_models_stdout(&format!(
            "{}\n{}\n",
            live_response_line(),
            r#"{"jsonrpc":"2.0","type":"notification","method":"droid.session_notification","params":{}}"#
        ))
        .expect("the response line parses");
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "gemini-4-carbon",
                "gpt-6.2-sol",
                "custom:chatgpt/gpt-6.2-sol",
                "auto"
            ]
        );
        let carbon = rows.first().unwrap();
        assert_eq!(carbon.display_name.as_deref(), Some("Gemini 4 Carbon"));
        assert_eq!(carbon.reasoning_efforts, vec!["low", "medium", "high"]);
        // An error response or wrong id is not a catalog.
        assert_eq!(
            parse_factory_list_models_stdout(
                r#"{"jsonrpc":"2.0","type":"response","id":"1","error":{"code":-32602}}"#,
            ),
            Err("no-models-response")
        );
        assert_eq!(
            parse_factory_list_models_stdout(
                r#"{"jsonrpc":"2.0","type":"response","id":"9","result":{"models":[]}}"#,
            ),
            Err("no-models-response")
        );
    }

    #[test]
    fn live_rows_replace_the_whole_catalog_and_sources() {
        let mut entries = BTreeMap::new();
        let mut sources = BTreeSet::new();
        let mut diagnostics = Vec::new();
        collect_factory_model_catalog(
            &json!({"homeDir": "/nonexistent-licoup-factory-home"}),
            &mut entries,
            &mut sources,
            &mut diagnostics,
        );
        add_model_catalog_entry(&mut entries, "gemini-4-retired", "config", BTreeSet::new());
        sources.insert("config".to_string());
        sources.insert("history".to_string());
        assert!(entries.contains_key("gemini-4-retired"));

        let rows = parse_factory_list_models_stdout(&live_response_line()).unwrap();
        replace_with_live_catalog(rows, &mut entries, &mut sources);
        assert!(
            !entries
                .values()
                .any(|entry| entry.name == "gemini-4-retired")
        );
        assert_eq!(
            sources.iter().map(String::as_str).collect::<Vec<_>>(),
            vec![FACTORY_CLI_LIST_MODELS_SOURCE]
        );
        let carbon = entries
            .values()
            .find(|entry| entry.name == "gemini-4-carbon")
            .expect("live row");
        assert_eq!(carbon.reasoning_efforts, vec!["low", "medium", "high"]);
        let connected = entries
            .values()
            .find(|entry| entry.name == "custom:chatgpt/gpt-6.2-sol")
            .expect("connected row");
        assert_eq!(connected.provider_id.as_deref(), Some("openai"));
        assert_eq!(
            connected.display_name,
            canonical_model_display_name("GPT-6.2 Sol · ChatGPT")
        );
        assert_eq!(
            connected.reasoning_efforts,
            vec!["low", "medium", "high", "xhigh", "max"]
        );
        // The router's lone `none` means no configurable effort column.
        let auto = entries
            .values()
            .find(|entry| entry.name == "auto")
            .expect("auto row");
        assert!(auto.reasoning_efforts.is_empty());
    }

    #[test]
    fn help_rows_merge_without_replacing_and_surface_the_vendor_default() {
        let help = "\
Available Models:
  gemini-4-carbon                               Gemini 4 Carbon
  gpt-6.2-sol                                   GPT-6.2 Sol (default)

Custom Models:
  custom:opencode-go-deepseek                   OpenCode Go · DeepSeek

Model details:
  - Gemini 4 Carbon: supports reasoning: Yes; supported: [low, medium, high]; default: medium
  - GPT-6.2 Sol: supports reasoning: Yes; supported: [low, medium, high, xhigh, max]; default: medium
";
        let catalog = parse_exec_help_models(help);
        assert_eq!(catalog.default_model.as_deref(), Some("gpt-6.2-sol"));
        let mut entries = BTreeMap::new();
        add_model_catalog_entry(&mut entries, "gemini-4-retired", "config", BTreeSet::new());
        let added = merge_adapter_rows(&mut entries, catalog.models, FACTORY_CLI_HELP_SOURCE);
        assert_eq!(added, 3);
        assert!(
            entries
                .values()
                .any(|entry| entry.name == "gemini-4-retired")
        );
        let carbon = entries
            .values()
            .find(|entry| entry.name == "gemini-4-carbon")
            .expect("help row");
        assert_eq!(carbon.reasoning_efforts, vec!["low", "medium", "high"]);
        assert!(
            entries
                .values()
                .find(|entry| entry.name == "custom:opencode-go-deepseek")
                .is_some()
        );
    }
}
