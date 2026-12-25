use super::{AdmittedCommand, CliExecution, admitted_params};
use anyhow::Result;
use serde_json::Value;

/// The ledger store requires an explicit `stateRoot`; a CLI invocation without
/// `--state-root` defaults to the same client-state root `CollectionStore`
/// resolves for the portable data home, so desktop invocations never fail
/// closed on a missing flag.
fn with_default_state_root(mut params: Value) -> Result<Value> {
    let missing = params
        .get("stateRoot")
        .and_then(Value::as_str)
        .is_none_or(|root| root.trim().is_empty());
    if missing {
        let root = lico_client_state::paths::portable_state_root()?;
        params["stateRoot"] = Value::String(root.to_string_lossy().into_owned());
    }
    Ok(params)
}

pub(super) fn handle_agent_usage_scan(command: AdmittedCommand) -> Result<CliExecution> {
    let params = with_default_state_root(admitted_params(
        &[
            ("agent", command.option_text("agent")),
            ("historyDays", command.option_text("history-days")),
            (
                "timezoneOffsetMinutes",
                command.option_text("timezone-offset-minutes"),
            ),
            ("stateRoot", command.option_text("state-root")),
        ],
        &[(
            "timezoneTransitionsJson",
            command.option_json("timezone-transitions-json"),
        )],
        &[("forceRefresh", command.option_flag("force-refresh"))],
    ))?;
    Ok(CliExecution::Json(crate::domain::agent_usage::scan(
        &params,
    )?))
}

pub(super) fn handle_agent_usage_report(command: AdmittedCommand) -> Result<CliExecution> {
    let params = with_default_state_root(admitted_params(
        &[
            ("agent", command.option_text("agent")),
            ("limit", command.option_text("limit")),
            ("stateRoot", command.option_text("state-root")),
        ],
        &[],
        &[],
    ))?;
    Ok(CliExecution::Json(crate::domain::agent_usage::report(
        &params,
    )?))
}
