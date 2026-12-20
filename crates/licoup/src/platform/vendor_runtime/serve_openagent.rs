//! Host runtime bridges for OpenCode-family local HTTP+SSE `serve` endpoints
//! (`opencode` and `kilo-code`) over `a4aa::proto::openagent_serve` and
//! `crate::platform::local_service`.

use a4aa::proto::openagent_serve::{
    self, ServeEventFailure, ServeEventParser, ServeFlavor, ServeMessage, ServePolicy,
    ServeSessionLoadError,
};
use licoup_agent_adapter_sdk::adapters::AdapterContract;
use licoup_agent_adapter_sdk::port::{
    DurableIdentityRequest, ExecutionOutcome, ParserRegistration,
};
use licoup_agent_adapter_sdk::replay::{FrameReplay, RecordedFrame};
use licoup_agent_adapter_sdk::{LifecycleStage, Transition, TransitionReducer};
use licoup_agent_drivers::acp_driver_runtime::{
    AcpDriverSpec, CapabilityProbe, EffectiveSettings, ProtocolConfig, ProtocolFailure, RunResult,
    timestamp,
};
use licoup_foundation::core::acp::PROTOCOL_VERSION;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use url::Url;
use uuid::Uuid;

use crate::platform::local_service::{
    self,
    http::HttpFailure,
    sse::SseFailure,
    turn_control::{self, ActiveTurnGuard, ControlDisposition},
};
use crate::platform::raw_execution::{
    RawExecutionDirection, RawExecutionObserver, RawExecutionScope,
};
use crate::platform::turn_event_emit;

const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(50);
const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(50);
const SESSION_EVENT_QUEUE_CAPACITY: usize = 64;

fn configure_serve_command(command: &mut Command, host: &str, port: u16) {
    command.args(["serve", "--hostname", host, "--port", &port.to_string()]);
}

fn parse_local_readiness(
    health: &Value,
    sessions: &Value,
    config: &Value,
    providers: &Value,
) -> Option<local_service::ServeReadiness> {
    openagent_serve::readiness(health, sessions, config, providers).map(|ready| {
        local_service::ServeReadiness {
            version: ready.version,
            catalog: local_service::ServeModelCatalog {
                current: local_service::ServeModel {
                    provider_id: ready.catalog.current.provider_id,
                    model_id: ready.catalog.current.model_id,
                },
                models: ready
                    .catalog
                    .models
                    .into_iter()
                    .map(|model| local_service::ServeModel {
                        provider_id: model.provider_id,
                        model_id: model.model_id,
                    })
                    .collect(),
            },
            health: ready.health,
        }
    })
}

const fn local_serve_spec(policy: ServePolicy) -> local_service::ServeSpec {
    local_service::ServeSpec {
        identity: policy.identity,
        default_port: policy.default_port,
        port_range_span: policy.port_range_span,
        default_host: policy.default_host,
        health_path: policy.health_path,
        session_probe_path: policy.session_probe_path,
        config_path: policy.config_path,
        provider_path: policy.provider_path,
        state_dir: policy.state_dir,
        state_schema_version: policy.state_schema_version,
        default_health_timeout_ms: policy.default_health_timeout_ms,
        reserved_ports: policy.reserved_ports,
        executable_environment: policy.executable_environment,
        default_executable: policy.default_executable,
        configure_command: configure_serve_command,
        parse_readiness: parse_local_readiness,
        errors: local_service::ServeErrorCodes {
            executable_missing: policy.errors.executable_missing,
            port_exhausted: policy.errors.port_exhausted,
            start_failed: policy.errors.start_failed,
            health_failed: policy.errors.health_failed,
            attach_probe_failed: policy.errors.attach_probe_failed,
            not_found: policy.errors.not_found,
            request_failed: policy.errors.request_failed,
            invalid_json: policy.errors.invalid_json,
            invalid_state: policy.errors.invalid_state,
            stop_failed: policy.errors.stop_failed,
        },
    }
}

fn serve_capabilities() -> CapabilityProbe {
    CapabilityProbe {
        protocol_version: Some(u64::from(PROTOCOL_VERSION)),
        load_session: true,
        resume_session: true,
        close_session: true,
        list_sessions: true,
        delete_session: false,
        additional_directories: false,
        image_prompts: false,
        audio_prompts: false,
        embedded_context: false,
    }
}

fn completed_transitions_with_controls(
    unit_id: &str,
    tool_summary: &str,
    parsed: ServeMessage,
) -> Vec<Transition> {
    let mut reducer = TransitionReducer::default();
    let mut transitions = reducer.advance(LifecycleStage::Accepted);
    transitions.extend(reducer.advance(LifecycleStage::Processing));
    for tool in parsed.tool_calls {
        transitions.push(Transition::Control {
            method: tool.method,
            summary: tool_summary.to_owned(),
        });
    }
    if !parsed.output.is_empty() {
        transitions.extend(reducer.advance(LifecycleStage::Responding));
        transitions.push(Transition::Text {
            unit_id: unit_id.to_owned(),
            text: parsed.output,
        });
    }
    transitions.extend(reducer.advance(LifecycleStage::Completed));
    transitions
}

fn build_completed_transitions(unit_id: &str, output: &str) -> Vec<Transition> {
    completed_transitions_with_controls(
        unit_id,
        "",
        ServeMessage {
            output: output.to_owned(),
            tool_calls: Vec::new(),
        },
    )
}

fn build_failure_transitions(code: &str, stage: &str, message: &str) -> Vec<Transition> {
    let mut reducer = TransitionReducer::default();
    let mut transitions = reducer.advance(LifecycleStage::Submitted);
    if let Some(failure) = reducer.fail(code, stage, message) {
        transitions.push(failure);
    }
    transitions
}

#[derive(Clone, Copy)]
struct ServeProfile {
    driver: AcpDriverSpec,
    spec: local_service::ServeSpec,
    policy: ServePolicy,
    flavor: ServeFlavor,
    check_admission: bool,
    require_non_empty_executable: bool,
    use_workspace_query: bool,
    register_turn_before_open: bool,
    probe_requires_config_and_provider: bool,
    http_source: &'static str,
    sse_source: &'static str,
    reply_unit_id: &'static str,
    tool_summary: &'static str,
    admission_closed_code: &'static str,
    admission_closed_message: &'static str,
    model_unavailable_code: &'static str,
    model_unavailable_message: &'static str,
    final_message_missing_code: &'static str,
    final_message_missing_message: &'static str,
    control_capacity_code: &'static str,
    control_capacity_message: &'static str,
    session_invalid_code: &'static str,
    session_invalid_message: &'static str,
    readiness_unavailable_code: &'static str,
    readiness_unavailable_message: &'static str,
    cleanup_failed_code: &'static str,
    cleanup_worker_message: &'static str,
    sse_prefix: &'static str,
    sse_message: &'static str,
    sse_max_observed_frame_bytes: Option<usize>,
}

struct TurnRequest {
    prompt: String,
    private_instructions: Option<String>,
    requested_session_id: String,
    cwd: String,
    model: Option<String>,
    runtime_agent: Option<String>,
    reasoning_effort: Option<String>,
    mode: Option<String>,
    allow_all: Option<bool>,
}

impl TurnRequest {
    fn is_resume(&self) -> bool {
        !self.requested_session_id.is_empty()
    }
}

fn text_setting(params: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        params
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}

fn parse_turn_request(
    flavor: ServeFlavor,
    params: &Value,
    prompt: &str,
    session_id: &str,
    cwd: Option<&Path>,
) -> Result<TurnRequest, ProtocolFailure> {
    match flavor {
        ServeFlavor::OpenCodeV1 => {
            let config = ProtocolConfig::from_params(params, prompt, session_id, cwd)?;
            Ok(TurnRequest {
                prompt: config.prompt,
                private_instructions: text_setting(params, &["privateInstructions"]),
                requested_session_id: config.requested_session_id,
                cwd: config.cwd,
                model: config.settings.model,
                runtime_agent: config.settings.runtime_agent,
                reasoning_effort: config.settings.reasoning_effort,
                mode: config.settings.mode,
                allow_all: config.settings.allow_all,
            })
        }
        ServeFlavor::KiloCode => {
            let resolved_cwd = cwd
                .map(Path::to_path_buf)
                .or_else(|| {
                    params
                        .get("cwd")
                        .or_else(|| params.get("workingDirectory"))
                        .and_then(Value::as_str)
                        .map(PathBuf::from)
                })
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")));
            if !resolved_cwd.is_absolute() {
                return Err(ProtocolFailure::new(
                    "acp_working_directory_invalid",
                    "ACP conversation sessions require an absolute working directory.",
                    "initialize",
                ));
            }
            Ok(TurnRequest {
                prompt: prompt.to_string(),
                private_instructions: text_setting(params, &["privateInstructions"]),
                requested_session_id: session_id.trim().to_string(),
                cwd: resolved_cwd.to_string_lossy().into_owned(),
                model: text_setting(params, &["model"]),
                runtime_agent: text_setting(params, &["agent", "runtimeAgent"]),
                reasoning_effort: text_setting(params, &["reasoningEffort", "reasoning"]),
                mode: text_setting(params, &["mode"]),
                allow_all: params.get("allowAll").and_then(Value::as_bool),
            })
        }
    }
}

fn failed_run(profile: &ServeProfile, failure: ProtocolFailure, started_at: String) -> RunResult {
    let failure = failure.namespaced(profile.driver);
    let transitions = build_failure_transitions(&failure.code, failure.stage, failure.message);
    RunResult {
        ok: false,
        output: String::new(),
        transitions,
        session_id: failure.session_id.clone().unwrap_or_default(),
        thread_id: failure.thread_id.clone().unwrap_or_default(),
        turn_id: failure.turn_id.clone().unwrap_or_default(),
        turn_status: failure.turn_status.clone().unwrap_or_default(),
        effective: EffectiveSettings::default(),
        capabilities: CapabilityProbe::default(),
        status_code: None,
        stdout_truncated: false,
        stderr_truncated: false,
        started_at,
        runtime_protocol: profile.driver.runtime_protocol,
        driver_id: profile.driver.agent_id,
        error: Some(failure),
    }
}

fn endpoint_failure(profile: &ServeProfile, error_code: &str) -> ProtocolFailure {
    let errors = profile.policy.errors;
    match error_code.trim() {
        code if code == errors.executable_missing => ProtocolFailure::new(
            if profile.flavor == ServeFlavor::OpenCodeV1 {
                "opencode_serve_executable_missing"
            } else {
                errors.executable_missing
            },
            "The requested serve executable is not available.",
            if profile.flavor == ServeFlavor::OpenCodeV1 {
                "serve/start"
            } else {
                "serve/ensure"
            },
        ),
        code if code == errors.port_exhausted => ProtocolFailure::new(
            errors.port_exhausted,
            "No local port is available for the serve endpoint.",
            if profile.flavor == ServeFlavor::OpenCodeV1 {
                "serve/start"
            } else {
                "serve/ensure"
            },
        ),
        code if code == errors.health_failed => ProtocolFailure::new(
            errors.health_failed,
            "The serve endpoint did not become healthy.",
            "serve/health",
        ),
        code if code == errors.attach_probe_failed => ProtocolFailure::new(
            errors.attach_probe_failed,
            "The serve endpoint rejected the attach/session probe.",
            if profile.flavor == ServeFlavor::OpenCodeV1 {
                "serve/attach"
            } else {
                "serve/session"
            },
        ),
        code if code == errors.start_failed => ProtocolFailure::new(
            errors.start_failed,
            "The serve process could not be started.",
            if profile.flavor == ServeFlavor::OpenCodeV1 {
                "serve/start"
            } else {
                "serve/ensure"
            },
        ),
        code if code == errors.invalid_state && profile.flavor == ServeFlavor::KiloCode => {
            ProtocolFailure::new(
                errors.invalid_state,
                "The serve state is invalid.",
                "serve/ensure",
            )
        }
        _ if profile.flavor == ServeFlavor::OpenCodeV1 => ProtocolFailure::new(
            errors.start_failed,
            "The OpenCode serve endpoint could not be started.",
            "serve/start",
        ),
        _ => ProtocolFailure::new(
            "acp_process_start_failed",
            "The Kilo serve endpoint is not available for attach.",
            "serve/ensure",
        ),
    }
}

fn request_url(
    profile: &ServeProfile,
    attach_url: &str,
    segments: &[&str],
    directory: &str,
) -> Result<String, ProtocolFailure> {
    if !profile.use_workspace_query {
        let mut path = String::new();
        for segment in segments {
            path.push('/');
            path.push_str(segment);
        }
        return Ok(openagent_serve::endpoint_url(attach_url, &path));
    }
    let mut url = Url::parse(attach_url).map_err(|_| {
        ProtocolFailure::new(
            profile.policy.errors.invalid_json,
            "The serve endpoint URL is invalid.",
            "serve/url",
        )
    })?;
    {
        let mut path = url.path_segments_mut().map_err(|_| {
            ProtocolFailure::new(
                "opencode_serve_url_invalid",
                "The OpenCode serve endpoint URL is invalid.",
                "serve/url",
            )
        })?;
        path.pop_if_empty();
        path.extend(segments.iter().copied());
    }
    url.query_pairs_mut().append_pair("directory", directory);
    Ok(url.into())
}

fn http_failure_to_protocol(
    profile: &ServeProfile,
    failure: HttpFailure,
    stage: &'static str,
    session_id: Option<&str>,
) -> ProtocolFailure {
    if profile.flavor == ServeFlavor::KiloCode {
        let _ = (failure, stage, session_id);
        return ProtocolFailure::new(
            "acp_protocol_write_failed",
            "The ACP agent stopped accepting protocol messages.",
            "serve/http",
        );
    }
    let (code, message) = match failure {
        HttpFailure::BodyTooLarge => (
            "opencode_serve_request_too_large",
            "The OpenCode serve request exceeds the supported size.",
        ),
        HttpFailure::Busy => (
            "opencode_serve_client_busy",
            "The OpenCode serve client is busy with other requests.",
        ),
        HttpFailure::HeadersTooLarge => (
            "opencode_serve_response_headers_too_large",
            "The OpenCode serve response headers exceed the supported size.",
        ),
        HttpFailure::InvalidJson => (
            "opencode_serve_invalid_json",
            "The OpenCode serve endpoint returned invalid JSON.",
        ),
        HttpFailure::InvalidUrl => (
            "opencode_serve_url_invalid",
            "The OpenCode serve endpoint URL is invalid.",
        ),
        HttpFailure::NotFound => (
            "opencode_serve_not_found",
            "The requested OpenCode serve resource does not exist.",
        ),
        HttpFailure::Serialize => (
            "opencode_serve_request_invalid",
            "The OpenCode serve request could not be encoded.",
        ),
        HttpFailure::Status(401 | 403) => (
            "opencode_serve_authentication_required",
            "The OpenCode serve endpoint requires authentication.",
        ),
        HttpFailure::Status(400 | 422) => (
            "opencode_serve_request_rejected",
            "The OpenCode serve endpoint rejected the request.",
        ),
        HttpFailure::Status(409) => (
            "opencode_serve_session_busy",
            "The OpenCode session is already processing another request.",
        ),
        HttpFailure::Status(429) => (
            "opencode_serve_rate_limited",
            "The OpenCode provider rate-limited the request.",
        ),
        HttpFailure::Status(500..=599) | HttpFailure::Unavailable => match stage {
            "serve/health" => (
                "opencode_serve_health_failed",
                "The OpenCode health endpoint failed before becoming ready.",
            ),
            "session/prompt" => (
                "opencode_serve_message_failed",
                "The OpenCode message endpoint failed while running the turn.",
            ),
            "turn/control" => (
                "opencode_serve_control_failed",
                "The OpenCode control endpoint failed while controlling the turn.",
            ),
            "session/new" | "session/load" | "serve/session" => (
                "opencode_serve_session_failed",
                "The OpenCode session endpoint failed while opening the conversation.",
            ),
            _ => (
                "opencode_serve_request_failed",
                "The OpenCode serve request could not be completed.",
            ),
        },
        HttpFailure::Request | HttpFailure::Status(_) => (
            "opencode_serve_request_failed",
            "The OpenCode serve request could not be completed.",
        ),
    };
    let mut mapped = ProtocolFailure::new(code, message, stage).with_session(session_id);
    if code == "opencode_serve_authentication_required" {
        mapped.user_interaction_required = true;
        mapped.request_method = Some("authenticate".to_string());
    }
    mapped
}

fn turn_timeout_failure(profile: &ServeProfile) -> ProtocolFailure {
    if profile.flavor == ServeFlavor::OpenCodeV1 {
        ProtocolFailure::new(
            "opencode_serve_deadline_exceeded",
            "The OpenCode turn deadline elapsed before completion.",
            "turn/deadline",
        )
    } else {
        ProtocolFailure::new(
            "acp_protocol_timeout",
            "The ACP agent timed out before the turn completed.",
            "session/prompt",
        )
    }
}

fn remaining_turn_timeout(
    profile: &ServeProfile,
    deadline: Option<Instant>,
) -> Result<Option<Duration>, ProtocolFailure> {
    match deadline {
        None => Ok(None),
        Some(deadline) => deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .map(Some)
            .ok_or_else(|| turn_timeout_failure(profile)),
    }
}

fn get_json_for_profile(
    profile: &ServeProfile,
    url: &str,
    observed: bool,
) -> Result<Value, HttpFailure> {
    let timeout = Duration::from_secs(5);
    if observed {
        local_service::http::get_json_observed(url, timeout, profile.http_source)
    } else {
        local_service::http::get_json(url, timeout)
    }
}

fn post_json_for_profile(
    profile: &ServeProfile,
    url: &str,
    body: &Value,
    deadline: Option<Instant>,
) -> Result<Value, ProtocolFailure> {
    if profile.flavor == ServeFlavor::OpenCodeV1 {
        let timeout = remaining_turn_timeout(profile, deadline)?;
        local_service::http::post_json_observed(url, body, timeout, profile.http_source).map_err(
            |failure| {
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    turn_timeout_failure(profile)
                } else {
                    http_failure_to_protocol(profile, failure, "session/prompt", None)
                }
            },
        )
    } else {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(turn_timeout_failure(profile));
        }
        local_service::http::post_json_observed(
            url,
            body,
            Some(Duration::from_secs(120)),
            profile.http_source,
        )
        .map_err(|failure| http_failure_to_protocol(profile, failure, "session/prompt", None))
    }
}

fn loaded_session_failure(
    error: ServeSessionLoadError,
    requested_session_id: &str,
) -> ProtocolFailure {
    match error {
        ServeSessionLoadError::IdentityMismatch => ProtocolFailure::new(
            "acp_session_id_mismatch",
            "The ACP agent returned a different conversation than the one requested.",
            "session/load",
        )
        .with_session(Some(requested_session_id)),
        ServeSessionLoadError::NotFound => ProtocolFailure::new(
            "acp_native_session_not_found",
            "The requested native conversation does not exist in the ACP agent.",
            "session/load",
        )
        .with_session(Some(requested_session_id)),
    }
}

fn open_serve_session(
    profile: &ServeProfile,
    endpoint: &local_service::ServeEndpoint,
    request: &TurnRequest,
    deadline: Option<Instant>,
) -> Result<String, ProtocolFailure> {
    if request.is_resume() {
        let url = request_url(
            profile,
            &endpoint.attach_url,
            &["session", &request.requested_session_id],
            &request.cwd,
        )?;
        return match get_json_for_profile(profile, &url, true) {
            Ok(payload) => openagent_serve::loaded_session_id(
                openagent_serve::session_id(&payload),
                &request.requested_session_id,
            )
            .map(str::to_owned)
            .map_err(|error| loaded_session_failure(error, &request.requested_session_id)),
            Err(failure) => {
                if profile.flavor == ServeFlavor::KiloCode {
                    Err(loaded_session_failure(
                        ServeSessionLoadError::NotFound,
                        &request.requested_session_id,
                    ))
                } else {
                    Err(http_failure_to_protocol(
                        profile,
                        failure,
                        "session/load",
                        Some(&request.requested_session_id),
                    ))
                }
            }
        };
    }

    let url = request_url(profile, &endpoint.attach_url, &["session"], &request.cwd)?;
    let body = openagent_serve::build_create_session_body(profile.flavor, &request.cwd);
    let created = if profile.flavor == ServeFlavor::OpenCodeV1 {
        let timeout = remaining_turn_timeout(profile, deadline)?;
        local_service::http::post_json_observed(&url, &body, timeout, profile.http_source).map_err(
            |failure| {
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    turn_timeout_failure(profile)
                } else {
                    http_failure_to_protocol(profile, failure, "session/new", None)
                }
            },
        )?
    } else {
        post_json_for_profile(profile, &url, &body, deadline)?
    };
    openagent_serve::session_id(&created)
        .map(str::to_string)
        .ok_or_else(|| {
            ProtocolFailure::new(
                "acp_session_id_missing",
                "The ACP agent did not return a native conversation identifier.",
                "session/new",
            )
        })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ServeStreamFailure {
    Closed,
    Decode,
    Framing(SseFailure),
}

#[derive(Default)]
struct FirstFailure(Mutex<Option<ProtocolFailure>>);

impl FirstFailure {
    fn record(&self, failure: ProtocolFailure) {
        if let Ok(mut slot) = self.0.lock()
            && slot.is_none()
        {
            *slot = Some(failure);
        }
    }

    fn get(&self) -> Option<ProtocolFailure> {
        self.0.lock().ok().and_then(|slot| slot.clone())
    }
}

fn sse_failure(
    profile: &ServeProfile,
    failure: ServeStreamFailure,
    session_id: &str,
) -> ProtocolFailure {
    let suffix = match failure {
        ServeStreamFailure::Closed => "closed",
        ServeStreamFailure::Decode => "invalid_json",
        ServeStreamFailure::Framing(SseFailure::Busy) => "busy",
        ServeStreamFailure::Framing(SseFailure::EventLimit) => "event_limit",
        ServeStreamFailure::Framing(SseFailure::FrameTooLarge) => "frame_too_large",
        ServeStreamFailure::Framing(SseFailure::HeadersTooLarge) => "headers_too_large",
        ServeStreamFailure::Framing(SseFailure::InvalidUtf8) => "invalid_utf8",
        ServeStreamFailure::Framing(SseFailure::InvalidUrl) => "url_invalid",
        ServeStreamFailure::Framing(SseFailure::LineTooLarge) => "line_too_large",
        ServeStreamFailure::Framing(SseFailure::Request) => "request_failed",
        ServeStreamFailure::Framing(SseFailure::Unavailable) => "unavailable",
    };
    let code: &'static str = match (profile.flavor, suffix) {
        (ServeFlavor::OpenCodeV1, "closed") => "opencode_serve_sse_closed",
        (ServeFlavor::OpenCodeV1, "invalid_json") => "opencode_serve_sse_invalid_json",
        (ServeFlavor::OpenCodeV1, "busy") => "opencode_serve_sse_busy",
        (ServeFlavor::OpenCodeV1, "event_limit") => "opencode_serve_sse_event_limit",
        (ServeFlavor::OpenCodeV1, "frame_too_large") => "opencode_serve_sse_frame_too_large",
        (ServeFlavor::OpenCodeV1, "headers_too_large") => "opencode_serve_sse_headers_too_large",
        (ServeFlavor::OpenCodeV1, "invalid_utf8") => "opencode_serve_sse_invalid_utf8",
        (ServeFlavor::OpenCodeV1, "url_invalid") => "opencode_serve_sse_url_invalid",
        (ServeFlavor::OpenCodeV1, "line_too_large") => "opencode_serve_sse_line_too_large",
        (ServeFlavor::OpenCodeV1, "request_failed") => "opencode_serve_sse_request_failed",
        (ServeFlavor::OpenCodeV1, _) => "opencode_serve_sse_unavailable",
        (ServeFlavor::KiloCode, "closed") => "kilo_code_serve_sse_closed",
        (ServeFlavor::KiloCode, "invalid_json") => "kilo_code_serve_sse_invalid_json",
        (ServeFlavor::KiloCode, "busy") => "kilo_code_serve_sse_busy",
        (ServeFlavor::KiloCode, "event_limit") => "kilo_code_serve_sse_event_limit",
        (ServeFlavor::KiloCode, "frame_too_large") => "kilo_code_serve_sse_frame_too_large",
        (ServeFlavor::KiloCode, "headers_too_large") => "kilo_code_serve_sse_headers_too_large",
        (ServeFlavor::KiloCode, "invalid_utf8") => "kilo_code_serve_sse_invalid_utf8",
        (ServeFlavor::KiloCode, "url_invalid") => "kilo_code_serve_sse_url_invalid",
        (ServeFlavor::KiloCode, "line_too_large") => "kilo_code_serve_sse_line_too_large",
        (ServeFlavor::KiloCode, "request_failed") => "kilo_code_serve_sse_request_failed",
        (ServeFlavor::KiloCode, _) => "kilo_code_serve_sse_unavailable",
    };
    let _ = profile.sse_prefix;
    ProtocolFailure::new(code, profile.sse_message, "serve/sse").with_session(Some(session_id))
}

fn watch_session_events(
    profile: &ServeProfile,
    url: &str,
    session_id: &str,
    stop: &AtomicBool,
    chunks: &SyncSender<String>,
) -> Result<(), ServeStreamFailure> {
    let mut parser = ServeEventParser::new(session_id);
    let mut decode_failure = false;
    let result = local_service::sse::watch_frames(url, stop, |data: &str, frame: &[u8]| {
        if profile
            .sse_max_observed_frame_bytes
            .is_none_or(|limit| data.len() <= limit)
            && let Some(observer) = RawExecutionObserver::current()
            && local_service::sse::frame_belongs_to_session(data, session_id)
        {
            observer.record_bytes(profile.sse_source, RawExecutionDirection::Received, frame);
        }
        match parser.observe(data) {
            Ok(Some(text)) => {
                let _ = chunks.try_send(text);
                true
            }
            Ok(None) => true,
            Err(ServeEventFailure::InvalidJson) => {
                decode_failure = true;
                false
            }
        }
    });
    if decode_failure {
        return Err(ServeStreamFailure::Decode);
    }
    match result {
        Ok(()) if !stop.load(Ordering::Relaxed) => Err(ServeStreamFailure::Closed),
        Ok(()) => Ok(()),
        Err(failure) => Err(ServeStreamFailure::Framing(failure)),
    }
}

fn register_active_turn(
    profile: &'static ServeProfile,
    attach_url: &str,
    registration_key: &str,
    first_failure: &Arc<FirstFailure>,
    turn_completed: &Arc<AtomicBool>,
) -> Result<ActiveTurnGuard, ProtocolFailure> {
    let observer = if profile.flavor == ServeFlavor::OpenCodeV1 {
        let failure_slot = Arc::clone(first_failure);
        let completed_flag = Arc::clone(turn_completed);
        let session_owned = registration_key.to_owned();
        let cb: turn_control::ControlFailureObserver = Arc::new(move |failure: HttpFailure| {
            if !completed_flag.load(Ordering::Acquire) {
                failure_slot.record(http_failure_to_protocol(
                    profile,
                    failure,
                    "turn/control",
                    Some(&session_owned),
                ));
            }
        });
        Some(cb)
    } else {
        None
    };
    turn_control::register(
        profile.driver.agent_id,
        attach_url,
        registration_key,
        observer,
    )
    .map_err(|()| {
        ProtocolFailure::new(
            profile.control_capacity_code,
            profile.control_capacity_message,
            "turn/control",
        )
        .with_session(Some(registration_key))
    })
}

fn capability_probe_impl(
    profile: &'static ServeProfile,
    executable: &str,
    cwd: &Path,
    timeout_ms: u64,
    _max_stdout: Option<usize>,
    _max_stderr: usize,
) -> Result<CapabilityProbe, ProtocolFailure> {
    if !cwd.is_absolute() {
        return Err(ProtocolFailure::new(
            "acp_working_directory_invalid",
            "ACP conversation sessions require an absolute working directory.",
            "initialize",
        )
        .namespaced(profile.driver));
    }
    if profile.require_non_empty_executable && executable.trim().is_empty() {
        return Err(ProtocolFailure::new(
            "acp_process_start_failed",
            "The requested ACP agent executable is not available.",
            "serve/ensure",
        )
        .namespaced(profile.driver));
    }
    let attachment =
        local_service::serve::ensure_attachment(profile.spec, executable).map_err(|error| {
            endpoint_failure(profile, &error.to_string()).namespaced(profile.driver)
        })?;
    let endpoint = &attachment.endpoint;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1_000));
    let health_url =
        openagent_serve::endpoint_url(&endpoint.attach_url, profile.policy.health_path);
    let session_url = request_url(
        profile,
        &endpoint.attach_url,
        &["session"],
        &cwd.to_string_lossy(),
    )
    .map_err(|failure| failure.namespaced(profile.driver))?;
    let mut first_health_failure = None;
    loop {
        match get_json_for_profile(profile, &health_url, false) {
            Ok(health) if openagent_serve::health_ready(&health) => {
                let sessions =
                    get_json_for_profile(profile, &session_url, false).map_err(|failure| {
                        if profile.flavor == ServeFlavor::KiloCode {
                            ProtocolFailure::new(
                                "acp_initialize_invalid",
                                "The ACP agent returned an invalid initialization response.",
                                "serve/session",
                            )
                        } else {
                            http_failure_to_protocol(profile, failure, "serve/session", None)
                        }
                        .namespaced(profile.driver)
                    })?;
                if !openagent_serve::session_collection(&sessions) {
                    return Err(ProtocolFailure::new(
                        profile.session_invalid_code,
                        profile.session_invalid_message,
                        "serve/session",
                    )
                    .namespaced(profile.driver));
                }
                if profile.probe_requires_config_and_provider {
                    let config_url = openagent_serve::endpoint_url(
                        &endpoint.attach_url,
                        profile.policy.config_path,
                    );
                    let provider_url = openagent_serve::endpoint_url(
                        &endpoint.attach_url,
                        profile.policy.provider_path,
                    );
                    let config =
                        get_json_for_profile(profile, &config_url, false).map_err(|_| {
                            ProtocolFailure::new(
                                profile.readiness_unavailable_code,
                                profile.readiness_unavailable_message,
                                "serve/config",
                            )
                            .namespaced(profile.driver)
                        })?;
                    let providers =
                        get_json_for_profile(profile, &provider_url, false).map_err(|_| {
                            ProtocolFailure::new(
                                profile.readiness_unavailable_code,
                                profile.readiness_unavailable_message,
                                "serve/provider",
                            )
                            .namespaced(profile.driver)
                        })?;
                    if openagent_serve::readiness(&health, &sessions, &config, &providers).is_none()
                    {
                        return Err(ProtocolFailure::new(
                            profile.readiness_unavailable_code,
                            profile.readiness_unavailable_message,
                            "serve/readiness",
                        )
                        .namespaced(profile.driver));
                    }
                }
                return Ok(serve_capabilities());
            }
            Err(failure @ HttpFailure::Status(401 | 403))
                if profile.flavor == ServeFlavor::OpenCodeV1 =>
            {
                return Err(
                    http_failure_to_protocol(profile, failure, "serve/health", None)
                        .namespaced(profile.driver),
                );
            }
            Err(failure) => {
                if first_health_failure.is_none() {
                    first_health_failure = Some(http_failure_to_protocol(
                        profile,
                        failure,
                        "serve/health",
                        None,
                    ));
                }
            }
            Ok(_) => {}
        }
        if Instant::now() >= deadline {
            let timeout_failure = if profile.flavor == ServeFlavor::OpenCodeV1 {
                first_health_failure.unwrap_or_else(|| {
                    ProtocolFailure::new(
                        "opencode_serve_health_timeout",
                        "The OpenCode health endpoint did not become ready before the probe deadline.",
                        "serve/health",
                    )
                })
            } else {
                ProtocolFailure::new(
                    "acp_protocol_timeout",
                    "The ACP agent timed out during capability negotiation.",
                    "serve/health",
                )
            };
            return Err(timeout_failure.namespaced(profile.driver));
        }
        thread::sleep(HEALTH_POLL_INTERVAL);
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_impl(
    profile: &'static ServeProfile,
    executable: &str,
    params: &Value,
    prompt: &str,
    session_id: &str,
    cwd: Option<&Path>,
    timeout_ms: u64,
    _max_stdout: Option<usize>,
    _max_stderr: usize,
) -> RunResult {
    let started_at = timestamp();
    let mut request = match parse_turn_request(profile.flavor, params, prompt, session_id, cwd) {
        Ok(request) => request,
        Err(failure) => return failed_run(profile, failure, started_at),
    };
    if profile.check_admission && !crate::admits_agent_execution() {
        return failed_run(
            profile,
            ProtocolFailure::new(
                profile.admission_closed_code,
                profile.admission_closed_message,
                "turn/execute",
            )
            .with_session(Some(session_id)),
            started_at,
        );
    }
    if profile.require_non_empty_executable && executable.trim().is_empty() {
        return failed_run(
            profile,
            ProtocolFailure::new(
                "acp_process_start_failed",
                "The requested ACP agent executable is not available.",
                "serve/ensure",
            ),
            started_at,
        );
    }
    let attachment = match local_service::serve::ensure_attachment(profile.spec, executable) {
        Ok(attachment) => attachment,
        Err(error) => {
            return failed_run(
                profile,
                endpoint_failure(profile, &error.to_string()),
                started_at,
            );
        }
    };
    let Some(model) = attachment.catalog.resolve(request.model.as_deref()) else {
        return failed_run(
            profile,
            ProtocolFailure::new(
                profile.model_unavailable_code,
                profile.model_unavailable_message,
                "serve/model",
            ),
            started_at,
        );
    };
    request.model = Some(model.selector());

    let deadline = (timeout_ms != 0).then(|| Instant::now() + Duration::from_millis(timeout_ms));
    let first_failure = Arc::new(FirstFailure::default());
    let turn_completed = Arc::new(AtomicBool::new(false));
    let _pre_open_guard = if profile.register_turn_before_open {
        let key = if request.is_resume() {
            request.requested_session_id.as_str()
        } else {
            profile.driver.agent_id
        };
        match register_active_turn(
            profile,
            &attachment.endpoint.attach_url,
            key,
            &first_failure,
            &turn_completed,
        ) {
            Ok(guard) => Some(guard),
            Err(failure) => return failed_run(profile, failure, started_at),
        }
    } else {
        None
    };

    let bound_session_id =
        match open_serve_session(profile, &attachment.endpoint, &request, deadline) {
            Ok(id) => id,
            Err(failure) => return failed_run(profile, failure, started_at),
        };
    let _post_open_guard = if !profile.register_turn_before_open {
        let workspace_attach_url =
            match request_url(profile, &attachment.endpoint.attach_url, &[], &request.cwd) {
                Ok(url) => url,
                Err(failure) => return failed_run(profile, failure, started_at),
            };
        match register_active_turn(
            profile,
            &workspace_attach_url,
            &bound_session_id,
            &first_failure,
            &turn_completed,
        ) {
            Ok(guard) => Some(guard),
            Err(failure) => return failed_run(profile, failure, started_at),
        }
    } else {
        None
    };

    let turn_id = Uuid::new_v4().to_string();
    turn_event_emit::emit_turn_event(
        "dispatch.turn.bound",
        &bound_session_id,
        &turn_id,
        json!({}),
    );

    let watch_url = match request_url(
        profile,
        &attachment.endpoint.attach_url,
        &["event"],
        &request.cwd,
    ) {
        Ok(url) => url,
        Err(failure) => return failed_run(profile, failure, started_at),
    };
    let post_url = match request_url(
        profile,
        &attachment.endpoint.attach_url,
        &["session", &bound_session_id, "message"],
        &request.cwd,
    ) {
        Ok(url) => url,
        Err(failure) => return failed_run(profile, failure, started_at),
    };
    let message_body = openagent_serve::build_message_body(
        profile.flavor,
        &request.prompt,
        request.model.as_deref(),
        request.runtime_agent.as_deref(),
        request.reasoning_effort.as_deref(),
        request.private_instructions.as_deref(),
    );

    let raw_observer = RawExecutionObserver::current();
    let watch_stop = Arc::new(AtomicBool::new(false));
    let watch_flag = Arc::clone(&watch_stop);
    let watch_session = bound_session_id.clone();
    let (chunk_sender, chunk_receiver) = mpsc::sync_channel::<String>(SESSION_EVENT_QUEUE_CAPACITY);
    let (watch_result_sender, watch_result_receiver) =
        mpsc::channel::<Result<(), ServeStreamFailure>>();
    let watch_failure = Arc::clone(&first_failure);
    let watch_completed = Arc::clone(&turn_completed);
    let watch_observer = raw_observer.clone();
    let watch_handle = thread::spawn(move || {
        let _scope = RawExecutionScope::enter(watch_observer);
        let result = watch_session_events(
            profile,
            &watch_url,
            &watch_session,
            &watch_flag,
            &chunk_sender,
        );
        if profile.flavor == ServeFlavor::OpenCodeV1
            && let Err(failure) = result
            && !watch_completed.load(Ordering::Acquire)
        {
            watch_failure.record(sse_failure(profile, failure, &watch_session));
        }
        let _ = watch_result_sender.send(result);
    });

    let post_failure = Arc::clone(&first_failure);
    let post_completed = Arc::clone(&turn_completed);
    let post_observer = raw_observer;
    let post_handle = thread::spawn(move || {
        let _scope = RawExecutionScope::enter(post_observer);
        let response = post_json_for_profile(profile, &post_url, &message_body, deadline);
        match &response {
            Ok(_) => post_completed.store(true, Ordering::Release),
            Err(failure) => post_failure.record(failure.clone()),
        }
        response
    });

    while !post_handle.is_finished() {
        match chunk_receiver.recv_timeout(PROCESS_POLL_INTERVAL) {
            Ok(text) => {
                turn_event_emit::emit_agent_message_chunk(&bound_session_id, &turn_id, &text)
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    for text in chunk_receiver.try_iter() {
        turn_event_emit::emit_agent_message_chunk(&bound_session_id, &turn_id, &text);
    }

    let response = match post_handle.join() {
        Ok(response) => Some(response),
        Err(_) => {
            first_failure.record(
                ProtocolFailure::new(
                    profile.cleanup_failed_code,
                    profile.cleanup_worker_message,
                    "serve/cleanup",
                )
                .with_session(Some(&bound_session_id)),
            );
            None
        }
    };
    watch_stop.store(true, Ordering::Relaxed);
    let provisional_observer_failure = watch_result_receiver
        .recv()
        .ok()
        .and_then(|result| result.err())
        .map(|failure| sse_failure(profile, failure, &bound_session_id));
    if watch_handle.join().is_err() && profile.flavor == ServeFlavor::OpenCodeV1 {
        first_failure.record(
            ProtocolFailure::new(
                profile.cleanup_failed_code,
                "The OpenCode event-stream worker could not be joined.",
                "serve/cleanup",
            )
            .with_session(Some(&bound_session_id)),
        );
    }
    for text in chunk_receiver.try_iter() {
        turn_event_emit::emit_agent_message_chunk(&bound_session_id, &turn_id, &text);
    }

    if let Some(failure) = first_failure.get() {
        return failed_run(
            profile,
            failure.with_session(Some(&bound_session_id)),
            started_at,
        );
    }
    if profile.flavor == ServeFlavor::KiloCode
        && !matches!(response, Some(Ok(_)))
        && let Some(observer_failure) = provisional_observer_failure
    {
        return failed_run(profile, observer_failure, started_at);
    }
    let response = match response {
        Some(Ok(response)) => response,
        Some(Err(failure)) => return failed_run(profile, failure, started_at),
        None => {
            return failed_run(
                profile,
                ProtocolFailure::new(
                    profile.cleanup_failed_code,
                    profile.cleanup_worker_message,
                    "serve/cleanup",
                )
                .with_session(Some(&bound_session_id)),
                started_at,
            );
        }
    };
    let Some(parsed) = openagent_serve::message(&response) else {
        return failed_run(
            profile,
            ProtocolFailure::new(
                profile.final_message_missing_code,
                profile.final_message_missing_message,
                "session/prompt",
            )
            .with_session(Some(&bound_session_id)),
            started_at,
        );
    };
    let output = parsed.output.clone();
    let transitions =
        completed_transitions_with_controls(profile.reply_unit_id, profile.tool_summary, parsed);
    turn_event_emit::emit_agent_message_completed(&bound_session_id, &turn_id, &output);
    RunResult {
        ok: true,
        output,
        transitions,
        error: None,
        session_id: bound_session_id.clone(),
        thread_id: bound_session_id,
        turn_id,
        turn_status: "end_turn".to_string(),
        effective: EffectiveSettings {
            cwd: Some(request.cwd),
            model: request.model,
            reasoning_effort: request.reasoning_effort,
            mode: request.mode,
            runtime_agent: request.runtime_agent,
            allow_all: request.allow_all,
            sandbox: None,
            approval_policy: None,
        },
        capabilities: serve_capabilities(),
        status_code: None,
        stdout_truncated: false,
        stderr_truncated: false,
        started_at,
        runtime_protocol: profile.driver.runtime_protocol,
        driver_id: profile.driver.agent_id,
    }
}

struct ServeReplay {
    parser: ServeEventParser,
    resume: Option<&'static str>,
    strict_envelope: bool,
    adapter_id: &'static str,
    reply_unit_id: &'static str,
    tool_summary: &'static str,
}

impl ServeReplay {
    fn new(
        adapter_id: &'static str,
        reply_unit_id: &'static str,
        tool_summary: &'static str,
        resume: Option<&'static str>,
        strict_envelope: bool,
    ) -> Self {
        Self {
            parser: ServeEventParser::new(""),
            resume,
            strict_envelope,
            adapter_id,
            reply_unit_id,
            tool_summary,
        }
    }
}

impl FrameReplay for ServeReplay {
    fn feed(&mut self, frame: &RecordedFrame) -> Result<Vec<Value>, String> {
        if self.strict_envelope {
            if frame.channel != "http-sse" {
                return Err(format!(
                    "the {} serve transcript records the {:?} channel; this parser speaks http-sse",
                    self.adapter_id, frame.channel
                ));
            }
            if frame.direction != "agent-to-client" {
                return Err(format!(
                    "the {} serve transcript records the agent's side of the session; a {:?} \
                     frame cannot be applied to a parser that has already consumed a response",
                    self.adapter_id, frame.direction
                ));
            }
        }
        let document = serde_json::from_str::<Value>(&frame.payload);
        let identity = document.as_ref().ok().and_then(openagent_serve::session_id);
        if let Some(expected) = self.resume
            && (frame.index == 0 || identity.is_some())
            && let Err(error) = openagent_serve::loaded_session_id(identity, expected)
        {
            let failure = loaded_session_failure(error, expected);
            return Ok(vec![json!({"error": failure.code, "stage": failure.stage})]);
        }
        if let Some(identity) = identity {
            self.parser = ServeEventParser::new(identity);
            return Ok(vec![json!({"effect": "session", "sessionId": identity})]);
        }
        match self.parser.observe(&frame.payload) {
            Ok(Some(text)) => Ok(vec![json!({"effect": "text", "text": text})]),
            Err(ServeEventFailure::InvalidJson) => Ok(vec![json!({"error": "invalid_json"})]),
            Ok(None) => Ok(document
                .ok()
                .and_then(|value| openagent_serve::message(&value))
                .map(|parsed| {
                    let output = parsed.output.clone();
                    let transitions = completed_transitions_with_controls(
                        self.reply_unit_id,
                        self.tool_summary,
                        parsed,
                    );
                    vec![json!({
                        "effect": "message",
                        "output": output,
                        "transitions": transitions
                            .iter()
                            .map(Transition::to_json)
                            .collect::<Vec<Value>>(),
                    })]
                })
                .unwrap_or_default()),
        }
    }
}

pub(crate) mod opencode {
    use super::*;

    pub const ADAPTER_ID: &str = "opencode";
    pub const FRAMING: &str = "http-sse";
    pub const DRIVER_ID: &str = "opencode-serve";
    pub const RUNTIME_PROTOCOL: &str = "opencode-serve-http-v1";
    #[allow(dead_code)]
    pub const PROTOCOL_FORMAT: &str = "opencode.serve-http.v1";
    pub const CONTRACT: AdapterContract = AdapterContract::new(ADAPTER_ID, FRAMING);
    pub const REGISTRATION: ParserRegistration = ParserRegistration::unanswered(CONTRACT);
    pub const POLICY: ServePolicy = a4aa_opencode::SERVE_SPEC;
    pub const SPEC: local_service::ServeSpec = local_serve_spec(POLICY);
    #[allow(dead_code)]
    pub const DEFAULT_PORT: u16 = POLICY.default_port;

    pub const DRIVER: AcpDriverSpec =
        AcpDriverSpec::new(RUNTIME_PROTOCOL, &["serve"]).with_identity(DRIVER_ID, "opencode_serve");

    static PROFILE: ServeProfile = ServeProfile {
        driver: DRIVER,
        spec: SPEC,
        policy: POLICY,
        flavor: ServeFlavor::OpenCodeV1,
        check_admission: true,
        require_non_empty_executable: false,
        use_workspace_query: true,
        register_turn_before_open: false,
        probe_requires_config_and_provider: false,
        http_source: "opencode.http",
        sse_source: "opencode.sse",
        reply_unit_id: "opencode:reply",
        tool_summary: "OpenCode reported a native tool interaction.",
        admission_closed_code: "opencode_execution_admission_closed",
        admission_closed_message: "OpenCode execution is not admitted while this client is changing installed state.",
        model_unavailable_code: "opencode_serve_model_unavailable",
        model_unavailable_message: "The selected OpenCode model is not available from the current provider catalog.",
        final_message_missing_code: "acp_final_message_missing",
        final_message_missing_message: "The ACP agent completed the turn without a final agent message.",
        control_capacity_code: "opencode_serve_control_capacity",
        control_capacity_message: "The OpenCode active-turn control registry is at capacity.",
        session_invalid_code: "opencode_serve_session_invalid",
        session_invalid_message: "The OpenCode session endpoint returned an invalid response.",
        readiness_unavailable_code: "opencode_serve_health_failed",
        readiness_unavailable_message: "The OpenCode serve endpoint did not report readiness.",
        cleanup_failed_code: "opencode_serve_cleanup_failed",
        cleanup_worker_message: "The OpenCode message response worker could not be joined.",
        sse_prefix: "opencode_serve_sse",
        sse_message: "The OpenCode event stream failed before the turn completed.",
        sse_max_observed_frame_bytes: None,
    };

    #[cfg(test)]
    pub(crate) fn watch_session_events(
        url: &str,
        session_id: &str,
        stop: &AtomicBool,
        chunks: &SyncSender<String>,
    ) -> Result<(), super::ServeStreamFailure> {
        super::watch_session_events(&PROFILE, url, session_id, stop, chunks)
    }

    #[allow(dead_code)]
    pub fn service_spec() -> local_service::ServeSpec {
        SPEC
    }

    #[allow(dead_code)]
    pub fn readiness(
        health: &Value,
        sessions: &Value,
        config: &Value,
        providers: &Value,
    ) -> Option<local_service::ServeReadiness> {
        parse_local_readiness(health, sessions, config, providers)
    }

    pub fn capability_probe(
        executable: &str,
        cwd: &Path,
        timeout_ms: u64,
        max_stdout: Option<usize>,
        max_stderr: usize,
    ) -> Result<CapabilityProbe, ProtocolFailure> {
        capability_probe_impl(
            &PROFILE, executable, cwd, timeout_ms, max_stdout, max_stderr,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute(
        executable: &str,
        params: &Value,
        prompt: &str,
        session_id: &str,
        cwd: Option<&Path>,
        timeout_ms: u64,
        max_stdout: Option<usize>,
        max_stderr: usize,
    ) -> RunResult {
        execute_impl(
            &PROFILE, executable, params, prompt, session_id, cwd, timeout_ms, max_stdout,
            max_stderr,
        )
    }

    pub fn cancel(session_id: &str) -> ControlDisposition {
        turn_control::cancel(DRIVER_ID, session_id)
    }

    pub fn completed_transitions(output: &str) -> Vec<Transition> {
        build_completed_transitions("opencode:reply", output)
    }

    pub fn failure_transitions(code: &str, stage: &str, message: &str) -> Vec<Transition> {
        build_failure_transitions(code, stage, message)
    }

    #[allow(dead_code)]
    pub fn replay_arm_for_scenario(
        adapter_id: &str,
        scenario: &str,
    ) -> Result<Box<dyn FrameReplay>, String> {
        if adapter_id != ADAPTER_ID {
            return Err(format!(
                "no replayable parser is registered for adapter {adapter_id}"
            ));
        }
        let resume = (scenario == "native-resume").then_some("expected-open-native");
        Ok(Box::new(ServeReplay::new(
            ADAPTER_ID,
            "opencode:reply",
            "OpenCode reported a native tool interaction.",
            resume,
            false,
        )))
    }
}

pub(crate) mod kilo_code {
    use super::*;

    pub const ADAPTER_ID: &str = "kilo-code";
    pub const FRAMING: &str = "http-sse";
    pub const DRIVER_ID: &str = "kilo-code-serve";
    pub const RUNTIME_PROTOCOL: &str = "kilo-code-serve-http-v1";
    #[allow(dead_code)]
    pub const PROTOCOL_FORMAT: &str = "kilo-code.serve-http.v1";
    pub const CONTRACT: AdapterContract = AdapterContract::new(ADAPTER_ID, FRAMING);
    pub const REGISTRATION: ParserRegistration =
        ParserRegistration::new(CONTRACT, execution_transitions, valid_identity);
    pub const POLICY: ServePolicy = a4aa_kilo_code::SERVE_SPEC;
    pub const SPEC: local_service::ServeSpec = local_serve_spec(POLICY);
    pub const CONTROL_SPEC: local_service::ServeSpec = SPEC;
    #[allow(dead_code)]
    pub const DEFAULT_PORT: u16 = POLICY.default_port;

    pub const DRIVER: AcpDriverSpec = AcpDriverSpec::new(RUNTIME_PROTOCOL, &["serve"])
        .with_identity(DRIVER_ID, "kilo_code_serve");

    static PROFILE: ServeProfile = ServeProfile {
        driver: DRIVER,
        spec: SPEC,
        policy: POLICY,
        flavor: ServeFlavor::KiloCode,
        check_admission: false,
        require_non_empty_executable: true,
        use_workspace_query: false,
        register_turn_before_open: true,
        probe_requires_config_and_provider: true,
        http_source: "kilo-code.http",
        sse_source: "kilo-code.sse",
        reply_unit_id: "kilo-code:reply",
        tool_summary: "Kilo reported a native tool interaction.",
        admission_closed_code: "kilo_code_execution_admission_closed",
        admission_closed_message: "Kilo Code execution is not admitted while this client is changing installed state.",
        model_unavailable_code: "kilo_code_serve_model_unavailable",
        model_unavailable_message: "The selected Kilo model is not available from the current provider catalog.",
        final_message_missing_code: "kilo_code_serve_final_message_missing",
        final_message_missing_message: "The Kilo turn completed without a final assistant message.",
        control_capacity_code: "acp_control_capacity",
        control_capacity_message: "The Kilo active-turn control registry is at capacity.",
        session_invalid_code: "kilo_code_serve_session_invalid",
        session_invalid_message: "The Kilo session endpoint returned an invalid response.",
        readiness_unavailable_code: "kilo_code_serve_readiness_unavailable",
        readiness_unavailable_message: "The Kilo serve endpoint did not report the documents a turn needs.",
        cleanup_failed_code: "kilo_code_serve_cleanup_failed",
        cleanup_worker_message: "The Kilo message response worker could not be joined.",
        sse_prefix: "kilo_code_serve_sse",
        sse_message: "The Kilo event stream failed before the turn completed.",
        sse_max_observed_frame_bytes: Some(4096),
    };

    #[allow(dead_code)]
    pub fn service_spec() -> local_service::ServeSpec {
        SPEC
    }

    #[allow(dead_code)]
    pub fn readiness(
        health: &Value,
        sessions: &Value,
        config: &Value,
        providers: &Value,
    ) -> Option<local_service::ServeReadiness> {
        parse_local_readiness(health, sessions, config, providers)
    }

    pub fn execution_transitions(outcome: &ExecutionOutcome<'_>) -> Vec<Transition> {
        match outcome.failure {
            None => completed_transitions(outcome.output),
            Some(failure) => failure_transitions(failure.code, failure.stage, failure.message),
        }
    }

    pub fn valid_identity(request: &DurableIdentityRequest<'_>) -> bool {
        let valid_id = !request.session_id.is_empty()
            && request.session_id.len() <= 512
            && !request.session_id.chars().any(char::is_control);
        if !valid_id {
            return false;
        }
        match request.location {
            Some(location) => location
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == request.session_id),
            None => true,
        }
    }

    pub fn capability_probe(
        executable: &str,
        cwd: &Path,
        timeout_ms: u64,
        max_stdout: Option<usize>,
        max_stderr: usize,
    ) -> Result<CapabilityProbe, ProtocolFailure> {
        capability_probe_impl(
            &PROFILE, executable, cwd, timeout_ms, max_stdout, max_stderr,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute(
        executable: &str,
        params: &Value,
        prompt: &str,
        session_id: &str,
        cwd: Option<&Path>,
        timeout_ms: u64,
        max_stdout: Option<usize>,
        max_stderr: usize,
    ) -> RunResult {
        execute_impl(
            &PROFILE, executable, params, prompt, session_id, cwd, timeout_ms, max_stdout,
            max_stderr,
        )
    }

    pub fn cancel(session_id: &str) -> ControlDisposition {
        turn_control::cancel(DRIVER_ID, session_id)
    }

    pub fn completed_transitions(output: &str) -> Vec<Transition> {
        build_completed_transitions("kilo-code:reply", output)
    }

    pub fn failure_transitions(code: &str, stage: &str, message: &str) -> Vec<Transition> {
        build_failure_transitions(code, stage, message)
    }

    #[allow(dead_code)]
    pub fn replay_arm_for_scenario(
        adapter_id: &str,
        scenario: &str,
    ) -> Result<Box<dyn FrameReplay>, String> {
        if adapter_id != ADAPTER_ID {
            return Err(format!(
                "no replayable parser is registered for adapter {adapter_id}"
            ));
        }
        let resume = (scenario == "native-resume").then_some("existing-kilo-native");
        Ok(Box::new(ServeReplay::new(
            ADAPTER_ID,
            "kilo-code:reply",
            "Kilo reported a native tool interaction.",
            resume,
            true,
        )))
    }
}
