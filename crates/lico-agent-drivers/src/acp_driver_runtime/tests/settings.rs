use super::super::settings::effective_settings;
use super::*;

fn devin_thought_level_options(current_value: &str) -> Value {
    json!([
        {
            "id": "model",
            "name": "Model",
            "category": "model",
            "type": "select",
            "currentValue": "swe-2-1-medium",
            "options": [
                {"value": "swe-2-1-medium", "name": "SWE-2.1 Medium"}
            ]
        },
        {
            "id": "thought_level",
            "name": "Thinking",
            "category": "thought_level",
            "type": "select",
            "currentValue": current_value,
            "options": [
                {"value": "low", "name": "Low"},
                {"value": "medium", "name": "Medium"},
                {"value": "high", "name": "High"},
                {"value": "xhigh", "name": "Extra High"},
                {"value": "max", "name": "Max"}
            ]
        }
    ])
}

#[test]
fn setting_application_requires_the_requested_value() {
    let change = ConfigChange {
        id: "model".to_string(),
        value: ConfigValue::Select("provider/model".to_string()),
    };
    assert!(setting_applied(
        &[json!({
            "id": "model",
            "currentValue": "provider/model"
        })],
        &change
    ));
    assert!(!setting_applied(
        &[json!({
            "id": "model",
            "currentValue": "different"
        })],
        &change
    ));
}

#[test]
fn unsupported_requested_setting_fails_before_prompt_dispatch() {
    let config = ProtocolConfig::from_params(
        &json!({"model": "provider/model"}),
        "prompt",
        "native",
        Some(absolute_test_cwd().as_path()),
    )
    .unwrap();
    let failure = plan_stages(&config.settings, &[], Some("native")).unwrap_err();
    assert_eq!(failure.code, "acp_setting_unsupported");
    assert_eq!(failure.session_id.as_deref(), Some("native"));
}

#[test]
fn unset_model_prefers_the_advertised_router_default_over_a_stale_current_value() {
    // Real Copilot 1.0.46: currentValue gpt-5-mini is advertised as current
    // while the account backend rejects it; "auto" is the advertised routing
    // entry that resolves to a supported model.
    let options = json!([{
        "id": "model", "name": "Model", "type": "select",
        "currentValue": "gpt-5-mini",
        "options": [
            {"value": "auto", "name": "Auto"},
            {"value": "gpt-5-mini", "name": "GPT-5 mini"},
            {"value": "gpt-4.1", "name": "GPT-4.1"}
        ]
    }]);
    let config = ProtocolConfig::from_params(
        &json!({}),
        "prompt",
        "native",
        Some(absolute_test_cwd().as_path()),
    )
    .unwrap();
    let changes = plan_stages(
        &config.settings,
        options.as_array().unwrap(),
        Some("native"),
    )
    .unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].id, "model");
    assert!(matches!(
        &changes[0].value,
        ConfigValue::Select(value) if value == "auto"
    ));
}

#[test]
fn unset_model_keeps_the_agent_default_when_no_router_value_is_advertised() {
    for options in [
        json!([{
            "id": "model", "name": "Model", "type": "select",
            "currentValue": "provider/default",
            "options": [{"value": "provider/default", "name": "Default"}]
        }]),
        json!([{
            "id": "model", "name": "Model", "type": "select",
            "currentValue": "auto",
            "options": [{"value": "auto", "name": "Auto"}]
        }]),
        json!([]),
    ] {
        let config = ProtocolConfig::from_params(
            &json!({}),
            "prompt",
            "native",
            Some(absolute_test_cwd().as_path()),
        )
        .unwrap();
        let changes = plan_stages(
            &config.settings,
            options.as_array().unwrap(),
            Some("native"),
        )
        .unwrap();
        assert!(
            changes.is_empty(),
            "no router default must leave the session model untouched: {options}"
        );
    }
}

#[test]
fn explicit_model_selection_wins_over_the_router_default() {
    let options = json!([{
        "id": "model", "name": "Model", "type": "select",
        "currentValue": "gpt-5-mini",
        "options": [
            {"value": "auto", "name": "Auto"},
            {"value": "gpt-4.1", "name": "GPT-4.1"}
        ]
    }]);
    let config = ProtocolConfig::from_params(
        &json!({"model": "gpt-4.1"}),
        "prompt",
        "native",
        Some(absolute_test_cwd().as_path()),
    )
    .unwrap();
    let changes = plan_stages(
        &config.settings,
        options.as_array().unwrap(),
        Some("native"),
    )
    .unwrap();
    assert_eq!(changes.len(), 1);
    assert!(matches!(
        &changes[0].value,
        ConfigValue::Select(value) if value == "gpt-4.1"
    ));
}

#[test]
fn thought_level_emits_config_change_and_projects_into_effective_settings() {
    let mut config = ProtocolConfig::from_params(
        &json!({"model": "swe-2-1", "reasoningEffort": "high"}),
        "prompt",
        "native",
        Some(absolute_test_cwd().as_path()),
    )
    .unwrap();
    // Devin's launch spec consumes the grouped model id onto `--model swe-2-1`,
    // leaving only the reasoning effort for ACP session configuration.
    config.settings.model = None;
    let options = devin_thought_level_options("medium");
    let changes = plan_stages(
        &config.settings,
        options.as_array().unwrap(),
        Some("native"),
    )
    .unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].id, "thought_level");
    assert!(matches!(
        &changes[0].value,
        ConfigValue::Select(value) if value == "high"
    ));

    let applied = devin_thought_level_options("high");
    let effective = effective_settings(&config, applied.as_array().unwrap(), None);
    assert_eq!(effective.reasoning_effort.as_deref(), Some("high"));
}

#[test]
fn thought_level_already_at_requested_effort_emits_no_changes() {
    let mut config = ProtocolConfig::from_params(
        &json!({"model": "swe-2-1-high", "reasoningEffort": "high"}),
        "prompt",
        "native",
        Some(absolute_test_cwd().as_path()),
    )
    .unwrap();
    config.settings.model = None;
    let options = devin_thought_level_options("high");
    let changes = plan_stages(
        &config.settings,
        options.as_array().unwrap(),
        Some("native"),
    )
    .unwrap();
    assert!(
        changes.is_empty(),
        "already-applied effort must not emit redundant RPCs"
    );
    let effective = effective_settings(&config, options.as_array().unwrap(), None);
    assert_eq!(effective.reasoning_effort.as_deref(), Some("high"));
}

#[test]
fn unsupported_thought_level_effort_fails_closed() {
    let mut config = ProtocolConfig::from_params(
        &json!({"model": "swe-2-1", "reasoningEffort": "ultra"}),
        "prompt",
        "native",
        Some(absolute_test_cwd().as_path()),
    )
    .unwrap();
    config.settings.model = None;
    let options = devin_thought_level_options("medium");
    let failure = plan_stages(
        &config.settings,
        options.as_array().unwrap(),
        Some("native"),
    )
    .unwrap_err();
    assert_eq!(failure.code, "acp_setting_unsupported");
    assert_eq!(failure.session_id.as_deref(), Some("native"));
}

#[test]
fn protocol_config_accepts_thought_level_param_aliases() {
    for params in [
        json!({"thoughtLevel": "high"}),
        json!({"thought_level": "high"}),
    ] {
        let config = ProtocolConfig::from_params(
            &params,
            "prompt",
            "native",
            Some(absolute_test_cwd().as_path()),
        )
        .unwrap();
        assert_eq!(config.settings.reasoning_effort.as_deref(), Some("high"));
    }
}

#[test]
fn reasoning_option_resolves_by_thought_level_category() {
    let config = ProtocolConfig::from_params(
        &json!({"reasoningEffort": "high"}),
        "prompt",
        "native",
        Some(absolute_test_cwd().as_path()),
    )
    .unwrap();
    let options = json!([{
        "id": "thinking_mode",
        "name": "Thinking",
        "category": "thought_level",
        "type": "select",
        "currentValue": "low",
        "options": [
            {"value": "low", "name": "Low"},
            {"value": "high", "name": "High"}
        ]
    }]);
    let changes = plan_stages(
        &config.settings,
        options.as_array().unwrap(),
        Some("native"),
    )
    .unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].id, "thinking_mode");
    assert!(matches!(
        &changes[0].value,
        ConfigValue::Select(value) if value == "high"
    ));
    let effective = effective_settings(&config, options.as_array().unwrap(), None);
    assert_eq!(effective.reasoning_effort.as_deref(), Some("low"));
}
