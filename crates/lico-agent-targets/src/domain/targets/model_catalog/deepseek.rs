//! DeepSeek Harness model catalog discovery backed by `a4aa_dsh::models`.
//!
//! No hardcoded fallback model list is carried here: models come solely from
//! live `dsh acp` `session/new` probes and on-disk `~/.dsh/profiles/*/cordis.patch.yml`
//! / installed `dsh-llm-*` plugin declarations under the target home directory.
//! An unconfigured host with no live `dsh` installation yields an empty catalog.

use super::merge::merge_adapter_rows;
use super::*;
use a4aa::ModelCatalog;
use a4aa_dsh::models::{collect_configured_models_in, collect_session_models};
use std::time::Duration;

pub(super) const SOURCE: &str = "deepseek-harness-configured-routes";
pub(super) const LIVE_SOURCE: &str = "deepseek-harness-acp:session-new";
const DEFAULT_DSH_PROBE_TIMEOUT_MS: u64 = 10_000;

pub(super) fn collect_installed_model_catalog(
    params: &Value,
    entries: &mut BTreeMap<String, ModelCatalogEntry>,
    diagnostics: &mut Vec<Value>,
) -> bool {
    if !agent_cli_model_lookup_enabled(params) {
        diagnostics.push(json!({"source": SOURCE, "status": "disabled"}));
        return false;
    }

    let mut added = 0usize;
    if let Some(program) = param_string(params, "deepseekHarnessCliPath")
        .map(PathBuf::from)
        .or_else(|| find_binary(&["dsh"]))
        && crate::domain::targets::scan_paths::discovered_agent_may_execute(&program, true)
        && let Some(acp_spec) = a4aa_dsh::card()
            .specs()
            .into_iter()
            .find(|candidate| matches!(candidate.lane, a4aa::LaneSpec::Acp { .. }))
    {
        let mut spec = acp_spec;
        spec.command.program = program.to_string_lossy().into_owned();
        let timeout = Duration::from_millis(
            param_u64(params, "agentCliModelLookupTimeoutMs")
                .unwrap_or(DEFAULT_DSH_PROBE_TIMEOUT_MS)
                .clamp(100, 60_000),
        );
        if let Ok(home) = tempfile::tempdir()
            && let Ok(workdir) = home.path().canonicalize()
            && let Some(path) = workdir.to_str()
        {
            spec.command.env = a4aa::EnvPolicy::Sanitized {
                inherit: Vec::new(),
                set: [
                    ("HOME", path.to_owned()),
                    ("USERPROFILE", path.to_owned()),
                    (
                        "DSH_HOME",
                        workdir.join(".dsh").to_string_lossy().into_owned(),
                    ),
                ]
                .into_iter()
                .map(|(key, value)| (key.to_owned(), a4aa::EnvValue::Literal(value)))
                .collect(),
            };
            if let a4aa::ModelProbe::Session(payload) = a4aa::probe_model_catalog_blocking(
                spec,
                &ModelCatalog::RpcMethod("session/new"),
                &workdir,
                timeout,
            ) {
                let rows = collect_session_models(&payload);
                added += merge_adapter_rows(entries, rows, LIVE_SOURCE);
            }
        }
    }

    if let Some(home) = home_dir_for_model_catalog(params) {
        let configured = collect_configured_models_in(&home, None);
        added += merge_adapter_rows(entries, configured, SOURCE);
    }

    if added == 0 {
        diagnostics.push(json!({"source": SOURCE, "status": "empty"}));
        return false;
    }
    true
}
