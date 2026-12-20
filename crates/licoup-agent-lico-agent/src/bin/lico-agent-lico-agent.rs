//! The Lico Agent package's own program: the native entry its manifest declares.
//!
//! This is the process an extension host starts. It links no client crate and
//! reads no client state: it answers from the package's own protocol facts and
//! serves both the published C09 JSON-RPC 2.0 extension-host line protocol
//! (`extension.initialize`, `extension.ready`, `agent.describe`, `agent.execute`,
//! `agent.cancel`, `extension.shutdown`) and the standalone package inspection
//! commands (`--describe`, `{"method":"describe"}`, `{"method":"shutdown"}`).

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use licoup_agent_lico_agent::registration::{ADAPTER_ID, CONTRACT, FRAMING};
use licoup_agent_lico_agent::{driver, parser, session};
use serde_json::{Value, json};

const PACKAGE_ID: &str = "org.licoland.adapter.lico-agent";
const PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");
const HOST_PROTOCOL_MAJOR: u64 = 1;
const HOST_PROTOCOL_MINIMUM_MINOR: u64 = 0;
const AGENT_EXECUTION_PROFILE: &str = "agent-execution";
const AGENT_EXECUTION_CAPABILITY: &str = "agent-execution.v1";
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

fn describe() -> Value {
    json!({
        "packageId": PACKAGE_ID,
        "packageVersion": PACKAGE_VERSION,
        "hostProtocol": {
            "major": HOST_PROTOCOL_MAJOR,
            "minimumMinor": HOST_PROTOCOL_MINIMUM_MINOR,
        },
        "adapterId": ADAPTER_ID,
        "framing": FRAMING,
        "format": parser::PROTOCOL_FORMAT,
        "contract": CONTRACT.inventory_json(),
        "runtimeProtocol": parser::RUNTIME_PROTOCOL,
        "sessionLayout": {
            "sessions": session::SESSIONS_RELATIVE_PATH,
            "transcriptExtension": session::TRANSCRIPT_EXTENSION,
            "planDirectory": session::PLAN_DIRECTORY_RELATIVE_PATH,
            "activePlanFile": session::ACTIVE_PLAN_FILE,
        },
    })
}

fn agent_description() -> Value {
    json!({
        "id": ADAPTER_ID,
        "instanceKind": "executable",
        "inputKinds": ["text", "json"],
        "capabilities": [AGENT_EXECUTION_CAPABILITY],
        "interfaceVersion": PACKAGE_VERSION,
        "usage": "unavailable",
        "cancel": "unsupported",
        "resume": "supported",
    })
}

struct Wire {
    out: Mutex<io::Stdout>,
    sequence: AtomicU64,
}

impl Wire {
    fn send(&self, frame: Value) {
        let mut out = self.out.lock().unwrap_or_else(|poison| poison.into_inner());
        if serde_json::to_writer(&mut *out, &frame).is_ok() {
            let _ = out.write_all(b"\n");
            let _ = out.flush();
        }
    }

    fn result(&self, id: &Value, result: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn error(&self, id: &Value, code: i64, message: &str) {
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message},
        }));
    }

    fn notify(&self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn settle(&self, invocation_ref: &str, body: Value) {
        let sequence = self.sequence.fetch_add(1, Ordering::SeqCst) + 1;
        self.notify(
            "agent.event",
            json!({
                "invocationRef": invocation_ref,
                "sequence": sequence,
                "kind": "terminal",
                "body": body,
            }),
        );
    }
}

#[derive(Debug)]
struct LicoAgentRun {
    executable: String,
    params: Value,
    prompt: String,
    session_id: String,
    cwd: Option<PathBuf>,
    timeout_ms: u64,
    max_stdout: Option<usize>,
    max_stderr: usize,
}

impl LicoAgentRun {
    fn from_input(input: &Value) -> Result<Self, String> {
        let owned;
        let object = match input {
            Value::Object(map) => map,
            Value::String(text) => {
                owned = serde_json::from_str::<Value>(text)
                    .ok()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({ "prompt": text }));
                owned.as_object().expect("an object was constructed")
            }
            _ => return Err("lico_agent_package_input_unsupported".to_owned()),
        };
        let executable = object
            .get("executable")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "lico_agent_package_executable_missing".to_owned())?;
        let prompt = object
            .get("prompt")
            .and_then(Value::as_str)
            .ok_or_else(|| "lico_agent_package_prompt_missing".to_owned())?;
        Ok(Self {
            executable: executable.to_owned(),
            params: object.get("params").cloned().unwrap_or_else(|| json!({})),
            prompt: prompt.to_owned(),
            session_id: object
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            cwd: object
                .get("cwd")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            timeout_ms: object
                .get("timeoutMs")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
            max_stdout: object
                .get("maxStdout")
                .and_then(Value::as_u64)
                .map(|value| value as usize),
            max_stderr: object
                .get("maxStderr")
                .and_then(Value::as_u64)
                .map(|value| value as usize)
                .unwrap_or(64 * 1024),
        })
    }
}

fn run_turn(wire: Arc<Wire>, invocation_ref: String, run: LicoAgentRun) {
    let result = driver::execute(
        &run.executable,
        &run.params,
        &run.prompt,
        &run.session_id,
        run.cwd.as_deref(),
        run.timeout_ms,
        run.max_stdout,
        run.max_stderr,
    );
    let body = match result.error {
        Some(failure) if !result.ok => {
            let payload = failure.into_payload();
            json!({
                "outcome": "failed",
                "code": payload.code,
                "stage": payload.stage,
                "message": payload.message,
                "sessionId": payload.session_id,
                "turnId": payload.turn_id,
                "turnStatus": payload.turn_status,
            })
        }
        _ => json!({
            "outcome": "succeeded",
            "text": result.output,
            "sessionId": result.session_id,
            "threadId": result.thread_id,
            "turnId": result.turn_id,
            "turnStatus": result.turn_status,
        }),
    };
    wire.settle(&invocation_ref, body);
}

fn refusal(code: &str) -> Value {
    json!({ "ok": false, "code": code })
}

fn answer_legacy(request: &Value) -> (Value, bool) {
    match request.get("method").and_then(Value::as_str) {
        Some("describe") => (json!({ "ok": true, "result": describe() }), false),
        Some("shutdown") => (json!({ "ok": true, "result": { "stopped": true } }), true),
        Some(_) => (refusal("lico_agent_package_method_unsupported"), false),
        None => (refusal("lico_agent_package_request_invalid"), false),
    }
}

fn answer_jsonrpc(wire: &Arc<Wire>, request: &Value) -> bool {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    match request.get("method").and_then(Value::as_str) {
        Some("extension.initialize") => {
            let max_frame_bytes = request
                .get("params")
                .and_then(|params| params.get("maxFrameBytes"))
                .cloned()
                .unwrap_or_else(|| json!(1024 * 1024));
            wire.result(
                &id,
                json!({
                    "protocol": {
                        "major": HOST_PROTOCOL_MAJOR,
                        "minimumMinor": HOST_PROTOCOL_MINIMUM_MINOR,
                    },
                    "maxFrameBytes": max_frame_bytes,
                    "profiles": [AGENT_EXECUTION_PROFILE],
                }),
            );
            wire.notify(
                "extension.ready",
                json!({"profiles": [AGENT_EXECUTION_PROFILE]}),
            );
            false
        }
        Some("agent.describe") => {
            wire.result(&id, agent_description());
            false
        }
        Some("agent.execute") => {
            let params = request.get("params").cloned().unwrap_or(Value::Null);
            let invocation_ref = params
                .get("invocationRef")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if invocation_ref.is_empty() {
                wire.error(&id, INVALID_PARAMS, "lico_agent_package_invocation_missing");
                return false;
            }
            let input = params.get("input").cloned().unwrap_or(Value::Null);
            match LicoAgentRun::from_input(&input) {
                Ok(run) => {
                    wire.result(
                        &id,
                        json!({"invocationRef": invocation_ref, "outcome": "accepted"}),
                    );
                    let wire = Arc::clone(wire);
                    thread::spawn(move || run_turn(wire, invocation_ref, run));
                }
                Err(code) => wire.error(&id, INVALID_PARAMS, &code),
            }
            false
        }
        Some("agent.cancel") => {
            wire.result(&id, json!({"outcome": "unsupported"}));
            false
        }
        Some("extension.shutdown") => {
            wire.result(&id, json!({"outcome": "stopped"}));
            true
        }
        Some(_) => {
            wire.error(
                &id,
                METHOD_NOT_FOUND,
                "lico_agent_package_method_unsupported",
            );
            false
        }
        None => {
            wire.error(&id, INVALID_PARAMS, "lico_agent_package_request_invalid");
            false
        }
    }
}

fn run_stream(reader: impl BufRead) -> io::Result<()> {
    let wire = Arc::new(Wire {
        out: Mutex::new(io::stdout()),
        sequence: AtomicU64::new(0),
    });
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            wire.send(refusal("lico_agent_package_request_invalid"));
            continue;
        };
        if request.get("jsonrpc").and_then(Value::as_str) == Some("2.0") {
            if answer_jsonrpc(&wire, &request) {
                return Ok(());
            }
        } else {
            let (response, stopping) = answer_legacy(&request);
            wire.send(response);
            if stopping {
                return Ok(());
            }
        }
    }
    Ok(())
}

fn write_once(value: &Value) -> io::Result<()> {
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    serde_json::to_writer(&mut writer, value)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("--describe") => write_once(&describe()),
        None => {
            let stdin = io::stdin();
            run_stream(stdin.lock())
        }
        Some(_) => write_once(&refusal("lico_agent_package_option_unsupported")),
    }
}
