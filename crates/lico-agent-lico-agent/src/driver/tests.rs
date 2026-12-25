use super::execute;
use lico_foundation::platform::paths::{set_portable_data_dir_override, user_home_from_env};
use serde_json::json;
use std::fs;
use std::path::PathBuf;

#[test]
fn private_instructions_fail_before_process_launch() {
    let result = execute(
        "definitely-not-a-real-lico-agent",
        &json!({"model":"test","privateInstructions":"private sentinel"}),
        "exact user prompt",
        "",
        Some(std::env::temp_dir().as_path()),
        1_000,
        None,
        1_024,
    );
    assert_eq!(
        result.error.as_ref().map(|error| error.code),
        Some("lico_agent_private_instructions_unsupported")
    );
}

#[test]
fn unsafe_stale_and_client_owned_workspaces_fail_before_process_launch() {
    let root = std::env::temp_dir().join(format!("lico-workspace-{}", uuid::Uuid::new_v4()));
    let portable = root.join("portable");
    let fallback = portable.join("agent-workspace");
    let fallback_child = fallback.join("nested-project");
    fs::create_dir_all(&fallback_child).unwrap();
    let previous = set_portable_data_dir_override(Some(portable));
    let mut cases = vec![
        PathBuf::from("relative/project"),
        root.join("absent-project"),
        fallback,
        fallback_child,
        PathBuf::from(std::path::MAIN_SEPARATOR.to_string()),
    ];
    if let Some(home) = user_home_from_env() {
        cases.push(home.join("Documents"));
        cases.push(home);
    }
    for workspace in cases {
        let result = execute(
            "definitely-not-a-real-lico-agent",
            &json!({"model":"test"}),
            "prompt",
            "",
            Some(&workspace),
            0,
            None,
            1_024,
        );
        assert_eq!(
            result.error.as_ref().map(|error| error.code),
            Some("lico_agent_workspace_rejected")
        );
    }
    set_portable_data_dir_override(previous);
    fs::remove_dir_all(root).unwrap();
}

/// Plan mode without a host that can sandbox is not a Lico Agent turn: the
/// package refuses rather than spawning the program unsandboxed.
#[test]
fn plan_mode_without_a_sandbox_host_fails_closed() {
    use super::sandbox::{PlanSandboxFailure, plan_command};
    let root = std::env::temp_dir().join(format!("lico-plan-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let plan = root.join("active-plan.md");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    // No sandbox port is installed in this package's own test binary, so the
    // question cannot be asked and the answer is the refusal.
    assert_eq!(
        plan_command(&workspace, &plan, &workspace, 15_722, &[]).unwrap_err(),
        PlanSandboxFailure::Unavailable
    );
    let _ = fs::remove_dir_all(root);
}
