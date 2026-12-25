//! Telegram channel process: the `org.licoland.channel.telegram` package entry.
//!
//! The process owns exactly one job: run the channel's long-polling loop. The
//! bot token resolves through the custody port (`telegram::install_custody`)
//! and every Agent call travels the lane port over the host `lico` binary's
//! public CLI/JSON-RPC contract — keeping this binary completely decoupled from
//! the top-level `lico` crate.

use lico_foundation::platform::{launch, paths};
use lico_public_gateway::lane::{self, ChannelError, LanePort};
use lico_public_gateway::telegram::{self, RuntimeConfig, clear_ready, run_channel_loop};
use serde_json::Value;
use std::env;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(()) => ExitCode::FAILURE,
    }
}

fn api_root(args: &[String]) -> Result<Option<&str>, ()> {
    match args {
        [] => Ok(None),
        [flag, root] if flag == "--api-root" => {
            let root = root.strip_suffix('/').unwrap_or(root);
            if root == "https://api.telegram.org"
                || root
                    .strip_prefix("http://")
                    .and_then(|address| address.parse::<std::net::SocketAddr>().ok())
                    .is_some_and(|address| address.ip().is_loopback() && address.port() != 0)
            {
                Ok(Some(root))
            } else {
                Err(())
            }
        }
        _ => Err(()),
    }
}

fn resolve_lico_binary() -> PathBuf {
    if let Some(explicit) = paths::cli_executable_override() {
        return explicit;
    }
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = paths::packaged_binary_directory(&exe)
    {
        let sibling = dir.join(if cfg!(windows) { "lico.exe" } else { "lico" });
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from(if cfg!(windows) { "lico.exe" } else { "lico" })
}

fn invoke_lico_cli(args: &[&str], stdin_json: Option<&Value>) -> Result<Value, ChannelError> {
    let mut command = Command::new(resolve_lico_binary());
    if let Some(data_home) = &launch::options().data_home {
        command.arg("--data-home").arg(data_home);
    }
    command.args(args).arg("--json");
    command
        .stdin(if stdin_json.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = command.spawn().map_err(|err| {
        ChannelError::new("gateway_lane_failed", format!("lico spawn failed: {err}"))
    })?;
    if let Some(payload) = stdin_json
        && let Some(mut stdin) = child.stdin.take()
    {
        let bytes = serde_json::to_vec(payload)
            .map_err(|err| ChannelError::new("gateway_lane_failed", err.to_string()))?;
        stdin
            .write_all(&bytes)
            .map_err(|err| ChannelError::new("gateway_lane_failed", err.to_string()))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|err| ChannelError::new("gateway_lane_failed", err.to_string()))?;
    let parsed: Value = serde_json::from_slice(&output.stdout).map_err(|err| {
        ChannelError::new(
            "gateway_lane_failed",
            format!("invalid lico JSON response: {err}"),
        )
    })?;
    if !output.status.success() || parsed.get("ok").and_then(Value::as_bool) == Some(false) {
        let message = parsed
            .pointer("/error/message")
            .and_then(Value::as_str)
            .or_else(|| parsed.pointer("/error/code").and_then(Value::as_str))
            .unwrap_or("lico lane command failed");
        let bounded: String = message.chars().take(240).collect();
        return Err(ChannelError::new("gateway_lane_failed", bounded));
    }
    Ok(parsed)
}

fn lane_scan_targets() -> Result<Value, ChannelError> {
    invoke_lico_cli(&["targets", "scan"], None)
}

fn lane_conversation_list(params: &Value) -> Result<Value, ChannelError> {
    invoke_lico_cli(
        &["conversation", "list", "--stdin-json", "true"],
        Some(params),
    )
}

fn lane_open_or_resume(params: &Value) -> Result<Value, ChannelError> {
    invoke_lico_cli(
        &["conversation", "turn", "open", "--stdin-json", "true"],
        Some(params),
    )
}

fn lane_dispatch(operation: &str, params: &Value) -> Result<Value, ChannelError> {
    let subcommand = match operation {
        "send" | "stream" => "send",
        "steer" => "steer",
        "cancel" => "cancel",
        "cleanup" => "cleanup",
        "capabilities" => "capabilities",
        "open" => "open",
        _ => {
            return Err(ChannelError::new(
                "gateway_lane_dispatch_failed",
                format!("unsupported lane operation: {operation}"),
            ));
        }
    };
    invoke_lico_cli(
        &["conversation", "turn", subcommand, "--stdin-json", "true"],
        Some(params),
    )
    .map_err(|err| ChannelError::new("gateway_lane_dispatch_failed", err.message))
}

fn install_channel_ports() -> Result<(), &'static str> {
    telegram::install_custody()?;
    lane::install(LanePort {
        scan_targets: lane_scan_targets,
        conversation_list: lane_conversation_list,
        open_or_resume: lane_open_or_resume,
        dispatch: lane_dispatch,
    })
}

fn run() -> Result<(), ()> {
    let args = launch::initialize(env::args().skip(1).collect()).map_err(|_| ())?;
    if args.as_slice() == ["--check"] {
        println!(
            r#"{{"ok":true,"schemaVersion":"licoup.telegram-channel-check.v1","channels":["telegram"]}}"#
        );
        return Ok(());
    }
    let api_root = api_root(&args)?;
    install_channel_ports().map_err(|_| ())?;
    let transport = telegram::live_transport(api_root).map_err(|_| ())?;
    let store = telegram::open_bindings().map_err(|_| ())?;
    let result = run_channel_loop(
        transport,
        store,
        RuntimeConfig {
            stop: Arc::new(AtomicBool::new(false)),
            ..RuntimeConfig::default()
        },
    );
    let _ = clear_ready();
    result.map(|_| ()).map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_trusted_api_roots_are_accepted() {
        assert_eq!(api_root(&[]), Ok(None));
        for root in [
            "https://api.telegram.org",
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
        ] {
            assert_eq!(
                api_root(&["--api-root".into(), root.into()]),
                Ok(Some(root))
            );
        }
        for root in [
            "http://api.telegram.org",
            "https://api.telegram.org.invalid",
            "http://127.0.0.1:8080@invalid",
            "http://0.0.0.0:8080",
            "http://127.0.0.1:0",
        ] {
            assert!(api_root(&["--api-root".into(), root.into()]).is_err());
        }
    }
}
