//! The thirteen per-Agent halves this host composes.
//!
//! Each subtree below is one Agent's driver protocol and moves to that Agent's
//! crate (`licoup-agent-<agent>`); this file is the composition, and it travels
//! last, because it is what tilts from naming thirteen drivers to naming the
//! crates that hold them. Until then the moved crate reads every one of them
//! through its port and names none of them.
//!
//! The normalization each arm ends in is the host's own vocabulary and stays in
//! `licoup-agent-drivers`; the composition calls it because it is the one place
//! that holds both an Agent's execution and the host's normalization in view.

use licoup_agent_adapter_sdk::port::ParserRegistration;
use licoup_agent_drivers::AcpParserRegistration;
use licoup_agent_drivers::runtime_adapters::adapter::RuntimeAdapter;
use licoup_agent_drivers::runtime_adapters::model::NormalizedExecution;
use licoup_agent_drivers::runtime_adapters::normalization::{
    normalize_acp, normalize_antigravity, normalize_claude, normalize_codex,
    normalize_deepseek_harness, normalize_hermes, normalize_lico_agent, normalize_openclaw,
    normalize_pi,
};
use licoup_agent_drivers::runtime_adapters::port::{
    AcpCapabilityFacts, AgentDriverRegistration, AgentRun, DrivenRun, DriverEffectiveSettings,
    DriverFailureFacts, collaboration_acp_servers,
};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::OnceLock;

use crate::platform::acp_driver_runtime;
use crate::platform::vendor_runtime::acp_standard::{
    copilot as copilot_driver, devin as devin_driver, factory as factory_driver,
    kimi_code as kimi_code_driver,
};
use crate::platform::vendor_runtime::antigravity as antigravity_driver;
use crate::platform::vendor_runtime::claude_code as claude_code_driver;
use crate::platform::vendor_runtime::codex::{
    self as codex_driver, RUNTIME_PROTOCOL as CODEX_RUNTIME_PROTOCOL, RunResult as CodexRunResult,
};
use crate::platform::vendor_runtime::deepseek_harness as deepseek_harness_driver;
use crate::platform::vendor_runtime::gateways::{
    hermes as hermes_driver, openclaw as openclaw_driver,
};
use crate::platform::vendor_runtime::pi as pi_driver;
use crate::platform::vendor_runtime::serve_openagent::{
    kilo_code as kilo_code_driver, opencode as opencode_driver,
};
use licoup_agent_lico_agent::driver as lico_agent_driver;

/// Project one Agent's own driver failure onto the host's protocol-agnostic
/// failure facts.
///
/// It is `pub(crate)` because the host's own suites build an Agent's raw result
/// and must project it the same way the composition does; a second projection
/// in a test would be a second answer to what an Agent reported.
///
/// `component` and `retryable` are per-Agent: three of the thirteen Agents
/// report a component and a retryability, and the other ten project both as
/// absent. The flags keep that projection verbatim rather than widening it.
macro_rules! failure_facts_crate {
    ($error:expr) => {
        $error.map(|failure| {
            let failure = failure.into_payload();
            DriverFailureFacts {
                code: failure.code.to_string(),
                message: failure.message.to_string(),
                stage: failure.stage.to_string(),
                component: None,
                retryable: None,
                recovery: None,
                user_interaction_required: failure.user_interaction_required,
                request_method: failure.request_method,
                session_id: failure.session_id,
                thread_id: failure.thread_id,
                turn_id: failure.turn_id,
                turn_status: failure.turn_status,
            }
        })
    };
    ($error:expr, session_thread) => {
        $error.map(|failure| {
            let failure = failure.into_payload();
            let thread_id = failure.session_id.clone();
            DriverFailureFacts {
                code: failure.code.to_string(),
                message: failure.message.to_string(),
                stage: failure.stage.to_string(),
                component: None,
                retryable: None,
                recovery: None,
                user_interaction_required: failure.user_interaction_required,
                request_method: failure.request_method,
                session_id: failure.session_id,
                thread_id,
                turn_id: failure.turn_id,
                turn_status: failure.turn_status,
            }
        })
    };
    ($error:expr, rich) => {
        $error.map(|failure| {
            let failure = failure.into_payload();
            DriverFailureFacts {
                code: failure.code.to_string(),
                message: failure.message.to_string(),
                stage: failure.stage.to_string(),
                component: failure.component.map(str::to_owned),
                retryable: failure.retryable,
                recovery: failure.recovery.map(str::to_owned),
                user_interaction_required: failure.user_interaction_required,
                request_method: failure.request_method,
                session_id: failure.session_id,
                thread_id: failure.thread_id,
                turn_id: failure.turn_id,
                turn_status: failure.turn_status,
            }
        })
    };
}

/// The registration of every Agent this host composes, in packaged inventory
/// order.
///
/// The parser half of each entry is the same `ParserRegistration` the host
/// injects into `licoup-agent-adapter-sdk`, read from the one set
/// `native_agent_parser` composes, so an Agent's declaration and its
/// protocol-agnostic answers cannot drift apart.
pub(crate) use failure_facts_crate as failure_facts;

/// The parser registration one Agent reports, from the one set this host
/// injects into the adapter SDK.
pub(super) fn parser_for_agent(agent_id: &str) -> ParserRegistration {
    crate::platform::native_agent_parser::parser_set()
        .registration(agent_id)
        .expect("the dispatch enum and the composed parser set are one set")
}

/// The ACP frame dialects this host composes, keyed by driver identity.
///
/// The ACP transport engines in `licoup-agent-drivers` read one Agent's frames
/// — how a line decodes, what a frame means, how a failure is worded — through
/// this table rather than by naming a parser, so that crate names no Agent and
/// an Agent that changes its dialect is a change to that Agent's package and to
/// this table, never to the transport.
///
/// The table is keyed by **driver identity** rather than by Agent, because two
/// Agents legitimately share one ACP dialect. Measured on the parsers here:
/// `copilot`, `opencode` and `kilo-code` all select the same Copilot-profile
/// dialect. Copilot's, Kimi Code's and Hermes' entries are not restated here at
/// all: each package owns its dialect and publishes it whole, so this
/// composition installs the package's registration rather than assembling a
/// second copy of it.
///
/// The ACP dialects registered on the shared ACP engine.
pub(super) fn acp_dialects() -> &'static [AcpParserRegistration] {
    static DIALECTS: OnceLock<Vec<AcpParserRegistration>> = OnceLock::new();
    DIALECTS.get_or_init(|| {
        vec![
            copilot_driver::DIALECT,
            kimi_code_driver::dialect_registration(),
            hermes_driver::dialect_registration(),
            devin_driver::dialect_registration(),
            factory_driver::dialect_registration(),
        ]
    })
}

pub(super) fn registrations() -> &'static [AgentDriverRegistration] {
    static REGISTRATIONS: OnceLock<Vec<AgentDriverRegistration>> = OnceLock::new();
    REGISTRATIONS.get_or_init(|| {
        let parsers = crate::platform::native_agent_parser::adapters::REGISTRATIONS;
        vec![
            AgentDriverRegistration {
                agent_id: "antigravity",
                driver_id: antigravity_driver::DRIVER_ID,
                runtime_protocol: antigravity_driver::RUNTIME_PROTOCOL,
                probe: probe_antigravity,
                run: run_antigravity,
                parser: parsers[0],
            },
            AgentDriverRegistration {
                agent_id: "claude-code",
                driver_id: claude_code_driver::DRIVER_ID,
                runtime_protocol: claude_code_driver::RUNTIME_PROTOCOL,
                probe: probe_claude_code,
                run: run_claude_code,
                parser: parsers[1],
            },
            AgentDriverRegistration {
                agent_id: "codex",
                driver_id: "codex-app-server",
                runtime_protocol: CODEX_RUNTIME_PROTOCOL,
                probe: probe_codex,
                run: run_codex,
                parser: parsers[2],
            },
            AgentDriverRegistration {
                agent_id: "copilot",
                driver_id: "copilot-acp",
                runtime_protocol: copilot_driver::RUNTIME_PROTOCOL,
                probe: probe_copilot,
                run: run_copilot,
                parser: parsers[3],
            },
            AgentDriverRegistration {
                agent_id: "hermes",
                driver_id: hermes_driver::DRIVER_ID,
                runtime_protocol: hermes_driver::RUNTIME_PROTOCOL,
                probe: probe_hermes,
                run: run_hermes,
                parser: parsers[4],
            },
            AgentDriverRegistration {
                agent_id: "kilo-code",
                driver_id: "kilo-code-serve",
                runtime_protocol: kilo_code_driver::RUNTIME_PROTOCOL,
                probe: probe_kilo_code,
                run: run_kilo_code,
                parser: parsers[5],
            },
            AgentDriverRegistration {
                agent_id: "kimi-code",
                driver_id: "kimi-code-acp",
                runtime_protocol: kimi_code_driver::RUNTIME_PROTOCOL,
                probe: probe_kimi_code,
                run: run_kimi_code,
                parser: parsers[6],
            },
            AgentDriverRegistration {
                agent_id: "openclaw",
                driver_id: "openclaw-acp",
                runtime_protocol: openclaw_driver::RUNTIME_PROTOCOL,
                probe: probe_openclaw,
                run: run_openclaw,
                parser: parsers[7],
            },
            AgentDriverRegistration {
                agent_id: "opencode",
                driver_id: "opencode-serve",
                runtime_protocol: opencode_driver::RUNTIME_PROTOCOL,
                probe: probe_opencode,
                run: run_opencode,
                parser: parsers[8],
            },
            AgentDriverRegistration {
                agent_id: "pi",
                driver_id: pi_driver::DRIVER_ID,
                runtime_protocol: pi_driver::RUNTIME_PROTOCOL,
                probe: probe_pi,
                run: run_pi,
                parser: parsers[9],
            },
            AgentDriverRegistration {
                agent_id: "lico-agent",
                driver_id: "lico-agent-rpc",
                runtime_protocol: lico_agent_driver::RUNTIME_PROTOCOL,
                probe: probe_lico_agent,
                run: run_lico_agent,
                parser: parsers[10],
            },
            AgentDriverRegistration {
                agent_id: "deepseek-harness",
                driver_id: deepseek_harness_driver::DRIVER_ID,
                runtime_protocol: deepseek_harness_driver::RUNTIME_PROTOCOL,
                probe: probe_deepseek_harness,
                run: run_deepseek_harness,
                parser: parsers[11],
            },
            AgentDriverRegistration {
                agent_id: "devin",
                driver_id: devin_driver::DRIVER_ID,
                runtime_protocol: devin_driver::RUNTIME_PROTOCOL,
                probe: probe_devin,
                run: run_devin,
                parser: parsers[12],
            },
            AgentDriverRegistration {
                agent_id: "factory",
                driver_id: factory_driver::DRIVER_ID,
                runtime_protocol: factory_driver::RUNTIME_PROTOCOL,
                probe: probe_factory,
                run: run_factory,
                parser: parsers[13],
            },
        ]
    })
}

// ---------------------------------------------------------------------------
// Probes. Each arm is the probe the host ran before the tree moved, verbatim.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Executions. Each arm runs the driver the host ran before the tree moved, with
// the same arguments in the same order, and projects its own result onto the
// host's protocol-agnostic shape. The host then normalizes it, so the
// per-Agent pipeline is: this Agent's execution, then the host's report.
// ---------------------------------------------------------------------------

fn run_antigravity(run: &AgentRun<'_>) -> NormalizedExecution {
    let result = antigravity_driver::execute(
        run.executable,
        run.params,
        run.prompt,
        run.session_id,
        run.cwd,
        run.timeout_ms,
        run.max_stdout,
        run.max_stderr,
    );
    normalize_antigravity(DrivenRun {
        ok: result.ok,
        output: result.output,
        transitions: result.transitions,
        error: failure_facts!(result.error),
        session_id: result.session_id,
        thread_id: result.thread_id,
        turn_id: result.turn_id,
        turn_status: result.turn_status,
        effective: DriverEffectiveSettings {
            cwd: result.effective.cwd,
            model: result.effective.model,
            reasoning_effort: result.effective.reasoning_effort,
            permission_mode: result.effective.permission_mode,
            sandbox: result.effective.sandbox,
            approval_policy: result.effective.approval_policy,
            ..DriverEffectiveSettings::default()
        },
        acp_capabilities: None,
        status_code: result.status_code,
        stdout_truncated: result.stdout_truncated,
        stderr_truncated: result.stderr_truncated,
        started_at: result.started_at,
        runtime_protocol: antigravity_driver::RUNTIME_PROTOCOL,
        driver_id: antigravity_driver::DRIVER_ID,
    })
}

fn run_claude_code(run: &AgentRun<'_>) -> NormalizedExecution {
    let result = claude_code_driver::execute(
        run.executable,
        run.params,
        run.prompt,
        run.session_id,
        run.cwd,
        run.timeout_ms,
        run.max_stdout,
        run.max_stderr,
    );
    normalize_claude(DrivenRun {
        ok: result.ok,
        output: result.output,
        transitions: result.transitions,
        error: failure_facts!(result.error),
        session_id: result.session_id,
        thread_id: result.thread_id,
        turn_id: result.turn_id,
        turn_status: result.turn_status,
        effective: DriverEffectiveSettings {
            cwd: result.effective.cwd,
            model: result.effective.model,
            reasoning_effort: result.effective.reasoning_effort,
            permission_mode: result.effective.permission_mode,
            sandbox: result.effective.sandbox,
            approval_policy: result.effective.approval_policy,
            ..DriverEffectiveSettings::default()
        },
        acp_capabilities: None,
        status_code: result.status_code,
        stdout_truncated: result.stdout_truncated,
        stderr_truncated: result.stderr_truncated,
        started_at: result.started_at,
        runtime_protocol: claude_code_driver::RUNTIME_PROTOCOL,
        driver_id: "claude-code-stream-json",
    })
}

/// Project one Codex driver result onto the host's protocol-agnostic shape.
pub(in crate::platform) fn codex_driven(result: CodexRunResult) -> DrivenRun {
    DrivenRun {
        ok: result.ok,
        output: result.output,
        transitions: result.transitions,
        error: failure_facts!(result.error, rich),
        session_id: result.session_id,
        thread_id: result.thread_id,
        turn_id: result.turn_id,
        turn_status: result.turn_status,
        effective: DriverEffectiveSettings {
            cwd: result.effective.cwd,
            model: result.effective.model,
            reasoning_effort: result.effective.reasoning_effort,
            sandbox: result.effective.sandbox,
            approval_policy: result.effective.approval_policy,
            ..DriverEffectiveSettings::default()
        },
        acp_capabilities: None,
        status_code: result.status_code,
        stdout_truncated: result.stdout_truncated,
        stderr_truncated: result.stderr_truncated,
        started_at: result.started_at,
        runtime_protocol: CODEX_RUNTIME_PROTOCOL,
        driver_id: "codex-app-server",
    }
}

fn run_codex(run: &AgentRun<'_>) -> NormalizedExecution {
    let result = codex_driver::execute(
        run.executable,
        run.params,
        run.prompt,
        run.session_id,
        run.cwd,
        run.timeout_ms,
        run.max_stdout,
        run.max_stderr,
        Some(crate::platform::codex_app_server_environment()),
    );
    normalize_codex(codex_driven(result))
}

/// The four Agents on the shared ACP engine share one arm shape.
macro_rules! acp_run {
    ($adapter:expr, $execute:path, $result:ident, $run:ident) => {{
        let $result = $execute(
            $run.executable,
            $run.params,
            $run.prompt,
            $run.session_id,
            $run.cwd,
            $run.timeout_ms,
            $run.max_stdout,
            $run.max_stderr,
        );
        normalize_acp(
            $adapter,
            DrivenRun {
                ok: $result.ok,
                output: $result.output,
                transitions: $result.transitions,
                error: failure_facts!($result.error),
                session_id: $result.session_id,
                thread_id: $result.thread_id,
                turn_id: $result.turn_id,
                turn_status: $result.turn_status,
                effective: DriverEffectiveSettings {
                    cwd: $result.effective.cwd,
                    model: $result.effective.model,
                    reasoning_effort: $result.effective.reasoning_effort,
                    mode: $result.effective.mode,
                    runtime_agent: $result.effective.runtime_agent,
                    allow_all: $result.effective.allow_all,
                    sandbox: $result.effective.sandbox,
                    approval_policy: $result.effective.approval_policy,
                    ..DriverEffectiveSettings::default()
                },
                acp_capabilities: Some(AcpCapabilityFacts {
                    protocol_version: $result.capabilities.protocol_version,
                    load_session: $result.capabilities.load_session,
                    resume_session: $result.capabilities.resume_session,
                    close_session: $result.capabilities.close_session,
                    list_sessions: $result.capabilities.list_sessions,
                    delete_session: $result.capabilities.delete_session,
                    image_prompts: $result.capabilities.image_prompts,
                    audio_prompts: $result.capabilities.audio_prompts,
                    embedded_context: $result.capabilities.embedded_context,
                }),
                status_code: $result.status_code,
                stdout_truncated: $result.stdout_truncated,
                stderr_truncated: $result.stderr_truncated,
                started_at: $result.started_at,
                runtime_protocol: $result.runtime_protocol,
                driver_id: $result.driver_id,
            },
        )
    }};
}

fn run_copilot(run: &AgentRun<'_>) -> NormalizedExecution {
    acp_run!(
        RuntimeAdapter::Copilot,
        copilot_driver::execute,
        result,
        run
    )
}

fn run_kilo_code(run: &AgentRun<'_>) -> NormalizedExecution {
    acp_run!(
        RuntimeAdapter::KiloCode,
        kilo_code_driver::execute,
        result,
        run
    )
}

fn run_kimi_code(run: &AgentRun<'_>) -> NormalizedExecution {
    acp_run!(
        RuntimeAdapter::KimiCode,
        kimi_code_driver::execute,
        result,
        run
    )
}

fn run_devin(run: &AgentRun<'_>) -> NormalizedExecution {
    acp_run!(RuntimeAdapter::Devin, devin_driver::execute, result, run)
}

fn run_factory(run: &AgentRun<'_>) -> NormalizedExecution {
    acp_run!(
        RuntimeAdapter::Factory,
        factory_driver::execute,
        result,
        run
    )
}

fn run_opencode(run: &AgentRun<'_>) -> NormalizedExecution {
    if opencode_v2::is_opencode_v2(run.executable) {
        return opencode_v2::execute_v2(run);
    }
    acp_run!(
        RuntimeAdapter::OpenCode,
        opencode_driver::execute,
        result,
        run
    )
}

fn run_hermes(run: &AgentRun<'_>) -> NormalizedExecution {
    // The lane is the host's fact, not the Agent's: a turn bound to a Hermes
    // TUI gateway speaks the gateway's protocol, and a local turn speaks the
    // package's ACP transport. The host picks it here, where the runtime
    // connection is in view, and hands it to the Agent's parser and the host's
    // normalization. Both protocols are the package's, so the choice is this
    // composition's and the package is asked for the lane it owns.
    let gateway_connection = run
        .runtime_connection
        .filter(|connection| connection.is_hermes_tui_gateway());
    let runtime_protocol = if gateway_connection.is_some() {
        hermes_driver::TUI_GATEWAY_RUNTIME_PROTOCOL
    } else {
        hermes_driver::RUNTIME_PROTOCOL
    };
    let result = match gateway_connection {
        Some(connection) => hermes_driver::execute_tui_gateway(
            connection,
            run.params,
            run.prompt,
            run.session_id,
            run.cwd,
            run.timeout_ms,
            run.max_stdout,
            run.max_stderr,
        ),
        // A connection that is not this gateway — including none at all — is
        // the shared ACP transport's.
        None => hermes_driver::execute_acp_with_connection(
            run.executable,
            run.runtime_connection,
            run.params,
            run.prompt,
            run.session_id,
            run.cwd,
            run.timeout_ms,
            run.max_stdout,
            run.max_stderr,
        ),
    };
    let parser = super::registrations_parser("hermes");
    normalize_hermes(
        DrivenRun {
            ok: result.ok,
            output: result.output,
            // Hermes reports no transition list of its own; its registered
            // parser derives them from the outcome through the shared port.
            transitions: Vec::new(),
            error: failure_facts!(result.error, session_thread),
            session_id: result.session_id,
            thread_id: result.thread_id,
            turn_id: result.turn_id,
            turn_status: result.turn_status,
            effective: DriverEffectiveSettings {
                cwd: result.effective.cwd,
                model: result.effective.model,
                reasoning_effort: result.effective.reasoning_effort,
                sandbox: result.effective.sandbox,
                approval_policy: result.effective.approval_policy,
                ..DriverEffectiveSettings::default()
            },
            acp_capabilities: None,
            status_code: result.status_code,
            stdout_truncated: result.stdout_truncated,
            stderr_truncated: result.stderr_truncated,
            started_at: result.started_at,
            runtime_protocol,
            driver_id: hermes_driver::DRIVER_ID,
        },
        parser,
    )
}

fn run_openclaw(run: &AgentRun<'_>) -> NormalizedExecution {
    let result = openclaw_driver::execute_with_connection(
        run.executable,
        run.runtime_connection,
        || {
            collaboration_acp_servers("openclaw").map_err(|_| {
                openclaw_driver::ProtocolFailure::new(
                    "openclaw_acp_mcp_registration_invalid",
                    "The optional MCP registration could not be validated safely.",
                    "session/mcp",
                )
            })
        },
        run.params,
        run.prompt,
        run.session_id,
        run.cwd,
        run.timeout_ms,
        run.max_stdout,
        run.max_stderr,
    );
    normalize_openclaw(DrivenRun {
        ok: result.ok,
        output: result.output,
        transitions: result.transitions,
        error: failure_facts!(result.error, session_thread),
        session_id: result.session_id,
        thread_id: result.thread_id,
        turn_id: result.turn_id,
        turn_status: result.turn_status,
        effective: DriverEffectiveSettings {
            cwd: result.effective.cwd,
            model: result.effective.model,
            reasoning_effort: result.effective.reasoning_effort,
            sandbox: result.effective.sandbox,
            approval_policy: result.effective.approval_policy,
            ..DriverEffectiveSettings::default()
        },
        acp_capabilities: None,
        status_code: result.status_code,
        stdout_truncated: result.stdout_truncated,
        stderr_truncated: result.stderr_truncated,
        started_at: result.started_at,
        runtime_protocol: openclaw_driver::RUNTIME_PROTOCOL,
        driver_id: "openclaw-acp",
    })
}

fn run_pi(run: &AgentRun<'_>) -> NormalizedExecution {
    let result = pi_driver::execute(
        run.executable,
        run.params,
        run.prompt,
        run.session_id,
        run.cwd,
        run.timeout_ms,
        run.max_stdout,
        run.max_stderr,
    );
    normalize_pi(DrivenRun {
        ok: result.ok,
        output: result.output,
        transitions: result.transitions,
        error: failure_facts!(result.error, session_thread),
        session_id: result.session_id,
        thread_id: result.thread_id,
        turn_id: result.turn_id,
        turn_status: result.turn_status,
        effective: DriverEffectiveSettings {
            cwd: result.effective.cwd,
            model: result.effective.model,
            reasoning_effort: result.effective.reasoning_effort,
            permission_mode: result.effective.permission_mode,
            sandbox: result.effective.sandbox,
            approval_policy: result.effective.approval_policy,
            ..DriverEffectiveSettings::default()
        },
        acp_capabilities: None,
        status_code: result.status_code,
        stdout_truncated: result.stdout_truncated,
        stderr_truncated: result.stderr_truncated,
        started_at: result.started_at,
        runtime_protocol: pi_driver::RUNTIME_PROTOCOL,
        driver_id: "pi-rpc",
    })
}

fn run_lico_agent(run: &AgentRun<'_>) -> NormalizedExecution {
    let result = lico_agent_driver::execute(
        run.executable,
        run.params,
        run.prompt,
        run.session_id,
        run.cwd,
        run.timeout_ms,
        run.max_stdout,
        run.max_stderr,
    );
    normalize_lico_agent(DrivenRun {
        ok: result.ok,
        output: result.output,
        transitions: result.transitions,
        error: failure_facts!(result.error, session_thread),
        session_id: result.session_id,
        thread_id: result.thread_id,
        turn_id: result.turn_id,
        turn_status: result.turn_status,
        effective: DriverEffectiveSettings {
            cwd: result.effective.cwd,
            model: result.effective.model,
            reasoning_effort: result.effective.reasoning_effort,
            permission_mode: result.effective.permission_mode,
            sandbox: result.effective.sandbox,
            approval_policy: result.effective.approval_policy,
            ..DriverEffectiveSettings::default()
        },
        acp_capabilities: None,
        status_code: result.status_code,
        stdout_truncated: result.stdout_truncated,
        stderr_truncated: result.stderr_truncated,
        started_at: result.started_at,
        runtime_protocol: lico_agent_driver::RUNTIME_PROTOCOL,
        driver_id: "lico-agent-rpc",
    })
}

fn run_deepseek_harness(run: &AgentRun<'_>) -> NormalizedExecution {
    let result = deepseek_harness_driver::execute(
        run.executable,
        run.params,
        run.prompt,
        run.session_id,
        run.cwd,
        run.timeout_ms,
        run.max_stdout,
        run.max_stderr,
    );
    normalize_deepseek_harness(DrivenRun {
        ok: result.ok,
        output: result.output,
        transitions: result.transitions,
        error: failure_facts!(result.error),
        session_id: result.session_id,
        thread_id: result.thread_id,
        turn_id: result.turn_id,
        turn_status: result.turn_status,
        effective: DriverEffectiveSettings {
            cwd: result.effective.cwd,
            model: result.effective.model,
            reasoning_effort: result.effective.reasoning_effort,
            permission_mode: result.effective.permission_mode,
            sandbox: result.effective.sandbox,
            approval_policy: result.effective.approval_policy,
            ..DriverEffectiveSettings::default()
        },
        acp_capabilities: None,
        status_code: result.status_code,
        stdout_truncated: result.stdout_truncated,
        stderr_truncated: result.stderr_truncated,
        started_at: result.started_at,
        runtime_protocol: deepseek_harness_driver::RUNTIME_PROTOCOL,
        driver_id: deepseek_harness_driver::DRIVER_ID,
    })
}

#[path = "drivers_opencode_v2.rs"]
mod opencode_v2;
#[path = "drivers_probes.rs"]
mod probes;
use probes::{
    probe_antigravity, probe_claude_code, probe_codex, probe_copilot, probe_deepseek_harness,
    probe_devin, probe_factory, probe_hermes, probe_kilo_code, probe_kimi_code, probe_lico_agent,
    probe_openclaw, probe_opencode, probe_pi,
};
