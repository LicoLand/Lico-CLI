//! Host bridge for OpenCode CLI JSON, backed by `a4aa_opencode::cli_json`.

use a4aa_opencode::cli_json::{
    CliJsonTurn, build_run_args, capability_probe_document, is_automatic_permission,
};
use lico_foundation::platform::process_supervisor::{
    SupervisedChild, configure_untrusted_agent_command, run_bounded_untrusted_agent_output,
};
use lico_foundation::platform::turn_event_emit::emit_agent_message_chunk;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::platform::vendor_runtime::serve_openagent::opencode as opencode_serve;
use lico_agent_drivers::acp_driver_runtime::timestamp;
use lico_agent_drivers::runtime_adapters::adapter::RuntimeAdapter;
use lico_agent_drivers::runtime_adapters::model::NormalizedExecution;
use lico_agent_drivers::runtime_adapters::normalization::normalize_acp;
use lico_agent_drivers::runtime_adapters::port::{
    AcpCapabilityFacts, AgentRun, DrivenRun, DriverEffectiveSettings, DriverFailureFacts,
};
use serde_json::Value;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CliJsonConfig {
    supported_major: u64,
    protocol_version: u64,
}

static CLI_JSON: std::sync::LazyLock<CliJsonConfig> = std::sync::LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../resources/opencode-cli-json.json"))
        .expect("valid OpenCode CLI JSON configuration")
});

#[derive(PartialEq, Eq)]
struct BinaryStamp {
    modified: std::time::SystemTime,
    size: u64,
}

fn identity(path: &Path) -> Option<(std::path::PathBuf, BinaryStamp)> {
    // Bare commands are resolved by the child environment, not this process.
    if !path.is_absolute() {
        return None;
    }
    let path = path.canonicalize().ok()?;
    let file = path.metadata().ok()?;
    Some((
        path,
        BinaryStamp {
            modified: file.modified().ok()?,
            size: file.len(),
        },
    ))
}

pub(super) fn supports_cli_json(executable: &str) -> Option<bool> {
    detect(Path::new(executable), Duration::from_secs(5))
}

fn detect(executable: &Path, timeout: Duration) -> Option<bool> {
    type CapabilityCache = HashMap<std::path::PathBuf, (BinaryStamp, bool)>;
    static CACHE: OnceLock<Mutex<CapabilityCache>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let before = identity(executable);
    if let Some((path, stamp)) = &before
        && let Ok(guard) = cache.lock()
        && let Some((saved, detected)) = guard.get(path)
        && saved == stamp
    {
        return Some(*detected);
    }
    let output = run_bounded_untrusted_agent_output(
        Command::new(executable).arg("--version"),
        timeout,
        4096,
    )
    .ok()?;
    if output.timed_out || output.truncated || !output.status?.success() {
        return None;
    }
    let text = std::str::from_utf8(&output.stdout).ok()?.trim();
    let version = text.strip_prefix("opencode ").unwrap_or(text);
    let parsed = semver::Version::parse(version.strip_prefix('v').unwrap_or(version)).ok()?;
    let detected = parsed.major == CLI_JSON.supported_major;
    if before.is_some() && identity(executable) != before {
        return None;
    }
    if let Some((path, stamp)) = before
        && let Ok(mut guard) = cache.lock()
    {
        guard.insert(path, (stamp, detected));
    }
    Some(detected)
}

pub(super) fn probe() -> Value {
    capability_probe_document()
}

#[cfg(feature = "test-support")]
pub fn automatic_for_test(params: &Value) -> bool {
    automatic(params)
}

#[cfg(feature = "test-support")]
pub fn failed_for_test(
    code: &'static str,
    fallback_message: &str,
    stage: &'static str,
    status_code: Option<i32>,
    frames: &[Value],
) -> NormalizedExecution {
    let mut turn = CliJsonTurn::default();
    for frame in frames {
        turn.consume(frame);
    }
    failed(
        code,
        fallback_message,
        stage,
        timestamp(),
        status_code,
        turn,
    )
}

fn automatic(params: &Value) -> bool {
    is_automatic_permission(
        params["allowAll"] == true,
        params["permissionMode"].as_str(),
    )
}

pub(super) fn execute(run: &AgentRun<'_>) -> NormalizedExecution {
    let started_at = timestamp();
    let model = run
        .params
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let private_instructions = run
        .params
        .get("privateInstructions")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let composed_prompt = match private_instructions {
        Some(extra) => format!("{extra}\n\n{}", run.prompt),
        None => run.prompt.to_owned(),
    };

    let mut cmd = Command::new(run.executable);
    configure_untrusted_agent_command(&mut cmd);
    let allow_all = automatic(run.params);
    let prior_sid = run.session_id.trim();
    cmd.args(build_run_args(
        allow_all,
        model.as_deref(),
        (!prior_sid.is_empty()).then_some(prior_sid),
    ));
    if let Some(cwd) = run.cwd {
        cmd.current_dir(cwd).env("PWD", cwd);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let Ok(mut child) = SupervisedChild::spawn(&mut cmd) else {
        return failed(
            "opencode_cli_json_spawn_failed",
            "OpenCode could not be started.",
            "turn/spawn",
            started_at,
            None,
            CliJsonTurn::default(),
        );
    };
    let deadline =
        (run.timeout_ms != 0).then(|| Instant::now() + Duration::from_millis(run.timeout_ms));
    let mut stdin = child.stdin().expect("piped stdin");
    let stdout = child.stdout().expect("piped stdout");
    let writer = thread::spawn(move || stdin.write_all(composed_prompt.as_bytes()));
    let (tx, rx) = mpsc::sync_channel(16);
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut turn = CliJsonTurn::new(prior_sid);
    let mut timed_out = false;
    loop {
        let next = match deadline {
            Some(end) => match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(line) => Some(line),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    timed_out = true;
                    break;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => None,
            },
            None => rx.recv().ok(),
        };
        let Some(line) = next else { break };
        let Ok(line) = line else {
            turn.failed = true;
            break;
        };
        if let Ok(frame) = serde_json::from_str::<Value>(&line) {
            if let Some(chunk) = turn.consume(&frame) {
                emit_agent_message_chunk(&turn.session, "", chunk);
            }
            if turn.done || turn.failed {
                break;
            }
        }
    }
    drop(rx);
    let status = if timed_out || turn.failed {
        child.terminate_tree()
    } else if turn.done {
        child.finish_or_terminate_tree(Duration::from_millis(100))
    } else {
        timed_out = matches!(child.wait_for_natural_exit(deadline), Ok(false));
        child.terminate_tree()
    };
    let _ = reader.join();
    let sent = matches!(writer.join(), Ok(Ok(())));
    let status_code = status
        .as_ref()
        .ok()
        .and_then(|s| s.as_ref())
        .and_then(|s| s.code());
    if timed_out {
        return failed(
            "opencode_serve_deadline_exceeded",
            "OpenCode exceeded the requested deadline.",
            "turn/deadline",
            started_at,
            status_code,
            turn,
        );
    }
    if !sent
        || status.is_err()
        || turn.failed
        || !turn.done
        || status_code.is_some_and(|code| code != 0)
    {
        return failed(
            "opencode_cli_json_turn_failed",
            "OpenCode did not complete the turn.",
            "turn/execute",
            started_at,
            status_code,
            turn,
        );
    }
    let session_id = turn.session;
    let output = turn.output;
    let cwd_str = run.cwd.map(|p: &Path| p.to_string_lossy().into_owned());
    let transitions = opencode_serve::completed_transitions(&output);

    normalize_acp(
        RuntimeAdapter::OpenCode,
        DrivenRun {
            ok: true,
            output,
            transitions,
            error: None,
            session_id: session_id.clone(),
            thread_id: session_id,
            turn_id: String::new(),
            turn_status: "completed".to_owned(),
            effective: DriverEffectiveSettings {
                cwd: cwd_str,
                model,
                allow_all: Some(allow_all),
                ..DriverEffectiveSettings::default()
            },
            acp_capabilities: Some(AcpCapabilityFacts {
                protocol_version: Some(CLI_JSON.protocol_version),
                load_session: true,
                resume_session: true,
                close_session: false,
                list_sessions: false,
                delete_session: false,
                image_prompts: false,
                audio_prompts: false,
                embedded_context: true,
            }),
            status_code,
            stdout_truncated: false,
            stderr_truncated: false,
            started_at,
            runtime_protocol: opencode_serve::RUNTIME_PROTOCOL,
            driver_id: "opencode-serve",
        },
    )
}

fn failed(
    code: &str,
    fallback_message: &str,
    stage: &'static str,
    started_at: String,
    status_code: Option<i32>,
    turn: CliJsonTurn,
) -> NormalizedExecution {
    let message = if let Some(detail) = turn.raw_error_detail.as_deref() {
        let category = turn.category.as_deref().unwrap_or("OpenCode");
        let status_suffix = turn
            .http_status
            .map(|s| format!(" ({s})"))
            .unwrap_or_default();
        let summary = crate::ports::diagnostic_summary(detail).unwrap_or(match turn.http_status {
            Some(401) => "Authentication required.",
            Some(403) => "Access denied.",
            Some(429) => "Rate limit exceeded.",
            _ => "Turn failed.",
        });
        format!("{category}{status_suffix}: {summary}")
    } else {
        turn.error_message
            .unwrap_or_else(|| fallback_message.to_owned())
    };
    let session = (!turn.session.is_empty()).then(|| turn.session.clone());
    let mut result = normalize_acp(
        RuntimeAdapter::OpenCode,
        DrivenRun {
            ok: false,
            output: turn.output,
            transitions: opencode_serve::failure_transitions(code, stage, &message),
            error: Some(DriverFailureFacts {
                code: code.to_owned(),
                message,
                stage: stage.to_owned(),
                component: turn.category,
                retryable: turn.retryable,
                recovery: None,
                user_interaction_required: false,
                request_method: None,
                session_id: session.clone(),
                thread_id: session,
                turn_id: None,
                turn_status: Some("failed".to_owned()),
            }),
            session_id: turn.session.clone(),
            thread_id: turn.session,
            turn_id: String::new(),
            turn_status: "failed".to_owned(),
            effective: DriverEffectiveSettings::default(),
            acp_capabilities: None,
            status_code: turn.http_status.or(status_code),
            stdout_truncated: false,
            stderr_truncated: false,
            started_at,
            runtime_protocol: opencode_serve::RUNTIME_PROTOCOL,
            driver_id: "opencode-serve",
        },
    );
    if let Some(failure) = result.error.as_mut() {
        failure.retry_after_ms = turn.retry_after_ms;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(unix)]
    #[test]
    fn unknown_version_is_retried_and_binary_replacement_invalidates_lookup() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let executable = temp.path().join("opencode");
        let mode = temp.path().join("opencode.mode");
        std::fs::write(
            &executable,
            r#"#!/bin/sh
case "$(cat "$0.mode")" in
    timeout) sleep 10 ;;
    error) exit 1 ;;
    invalid) echo invalid ;;
    *) echo 'opencode v2.1.0' ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let probe = || detect(&executable, Duration::from_millis(500));
        for state in ["error", "invalid", "timeout"] {
            std::fs::write(&mode, state).unwrap();
            assert_eq!(probe(), None);
        }
        std::fs::write(&mode, "ok").unwrap();
        assert_eq!(probe(), Some(true));
        std::fs::write(&mode, "error").unwrap();
        assert_eq!(probe(), Some(true));
        std::fs::write(&executable, "#!/bin/sh\necho 1.4.2\n").unwrap();
        assert_eq!(probe(), Some(false));
    }

    #[test]
    fn opencode_cli_json_ndjson_keeps_text_through_tools_and_reports_errors() {
        let mut turn = CliJsonTurn::default();
        for frame in [
            json!({"type":"text","sessionID":"fixture","part":{"text":"one "}}),
            json!({"type":"step_finish","part":{"reason":"tool-calls"}}),
            json!({"type":"text","part":{"text":"two"}}),
        ] {
            turn.consume(&frame);
        }
        assert_eq!(turn.session, "fixture");
        assert_eq!(turn.output, "one two");
        assert!(!turn.done && !turn.failed);
        turn.consume(&json!({"type":"step_finish","part":{"reason":"stop"}}));
        assert!(turn.done);
        let mut failed = CliJsonTurn::default();
        failed.consume(&json!({"type":"error","error":{"message":"fixture"}}));
        assert!(failed.failed && !failed.done);
    }
}
