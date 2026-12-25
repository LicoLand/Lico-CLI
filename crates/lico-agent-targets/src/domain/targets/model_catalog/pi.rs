use super::*;
use lico_foundation::platform::process_supervisor::run_bounded_untrusted_agent_output;
use std::time::Duration;

const MAX_OUTPUT_BYTES: usize = 512 * 1024;
// Product policy: every model-catalog scan waits up to one minute.
const PI_CLI_MODEL_LOOKUP_TIMEOUT: Duration = Duration::from_secs(60);

pub(super) fn collect_pi_cli_model_catalog(
    params: &Value,
    entries: &mut BTreeMap<String, ModelCatalogEntry>,
    diagnostics: &mut Vec<Value>,
) -> bool {
    const SOURCE: &str = "pi-cli:list-models";
    if !agent_cli_model_lookup_enabled(params) {
        diagnostics.push(json!({"source": SOURCE, "status": "disabled"}));
        return false;
    }
    let program = param_string(params, "piCliPath")
        .map(PathBuf::from)
        .or_else(|| find_binary(&["pi"]));
    let Some(program) = program else { return false };
    if !crate::domain::targets::scan_paths::discovered_agent_may_execute(&program, true) {
        diagnostics.push(json!({"source": SOURCE, "status": "execution-denied"}));
        return false;
    }
    let mut command = Command::new(program);
    command.arg("--list-models");
    // Applied for uniformity with the other catalog lookups; this lookup runs
    // through the deliberately scrubbed untrusted-agent runner, whose
    // env_clear + whitelist is applied afterwards and still wins.
    crate::platform::user_shell_environment::apply_to_command(&mut command);
    let Ok(output) = run_bounded_untrusted_agent_output(
        &mut command,
        PI_CLI_MODEL_LOOKUP_TIMEOUT,
        MAX_OUTPUT_BYTES,
    ) else {
        diagnostics.push(json!({"source": SOURCE, "status": "command-failed"}));
        return false;
    };
    if output.timed_out || output.truncated || !output.status.is_some_and(|status| status.success())
    {
        diagnostics.push(json!({"source": SOURCE, "status": "unavailable"}));
        return false;
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    if collect_pi_models_from_output(&raw, entries) == 0 {
        diagnostics.push(json!({"source": SOURCE, "status": "empty"}));
        return false;
    }
    true
}

fn collect_pi_models_from_output(
    raw: &str,
    entries: &mut BTreeMap<String, ModelCatalogEntry>,
) -> usize {
    let before = entries.len();
    for line in raw.lines().skip(1) {
        let columns = line.split_whitespace().collect::<Vec<_>>();
        if columns.len() < 2 {
            continue;
        }
        let efforts = (columns.get(4).copied() == Some("yes"))
            .then_some(["off", "minimal", "low", "medium", "high", "xhigh", "max"])
            .into_iter()
            .flatten()
            .map(str::to_owned)
            .collect();
        let selector = format!("{}/{}", columns[0], columns[1]);
        add_model_catalog_entry_with_provider(
            entries,
            &selector,
            Some(columns[1]),
            Some(columns[0]),
            None,
            "pi-cli:list-models",
            efforts,
        );
    }
    entries.len().saturating_sub(before)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pi_native_model_table() {
        let mut entries = BTreeMap::new();
        let table = "provider model context max-out thinking images\nacme alpha 1M 8K yes no\n";
        assert_eq!(collect_pi_models_from_output(table, &mut entries), 1);
        let model = entries.values().next().unwrap();
        assert_eq!(model.name, "acme/alpha");
        assert_eq!(model.display_name, "Alpha");
        assert_eq!(model.provider_id.as_deref(), Some("acme"));
        assert!(model.reasoning_efforts.contains(&"max".to_string()));
        assert!(model.sources.contains("pi-cli:list-models"));
        assert_eq!(collect_pi_models_from_output(table, &mut entries), 0);
    }

    #[test]
    fn disabled_lookup_does_not_claim_a_native_refresh() {
        let catalog = model_catalog_for_target(
            &crate::port::fixtures::packaged(),
            "pi",
            None,
            &json!({
                "enableAgentCliModelLookup": false,
                "includeHistoryModelCatalog": false,
            }),
        );
        assert!(
            !catalog["sources"]
                .as_array()
                .is_some_and(|sources| sources.contains(&json!("pi-cli:list-models")))
        );
    }

    #[cfg(unix)]
    #[test]
    fn empty_lookup_does_not_claim_a_native_refresh() {
        let _pin =
            crate::platform::user_shell_environment::pin_process_env_snapshot_for_testing(&[]);
        let catalog = model_catalog_for_target(
            &crate::port::fixtures::packaged(),
            "pi",
            None,
            &json!({
                "enableAgentCliModelLookup": true,
                "includeHistoryModelCatalog": false,
                "piCliPath": "/usr/bin/true",
            }),
        );
        assert!(
            !catalog["sources"]
                .as_array()
                .is_some_and(|sources| sources.contains(&json!("pi-cli:list-models")))
        );
        assert!(catalog["diagnostics"].as_array().unwrap().contains(&json!({
            "source": "pi-cli:list-models", "status": "empty"
        })));
    }
}
