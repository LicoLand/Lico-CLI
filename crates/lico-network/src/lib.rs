//! L2 Cordinary device network, pairing, mailbox receive loop, gateway
//! runtime facade, and Telegram channel lifecycle for Lico.

pub mod devices;
pub mod gateway_runtime;
pub mod telegram_channel_service;

use anyhow::Result;
use serde_json::json;
use std::io::{self, BufRead, Write};

/// Run the isolated Cordinary station receive loop over stdio until EOF or stop.
pub fn serve_stdio() -> Result<()> {
    let receive_loop = devices::host::start();
    let ready = json!({
        "ok": true,
        "domain": "network",
        "action": "serve",
        "enrolled": receive_loop.is_some(),
    });
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{}", serde_json::to_string(&ready)?)?;
    stdout.flush()?;
    let stdin = io::stdin();
    let mut buf = String::new();
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        if line.trim() == "stop" || line.trim() == "shutdown" {
            break;
        }
        buf.clear();
    }
    drop(receive_loop);
    Ok(())
}
