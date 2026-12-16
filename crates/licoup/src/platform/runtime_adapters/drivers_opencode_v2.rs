//! Host bridge for OpenCode CLI v2 (`opencode v2.x`).
//!
//! OpenCode v2 replaced the unauthenticated v1 loopback `/global/health` serve
//! surface with an authenticated v2 server and a first-class `opencode run
//! --format json` NDJSON execution lane. When the detected executable
//! reports `opencode v2.*`, this module executes turns and capability probes
//! against the v2 CLI directly while leaving v1 installations and the v1
//! `licoup-agent-opencode` package corpus untouched.

use licoup_foundation::platform::process_supervisor::{
    SupervisedChild, configure_untrusted_agent_command, run_bounded_untrusted_agent_output,
};
use licoup_foundation::platform::turn_event_emit::emit_agent_message_chunk;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use licoup_agent_drivers::acp_driver_runtime::timestamp;
use licoup_agent_drivers::runtime_adapters::adapter::RuntimeAdapter;
use licoup_agent_drivers::runtime_adapters::model::NormalizedExecution;
use licoup_agent_drivers::runtime_adapters::normalization::normalize_acp;
use licoup_agent_drivers::runtime_adapters::port::{
    AcpCapabilityFacts, AgentRun, DrivenRun, DriverEffectiveSettings, DriverFailureFacts,
};
use licoup_agent_opencode::driver as opencode_driver;
use licoup_agent_opencode::parser as opencode_parser;
use serde_json::{Value, json};

pub(super) fn is_opencode_v2(executable: &str) -> bool {
    static CACHE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(&cached) = guard.get(executable)
    {
        return cached;
    }
    let detected = run_bounded_untrusted_agent_output(
        Command::new(executable).arg("--version"),
        Duration::from_secs(5),
        4096,
    )
    .ok()
    .filter(|out| !out.timed_out && out.status.is_some_and(|s| s.success()))
    .map(|out| {
        let text = String::from_utf8_lossy(&out.stdout);
        let trimmed = text.trim();
        trimmed.starts_with("opencode v2.") || trimmed.starts_with("2.")
    })
    .unwrap_or(false);
    if let Ok(mut guard) = cache.lock() {
        guard.insert(executable.to_owned(), detected);
    }
    detected
}

pub(super) fn probe_v2() -> Value {
    json!({
        "available": true,
        "supported": true,
        "protocolVersion": 2,
        "newSession": true,
        "loadSession": true,
        "resumeSession": true,
        "closeSession": false,
        "listSessions": false,
        "deleteSession": false,
        "imagePrompts": false,
        "audioPrompts": false,
        "embeddedContext": true,
        "structuredStream": true,
        "errorCode": Value::Null,
    })
}

fn automatic(params: &Value) -> bool {
    params["allowAll"] == true
        || matches!(
            params["permissionMode"].as_str(),
            Some("auto" | "autonomous" | "bypass" | "workspace-write")
        )
}

pub(super) fn execute_v2(run: &AgentRun<'_>) -> NormalizedExecution {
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
    cmd.args(["run", "--format", "json"]);
    let allow_all = automatic(run.params);
    if allow_all {
        cmd.arg("--auto");
    }
    if let Some(m) = model.as_deref() {
        cmd.args(["-m", m]);
    }
    let prior_sid = run.session_id.trim();
    if !prior_sid.is_empty() {
        cmd.args(["-s", prior_sid]);
    }
    if let Some(cwd) = run.cwd {
        cmd.current_dir(cwd).env("PWD", cwd);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let Ok(mut child) = SupervisedChild::spawn(&mut cmd) else {
        return failed_v2(
            "opencode_v2_spawn_failed",
            "OpenCode could not be started.",
            "turn/spawn",
            started_at,
            None,
            Turn::default(),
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
    let mut turn = Turn {
        session: prior_sid.to_owned(),
        ..Default::default()
    };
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
        return failed_v2(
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
        return failed_v2(
            "opencode_v2_turn_failed",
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
    let transitions = opencode_parser::completed_transitions(&output);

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
                protocol_version: Some(2),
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
            runtime_protocol: opencode_driver::RUNTIME_PROTOCOL,
            driver_id: "opencode-serve",
        },
    )
}

fn failed_v2(
    code: &str,
    message: &str,
    stage: &'static str,
    started_at: String,
    status_code: Option<i32>,
    turn: Turn,
) -> NormalizedExecution {
    let message = turn.error_message.as_deref().unwrap_or(message);
    let session = (!turn.session.is_empty()).then(|| turn.session.clone());
    let mut result = normalize_acp(
        RuntimeAdapter::OpenCode,
        DrivenRun {
            ok: false,
            output: turn.output,
            transitions: opencode_parser::failure_transitions(code, stage, message),
            error: Some(DriverFailureFacts {
                code: code.to_owned(),
                message: message.to_owned(),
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
            runtime_protocol: opencode_driver::RUNTIME_PROTOCOL,
            driver_id: "opencode-serve",
        },
    );
    if let Some(failure) = result.error.as_mut() {
        failure.retry_after_ms = turn.retry_after_ms;
    }
    result
}

#[derive(Default)]
struct Turn {
    session: String,
    output: String,
    error_message: Option<String>,
    category: Option<String>,
    retryable: Option<bool>,
    retry_after_ms: Option<u64>,
    http_status: Option<i32>,
    failed: bool,
    done: bool,
}

impl Turn {
    fn consume<'a>(&mut self, frame: &'a Value) -> Option<&'a str> {
        if let Some(session) = frame
            .get("sessionID")
            .or_else(|| frame.get("sessionId"))
            .and_then(Value::as_str)
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 256
                    && s.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.')
                    })
            })
        {
            self.session = session.to_owned();
        }
        match frame["type"].as_str() {
            Some("text") => {
                let chunk = frame["part"]["text"].as_str()?;
                self.output.push_str(chunk);
                return Some(chunk);
            }
            Some("error") => {
                self.failed = true;
                let error = &frame["error"];
                let status = error
                    .get("status")
                    .or_else(|| error.pointer("/data/statusCode"));
                self.http_status = status
                    .and_then(|v| {
                        v.as_i64()
                            .and_then(|s| i32::try_from(s).ok())
                            .or_else(|| v.as_str()?.parse().ok())
                    })
                    .filter(|s| (100..=599).contains(s));
                let category = error["type"]
                    .as_str()
                    .or_else(|| error["name"].as_str())
                    .filter(|name| {
                        name.len() <= 48
                            && name.split('.').all(|part| {
                                !part.is_empty()
                                    && part.len() <= 24
                                    && part.bytes().all(|b| b.is_ascii_alphabetic() || b == b'_')
                            })
                    })
                    .unwrap_or("OpenCode");
                self.category = Some(category.to_owned());
                self.retryable = error["isRetryable"]
                    .as_bool()
                    .or_else(|| error["data"]["isRetryable"].as_bool());
                self.retry_after_ms = error["retryAfterMs"]
                    .as_u64()
                    .or_else(|| error["data"]["retryAfterMs"].as_u64());
                let status = self
                    .http_status
                    .map(|s| format!(" ({s})"))
                    .unwrap_or_default();
                let detail = error["message"]
                    .as_str()
                    .or_else(|| error["data"]["message"].as_str())
                    .and_then(crate::domain::client_conversation::diagnostic_summary)
                    .unwrap_or(match self.http_status {
                        Some(401) => "Authentication required.",
                        Some(403) => "Access denied.",
                        Some(429) => "Rate limit exceeded.",
                        _ => "Turn failed.",
                    });
                self.error_message = Some(format!("{category}{status}: {detail}"));
            }
            Some("step_finish") => match frame["part"]["reason"].as_str() {
                Some("tool-calls") | None => {}
                Some("stop") => self.done = true,
                _ => self.failed = true,
            },
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_v2_propagates_http_error_identity_and_partial_reply() {
        crate::agent_port::install();
        for mode in ["auto", "autonomous", "bypass", "workspace-write"] {
            assert!(automatic(&json!({"permissionMode":mode,"allowAll":false})));
        }
        assert!(!automatic(&json!({"permissionMode":"ask"})));
        assert!(automatic(&json!({"allowAll":true})));
        let mut turn = Turn::default();
        turn.consume(&json!({"type":"text","sessionID":"session-a","part":{"text":"partial"}}));
        turn.consume(&json!({"type":"error","error":{"type":"provider.auth","status":403,"message":"Subscription ended."}}));
        let result = failed_v2(
            "opencode_v2_turn_failed",
            "fallback",
            "turn/execute",
            timestamp(),
            Some(1),
            turn,
        );
        assert_eq!(result.status_code, Some(403));
        assert_eq!(result.output, "partial");
        assert_eq!(result.session_id, "session-a");
        let error = result.error.unwrap();
        assert_eq!(error.session_id.as_deref(), Some("session-a"));
        assert_eq!(error.message, "provider.auth (403): Subscription ended.");
    }

    #[test]
    fn opencode_v2_keeps_retry_hints_without_returning_private_details() {
        crate::agent_port::install();
        let mut turn = Turn::default();
        turn.consume(&json!({"type":"error","error":{"name":"RateLimit","data":{"message":"Rate limited. Additional private details","statusCode":429,"retryAfterMs":123,"isRetryable":true}}}));
        let result = failed_v2(
            "opencode_v2_turn_failed",
            "fallback",
            "turn/execute",
            timestamp(),
            None,
            turn,
        );
        let error = result.error.unwrap();
        assert_eq!(error.message, "RateLimit (429): Rate limited.");
        assert_eq!(error.retry_after_ms, Some(123));
        assert_eq!(error.retryable, Some(true));
    }

    #[test]
    fn opencode_v2_ndjson_keeps_text_through_tools_and_reports_errors() {
        let mut turn = Turn::default();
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
        let mut failed = Turn::default();
        failed.consume(&json!({"type":"error","error":{"message":"fixture"}}));
        assert!(failed.failed && !failed.done);
    }
}
