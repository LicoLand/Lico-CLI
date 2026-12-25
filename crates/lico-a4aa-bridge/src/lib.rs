//! LicoUp's target lookup and trusted local launch policy for `a4aa`.
//!
//! The upstream registry owns cards, launch specs and mechanism dialects;
//! the upstream core owns lane execution, supervision and catalog probes.

pub use a4aa::{
    AgentCard, AgentSpec, Dialect, InstructionChannel, LaneSpec, ModelCatalog, ModelProbe,
};
pub use a4aa::{
    AgentEvent, CliTurn, CliTurnOutcome, Direction, Observer, SharedObserver, StreamMode,
};
pub use a4aa::{PermissionOps, PermissionRequest, ReviewCapability, ReviewOps};
pub use a4aa::{card, dialect, discovery, hostenv, protocol_selector, runtime, transport};

pub mod prism_artifacts;
pub mod prism_hooks;
pub mod profile_custody;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorError {
    Unavailable,
    ScopeDenied,
    RevisionMismatch,
    Budget,
    CleanupPending,
}

use a4aa::EnvPolicy;
use std::{path::Path, time::Duration};

type UpstreamAdapter = (&'static AgentCard, AgentSpec, &'static Dialect);

fn upstream(agent_id: &str) -> Option<UpstreamAdapter> {
    if matches!(agent_id, "kiro" | "cursor" | "cursor-agent") {
        return None;
    }
    a4aa_dialects::by_id_or_alias(agent_id)
}

/// The target's published agent card, when an upstream dialect declares one.
pub fn card_for(agent_id: &str) -> Option<&'static AgentCard> {
    upstream(agent_id).map(|(card, _, _)| card)
}

/// The card's declared launch spec, with its sanitized environment.
pub fn spec_for(agent_id: &str) -> Option<AgentSpec> {
    upstream(agent_id).map(|(_, spec, _)| spec)
}

/// The card's mechanism dialect.
pub fn dialect_for(agent_id: &str) -> Option<&'static Dialect> {
    upstream(agent_id).map(|(_, _, dialect)| dialect)
}

/// The shared ACP permission operator over raw JSON-RPC frames.
pub fn permission_ops() -> &'static dyn PermissionOps {
    a4aa::permission::operator()
}

/// The published agent card as the restricted fresh, tool-disabled review
/// operator, when the target has a card.
pub fn review_ops_for(agent_id: &str) -> Option<&'static dyn ReviewOps> {
    card_for(agent_id).map(|card| card as &'static dyn ReviewOps)
}

fn host_env() -> EnvPolicy {
    EnvPolicy::InheritAll {
        set: Default::default(),
    }
}

/// Explicitly grant host-environment fidelity to a trusted local agent.
pub fn spec_inheriting_host_env(agent_id: &str) -> Option<AgentSpec> {
    let mut spec = spec_for(agent_id)?;
    spec.command.env = host_env();
    Some(spec)
}

/// Run a trusted local registration. Calling this entry grants the
/// historical host environment to an otherwise unconfigured turn. Explicit
/// overrides and non-default policies pass through unchanged.
///
/// Use [`run_cli_turn_with_policy`] instead when the upstream sanitized
/// default is required (for example, when accepting a caller's policy).
pub fn run_cli_turn(
    mut turn: CliTurn,
    emit: impl FnMut(&AgentEvent) + Send,
) -> Result<CliTurnOutcome, a4aa::AdapterError> {
    if turn.env == EnvPolicy::default() {
        turn.env = host_env();
    }
    a4aa::run_cli_turn(turn, emit)
}

/// Execute with exactly the environment policy supplied by the caller.
pub use a4aa::run_cli_turn as run_cli_turn_with_policy;

fn declared_model_route(card: &AgentCard) -> ModelCatalog {
    match card.id {
        // LicoUp reads establishment state on these ACP lanes. The cards
        // declare `devin models` for Devin and no live route for Factory.
        "devin" | "factory" => ModelCatalog::RpcMethod("session/new"),
        _ => card.features.models,
    }
}

/// Execute the route from a blocking caller. An incomplete upstream probe
/// yields `Absent`, never a partial catalog. A current-thread runtime is a
/// caller error even when the target has no catalog.
pub fn probe_model_catalog(
    agent_id: &str,
    binary: &Path,
    timeout: Duration,
) -> Result<ModelProbe, &'static str> {
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|handle| handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread)
    {
        return Err("probe-requires-blocking-context");
    }
    let Some((card, mut spec, _)) = upstream(agent_id) else {
        return Ok(ModelProbe::Absent);
    };
    let route = declared_model_route(card);
    if matches!(route, ModelCatalog::RpcMethod("session/new"))
        && !matches!(spec.lane, LaneSpec::Acp { .. })
        && let Some(acp_spec) = card
            .specs()
            .into_iter()
            .find(|candidate| matches!(candidate.lane, LaneSpec::Acp { .. }))
    {
        spec = acp_spec;
    }
    let cwd = match route {
        ModelCatalog::None => return Ok(ModelProbe::Absent),
        ModelCatalog::CliArgs(_) => ".".into(),
        ModelCatalog::RpcMethod(_) => {
            let workdir = std::env::temp_dir().join("licoup-agent-probe");
            std::fs::create_dir_all(&workdir).map_err(|_| "spawn-failed")?;
            workdir
        }
    };
    spec.command.program = binary.to_string_lossy().into_owned();
    Ok(a4aa::probe_model_catalog_blocking(
        spec, &route, &cwd, timeout,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_declared_target_resolves_a_card_spec_and_dialect() {
        for (agent_id, card_id) in [
            ("antigravity", "antigravity"),
            ("claude-code", "claude"),
            ("codex", "codex"),
            ("command-code", "commandcode"),
            ("copilot", "copilot"),
            ("deepseek-harness", "dsh"),
            ("devin", "devin"),
            ("factory", "factory"),
            ("grok", "grok"),
            ("hermes", "hermes"),
            ("kilo-code", "kilocode"),
            ("kimi-code", "kimicode"),
            ("openclaw", "openclaw"),
            ("opencode", "opencode"),
            ("pi", "pi"),
        ] {
            let card = card_for(agent_id).unwrap();
            assert_eq!(card.id, card_id);
            assert_eq!(spec_for(agent_id).unwrap(), card.spec());
            assert!(std::ptr::eq(dialect_for(agent_id).unwrap(), card.dialect));
            assert_eq!(
                spec_inheriting_host_env(agent_id).unwrap(),
                card.spec_inheriting_host_env()
            );
        }
    }

    #[test]
    fn targets_without_upstream_cards_stay_absent() {
        for agent_id in [
            "code",
            "lico-agent",
            "workbuddy",
            "unknown",
            "kiro",
            "cursor",
            "cursor-agent",
        ] {
            assert!(card_for(agent_id).is_none());
            assert!(spec_for(agent_id).is_none());
            assert!(dialect_for(agent_id).is_none());
            assert!(spec_inheriting_host_env(agent_id).is_none());
        }
    }

    #[test]
    fn devin_and_factory_declare_the_session_catalog_route() {
        for agent_id in ["devin", "factory"] {
            assert_eq!(
                declared_model_route(card_for(agent_id).unwrap()),
                ModelCatalog::RpcMethod("session/new")
            );
        }
    }

    #[test]
    fn unmapped_agents_have_no_declared_catalog() {
        assert_eq!(
            card_for("code").map_or(ModelCatalog::None, declared_model_route),
            ModelCatalog::None
        );
        assert_eq!(
            probe_model_catalog("code", Path::new("unused"), Duration::ZERO),
            Ok(ModelProbe::Absent)
        );
    }

    #[test]
    fn open_claw_alias_shares_the_card() {
        assert!(std::ptr::eq(
            card_for("openclaw").unwrap(),
            card_for("open-claw").unwrap()
        ));
    }

    #[test]
    fn blocking_probe_rejects_current_thread_runtime_even_for_an_absent_route() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let _guard = rt.enter();
        assert_eq!(
            probe_model_catalog("code", Path::new("unused"), Duration::ZERO),
            Err("probe-requires-blocking-context")
        );
    }

    #[cfg(unix)]
    #[test]
    fn trusted_local_turn_and_catalog_probe_use_the_selected_launch_policy() {
        // Isolate the ambient marker and never execute a developer login shell.
        const MARKER: &str = "LICOUP_TEST_TURN_MARKER";
        if std::env::var_os(MARKER).as_deref() != Some("bridge-fixture".as_ref()) {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::trusted_local_turn_and_catalog_probe_use_the_selected_launch_policy",
                ])
                .env_clear()
                .envs(std::env::var_os("LICOUP_HOME").map(|home| ("LICOUP_HOME", home)))
                .env(MARKER, "bridge-fixture")
                .env("SHELL", "/nonexistent-licoup-test-shell")
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap();
            let report = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && report.contains("1 passed"),
                "{report}"
            );
            return;
        }
        let turn = || CliTurn {
            program: "/bin/sh".into(),
            args: ["-c", "printf '%s' \"${LICOUP_TEST_TURN_MARKER-unset}\""]
                .map(String::from)
                .into(),
            ..Default::default()
        };
        let mut streamed = String::new();
        let outcome = run_cli_turn(turn(), |event| {
            if let AgentEvent::MessageChunk { text } = event {
                streamed.push_str(text);
            }
        })
        .unwrap();
        assert_eq!(outcome.text, "bridge-fixture");
        assert_eq!(streamed, outcome.text);
        assert_eq!(
            run_cli_turn_with_policy(turn(), |_| {}).unwrap().text,
            "unset"
        );

        let budget = Duration::from_secs(10);
        use std::os::unix::fs::PermissionsExt;
        let fixture = tempfile::tempdir().unwrap();
        let probe = fixture.path().join("models");
        std::fs::write(
            &probe,
            "#!/bin/sh\nprintf '%s' \"${LICOUP_TEST_TURN_MARKER-unset}\"",
        )
        .unwrap();
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            probe_model_catalog("open-claw", &probe, budget),
            Ok(ModelProbe::Output("unset".into()))
        );
        assert_eq!(
            probe_model_catalog("open-claw", Path::new("/bin/echo"), budget),
            Ok(ModelProbe::Output("models\n".into()))
        );
        assert_eq!(
            probe_model_catalog("open-claw", Path::new("/usr/bin/false"), budget),
            Ok(ModelProbe::Absent)
        );
    }

    #[test]
    fn devin_spec_materializes_the_acp_launch() {
        let spec = spec_for("devin").unwrap();
        assert_eq!(spec.command.program, "devin");
        assert_eq!(spec.command.args, vec!["acp".to_string()]);
    }
}

#[cfg(test)]
mod live_probe {
    use super::*;
    use serde_json::Value;
    use std::time::Duration;

    /// Live smoke: the installed `devin` binary's card-declared route.
    /// Run: LICOUP_DEVIN_BINARY=devin cargo test -p licoup-a4aa-bridge live_devin -- --ignored
    #[test]
    #[ignore]
    fn live_devin_session_catalog() {
        let binary = std::env::var_os("LICOUP_DEVIN_BINARY")
            .expect("set LICOUP_DEVIN_BINARY to the Devin executable");
        let probe = probe_model_catalog("devin", Path::new(&binary), Duration::from_secs(30));
        let Ok(ModelProbe::Session(state)) = probe else {
            panic!("devin probe did not establish a session");
        };
        // The catalog rides either `models.availableModels` or the generic
        // `configOptions` model selector — devin answers the latter.
        let cataloged = state
            .pointer("/models/availableModels")
            .and_then(Value::as_array)
            .is_some_and(|models| !models.is_empty())
            || state
                .get("configOptions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|option| option.get("category").and_then(Value::as_str) == Some("model"))
                .filter_map(|option| option.get("options").and_then(Value::as_array))
                .any(|options| !options.is_empty());
        assert!(cataloged, "devin session reported no model catalog");
    }
}
