//! Stable composition root for bounded native-agent SQLite history parsing.

pub(super) mod codec;
mod composition;
mod fallback;

pub(crate) use composition::{
    CopilotChatSessionsReadError, copilot_chat_sessions_document, parse_sqlite_sessions,
};

#[cfg(test)]
mod tests;
