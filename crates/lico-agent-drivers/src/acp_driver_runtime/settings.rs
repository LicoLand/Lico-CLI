use super::errors::ProtocolFailure;
use super::model::EffectiveSettings;
use super::params::{ProtocolConfig, RequestedSettings};
use serde_json::{Value, json};
use std::collections::VecDeque;

#[derive(Clone, Debug)]
pub enum ConfigValue {
    Select(String),
    Boolean(bool),
}

#[derive(Clone, Debug)]
pub struct ConfigChange {
    pub id: String,
    pub value: ConfigValue,
}

/// One requested session setting in the fixed evaluation order. A
/// `session/set_config_option` response may replace the option set the agent
/// advertises (a model switch can change the valid reasoning efforts), so
/// each stage is planned against the options the agent reports *now*, never
/// against the session-open snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RequestedSetting {
    /// An explicit model id, or `None` to prefer the session-advertised
    /// router default when the agent offers one.
    Model(Option<String>),
    ReasoningEffort(String),
    Mode(String),
    RuntimeAgent(String),
    AllowAll(bool),
}

/// The requested settings in deterministic stage order: model first, so a
/// model switch's updated option set is in hand before later stages plan.
pub fn requested_setting_stages(settings: &RequestedSettings) -> VecDeque<RequestedSetting> {
    let mut stages = VecDeque::new();
    // A model the launch already selected (`--model <id>`) is not a session
    // config concern: replanning it there would re-open the model option and
    // hand the reasoning stage the router entry's effort set instead of the
    // launched model's.
    if !settings.model_selected_at_launch {
        stages.push_back(RequestedSetting::Model(settings.model.clone()));
    }
    if let Some(reasoning) = settings.reasoning_effort.as_deref() {
        stages.push_back(RequestedSetting::ReasoningEffort(reasoning.to_string()));
    }
    if let Some(mode) = settings.mode.as_deref() {
        stages.push_back(RequestedSetting::Mode(mode.to_string()));
    }
    if let Some(runtime_agent) = settings.runtime_agent.as_deref() {
        stages.push_back(RequestedSetting::RuntimeAgent(runtime_agent.to_string()));
    }
    if let Some(allow_all) = settings.allow_all {
        stages.push_back(RequestedSetting::AllowAll(allow_all));
    }
    stages
}

/// Plan one stage against the current option set. `Ok(None)` means the agent
/// already reports the requested value and no request is needed; `Ok(Some)`
/// carries the `session/set_config_option` change to send; `Err` fails the
/// turn closed when the current options do not offer the requested value.
pub fn plan_setting(
    stage: &RequestedSetting,
    options: &[Value],
    session_id: Option<&str>,
) -> Result<Option<ConfigChange>, ProtocolFailure> {
    match stage {
        RequestedSetting::Model(Some(model)) => plan_select(options, "model", model, session_id),
        RequestedSetting::Model(None) => {
            // No explicit model: prefer the session-advertised routing entry
            // ("auto") over the agent's persisted current value. Real Copilot
            // advertises currentModelId gpt-5-mini while the account backend
            // rejects it (CAPIError 400); "auto" is the vendor's own
            // supported-model routing and is only engaged when the agent
            // advertises it. Agents without an "auto" value keep their own
            // session default untouched.
            Ok(
                advertised_router_default(options).map(|router| ConfigChange {
                    id: "model".to_string(),
                    value: ConfigValue::Select(router),
                }),
            )
        }
        RequestedSetting::ReasoningEffort(requested) => {
            let id = reasoning_option_id(options).unwrap_or("variant");
            plan_select(options, id, requested, session_id)
        }
        RequestedSetting::Mode(mode) => plan_select(options, "mode", mode, session_id),
        RequestedSetting::RuntimeAgent(agent) => plan_select(options, "agent", agent, session_id),
        RequestedSetting::AllowAll(allow_all) => {
            plan_boolean(options, "allow_all", *allow_all, session_id)
        }
    }
}

pub fn config_request(request_id: i64, session_id: Option<&str>, change: &ConfigChange) -> Value {
    let params = match &change.value {
        ConfigValue::Select(value) => json!({
            "sessionId": session_id,
            "configId": change.id,
            "value": value
        }),
        ConfigValue::Boolean(value) => json!({
            "sessionId": session_id,
            "configId": change.id,
            "type": "boolean",
            "value": value
        }),
    };
    json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "session/set_config_option",
        "params": params
    })
}

pub fn effective_settings(
    config: &ProtocolConfig,
    options: &[Value],
    modes: Option<&Value>,
) -> EffectiveSettings {
    EffectiveSettings {
        cwd: Some(config.cwd.clone()),
        model: current_select(options, "model"),
        reasoning_effort: reasoning_option_id(options).and_then(|id| current_select(options, id)),
        mode: current_select(options, "mode").or_else(|| {
            modes
                .and_then(|value| value.get("currentModeId"))
                .and_then(Value::as_str)
                .map(str::to_string)
        }),
        runtime_agent: current_select(options, "agent"),
        allow_all: current_boolean(options, "allow_all"),
        sandbox: None,
        approval_policy: current_boolean(options, "allow_all").map(Value::Bool),
    }
}

fn plan_select(
    options: &[Value],
    id: &str,
    requested: &str,
    session_id: Option<&str>,
) -> Result<Option<ConfigChange>, ProtocolFailure> {
    let Some(option) = option(options, id) else {
        return Err(unsupported_setting_failure(session_id));
    };
    if option.get("type").and_then(Value::as_str) != Some("select")
        || !select_value_supported(option, requested)
    {
        return Err(unsupported_setting_failure(session_id));
    }
    if option.get("currentValue").and_then(Value::as_str) != Some(requested) {
        return Ok(Some(ConfigChange {
            id: id.to_string(),
            value: ConfigValue::Select(requested.to_string()),
        }));
    }
    Ok(None)
}

fn plan_boolean(
    options: &[Value],
    id: &str,
    requested: bool,
    session_id: Option<&str>,
) -> Result<Option<ConfigChange>, ProtocolFailure> {
    let Some(option) = option(options, id) else {
        return Err(unsupported_setting_failure(session_id));
    };
    if option.get("type").and_then(Value::as_str) != Some("boolean") {
        return Err(unsupported_setting_failure(session_id));
    }
    if option.get("currentValue").and_then(Value::as_bool) != Some(requested) {
        return Ok(Some(ConfigChange {
            id: id.to_string(),
            value: ConfigValue::Boolean(requested),
        }));
    }
    Ok(None)
}

fn option<'a>(options: &'a [Value], id: &str) -> Option<&'a Value> {
    options
        .iter()
        .find(|value| value.get("id").and_then(Value::as_str) == Some(id))
}

/// Some agents (Devin) advertise reasoning effort as a `thought_level` select
/// instead of `reasoning_effort` or `variant`. Agents that use another id for
/// the same control still tag it with the `thought_level` category.
fn reasoning_option_id(options: &[Value]) -> Option<&str> {
    for id in ["reasoning_effort", "variant", "thought_level"] {
        if option(options, id).is_some() {
            return Some(id);
        }
    }
    options
        .iter()
        .find(|value| value.get("category").and_then(Value::as_str) == Some("thought_level"))
        .and_then(|value| value.get("id").and_then(Value::as_str))
}

/// The session-advertised model routing value ("auto"), present only when the
/// agent offers it and the session is not already routed through it.
fn advertised_router_default(options: &[Value]) -> Option<String> {
    const ROUTER_VALUE: &str = "auto";
    let model_option = option(options, "model")?;
    if model_option.get("type").and_then(Value::as_str) != Some("select")
        || !select_value_supported(model_option, ROUTER_VALUE)
    {
        return None;
    }
    if model_option.get("currentValue").and_then(Value::as_str) == Some(ROUTER_VALUE) {
        return None;
    }
    Some(ROUTER_VALUE.to_string())
}

fn unsupported_setting_failure(session_id: Option<&str>) -> ProtocolFailure {
    ProtocolFailure::new(
        "acp_setting_unsupported",
        "The ACP agent cannot preserve one of the requested native session settings.",
        "session/configure",
    )
    .with_session(session_id)
}

pub fn select_value_supported(option: &Value, requested: &str) -> bool {
    fn contains(options: &[Value], requested: &str) -> bool {
        options.iter().any(|item| {
            item.get("value").and_then(Value::as_str) == Some(requested)
                || item
                    .get("options")
                    .and_then(Value::as_array)
                    .is_some_and(|nested| contains(nested, requested))
        })
    }
    option
        .get("options")
        .and_then(Value::as_array)
        .is_some_and(|options| contains(options, requested))
}

pub fn setting_applied(options: &[Value], change: &ConfigChange) -> bool {
    options
        .iter()
        .find(|option| option.get("id").and_then(Value::as_str) == Some(change.id.as_str()))
        .is_some_and(|option| match &change.value {
            ConfigValue::Select(value) => {
                option.get("currentValue").and_then(Value::as_str) == Some(value.as_str())
            }
            ConfigValue::Boolean(value) => {
                option.get("currentValue").and_then(Value::as_bool) == Some(*value)
            }
        })
}

pub fn current_select(options: &[Value], id: &str) -> Option<String> {
    options
        .iter()
        .find(|option| option.get("id").and_then(Value::as_str) == Some(id))
        .and_then(|option| option.get("currentValue"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

pub fn current_boolean(options: &[Value], id: &str) -> Option<bool> {
    options
        .iter()
        .find(|option| option.get("id").and_then(Value::as_str) == Some(id))
        .and_then(|option| option.get("currentValue"))
        .and_then(Value::as_bool)
}
