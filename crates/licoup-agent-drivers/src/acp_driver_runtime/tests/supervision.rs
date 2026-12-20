use super::*;

#[test]
fn launch_autonomy_is_not_a_reasoning_setting() {
    let cwd = absolute_test_cwd();
    let driver = AcpDriverSpec::new("test-acp", &["exec", "--output-format", "acp"])
        .with_settings_after_launch_args()
        .with_mode_argument("--auto", &["default"]);
    for effort in [None, Some("max")] {
        let mut config = ProtocolConfig::from_params(
            &json!({"permissionMode":"high","reasoningEffort":effort}),
            "prompt",
            "",
            Some(&cwd),
        )
        .unwrap();
        let launch =
            LaunchSpec::for_execution("test-agent", driver, &cwd, &mut config.settings).unwrap();
        assert_eq!(
            launch.arguments(),
            ["exec", "--output-format", "acp", "--auto", "high"]
        );
        assert_eq!(launch.reasoning_effort, None);
        assert_eq!(config.settings.reasoning_effort.as_deref(), effort);
        assert_eq!(config.settings.mode, None);
    }
}

#[test]
fn launch_binds_lineage_only_to_the_requested_child_environment() {
    use licoup_foundation::platform::paths::set_portable_data_dir_override;
    use std::ffi::OsStr;
    let cwd = absolute_test_cwd();
    let launch = LaunchSpec::new("test-agent", AcpDriverSpec::new("test-acp", &["acp"]), &cwd);
    let root = cwd.join("synthetic-root");
    let mut command = std::process::Command::new("fixture");
    command.env("PRISM_RUN_LINEAGE", "stale");
    let previous = set_portable_data_dir_override(Some(root.clone()));
    let scoped = launch.configure(
        &mut command,
        &json!({
            "agentId":"fixture","conversationId":"room:1","membershipId":"seat:1",
            "prismRunLineage":"opaque:1"
        }),
    );
    set_portable_data_dir_override(previous);
    scoped.unwrap();
    assert!(command.get_envs().any(|(key, value)| {
        key == "PRISM_RUN_LINEAGE" && value == Some(OsStr::new("opaque:1"))
    }));
    assert!(
        command
            .get_envs()
            .any(|(key, value)| key == "LICOUP_HOME" && value == Some(root.as_os_str()))
    );
    assert_eq!(command.get_args().collect::<Vec<_>>(), [OsStr::new("acp")]);
    let mut probe = std::process::Command::new("fixture");
    probe.env("PRISM_RUN_LINEAGE", "stale");
    launch.configure(&mut probe, &Value::Null).unwrap();
    assert!(
        !probe
            .get_envs()
            .any(|(key, value)| key == "PRISM_RUN_LINEAGE" && value.is_some())
    );
}

#[test]
fn launch_arguments_are_fixed_and_do_not_contain_prompt_or_path() {
    let cwd = absolute_test_cwd();
    let driver = AcpDriverSpec::new("test-acp", &["acp"]);
    let launch = LaunchSpec::new("test-agent", driver, &cwd);
    assert_eq!(launch.driver.launch_args, &["acp"]);
    assert!(!launch.driver.launch_args.contains(&"private"));
    assert!(
        !launch
            .driver
            .launch_args
            .iter()
            .any(|arg| *arg == cwd.to_string_lossy())
    );
    assert!(
        !launch
            .driver
            .launch_args
            .iter()
            .any(|arg| *arg == "native-session" || *arg == "provider/model")
    );
}

#[test]
fn launch_bound_settings_are_removed_from_acp_and_reported_as_effective() {
    let cwd = absolute_test_cwd();
    let driver = AcpDriverSpec::new("test-acp", &["acp"])
        .with_launch_settings("--model", "TEST_REASONING_EFFORT", &["low", "high", "max"])
        .with_allow_all_argument("--auto");
    let mut requested = super::super::params::RequestedSettings {
        model: Some("provider/model".into()),
        reasoning_effort: Some("max".into()),
        mode: None,
        runtime_agent: None,
        allow_all: Some(true),
        model_selected_at_launch: false,
    };
    let launch = LaunchSpec::for_execution("test-agent", driver, &cwd, &mut requested).unwrap();

    assert_eq!(
        launch.arguments(),
        vec!["--auto", "--model", "provider/model", "acp"]
    );
    assert_eq!(launch.reasoning_effort.as_deref(), Some("max"));
    assert_eq!(requested.model, None);
    assert!(requested.model_selected_at_launch);
    assert_eq!(requested.reasoning_effort, None);
    assert_eq!(requested.allow_all, None);
    let mut effective = super::super::model::EffectiveSettings::default();
    launch.apply_effective_settings(&mut effective);
    assert_eq!(effective.model.as_deref(), Some("provider/model"));
    assert_eq!(effective.reasoning_effort.as_deref(), Some("max"));
    assert_eq!(effective.allow_all, Some(true));
}

#[test]
fn launch_bound_reasoning_effort_fails_closed_outside_allowlist() {
    let cwd = absolute_test_cwd();
    let driver = AcpDriverSpec::new("test-acp", &["acp"]).with_launch_settings(
        "--model",
        "TEST_REASONING_EFFORT",
        &["low", "high", "max"],
    );
    let mut requested = super::super::params::RequestedSettings {
        model: None,
        reasoning_effort: Some("ultra".into()),
        mode: None,
        runtime_agent: None,
        allow_all: None,
        model_selected_at_launch: false,
    };
    let failure = LaunchSpec::for_execution("test-agent", driver, &cwd, &mut requested)
        .expect_err("unsupported effort must fail closed");
    assert_eq!(failure.code, "acp_setting_unsupported");
}
