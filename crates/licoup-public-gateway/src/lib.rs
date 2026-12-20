//! LicoUp's optional Subagents service and Telegram channel bindings.
//!
//! Registrar owns the service-neutral MCP engine, framing, authenticated
//! loopback transport and lifecycle. With the `service` feature this host
//! binds them to the Subagents catalog and the public native CLI.
//! [`telegram`] composes the `a4mc-telegram` dialect with token custody and
//! the conversation port in [`lane`].

pub mod lane;
pub mod telegram;
pub mod tool_catalog;
pub use fairliny_registrar::{
    McpApplication, McpApplicationError, McpServerDefinition, McpServerEngine, McpSessionState,
    McpStdioFrame, McpToolCallContext, read_stdio_frame, wire,
};
pub use wire::*;

// MCP sends the roster both as structuredContent and as escaped JSON text.
// Enforce the existing request budget separately from the response frame.
pub const MAX_MCP_FRAME_BYTES: usize = 1024 * 1024;
const MAX_MCP_REQUEST_BYTES: usize = 64 * 1024;

#[cfg(feature = "service")]
pub mod application;
#[cfg(feature = "service")]
pub mod lifecycle;
#[cfg(feature = "service")]
pub mod private_state;

/// Drive a local MCP session on the calling thread. The in-process CLI
/// borrows a non-`Send` stdout lock; Registrar's concurrent stdio driver
/// requires `Write + Send`. Framing and dispatch are Registrar's in both cases.
pub fn serve_stdio<A: McpApplication, R: std::io::BufRead, W: std::io::Write>(
    engine: &McpServerEngine<A>,
    caller: &A::CallerContext,
    mut reader: R,
    mut writer: W,
) -> anyhow::Result<W> {
    let session = McpSessionState::default();
    let limit = engine.definition().max_message_bytes;
    loop {
        let response = match read_stdio_frame(&mut reader, limit.min(MAX_MCP_REQUEST_BYTES)) {
            McpStdioFrame::Eof => return Ok(writer),
            McpStdioFrame::Invalid(response) => Some(response),
            McpStdioFrame::Message(message) => engine.handle(&session, caller, message),
        };
        if let Some(response) = response {
            writer.write_all(&encode_stdio_line(&response, limit)?)?;
            writer.flush()?;
        }
    }
}
