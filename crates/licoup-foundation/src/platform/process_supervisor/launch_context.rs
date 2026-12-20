//! Host-only caller bindings shared by local Agent launchers. The conversation
//! host, not the process environment, authenticates a run reference.

use serde_json::Value;
use std::process::Command;
use std::{fmt, io};

const CONTEXT: [(&str, &str); 5] = [
    ("agentId", "LICOUP_MCP_CALLER_PROVIDER"),
    ("conversationId", "LICOUP_MCP_CONVERSATION_ID"),
    ("membershipId", "LICOUP_MCP_MEMBERSHIP_ID"),
    ("parentDispatchId", "LICOUP_MCP_PARENT_DISPATCH_ID"),
    ("prismRunLineage", "PRISM_RUN_LINEAGE"),
];

#[derive(Clone, Default, Eq, Hash, PartialEq)]
pub struct McpLaunchScope {
    bindings: [Option<String>; CONTEXT.len()],
    isolated: bool,
}

impl fmt::Debug for McpLaunchScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpLaunchScope")
            .field("isolated", &self.isolated)
            .finish_non_exhaustive()
    }
}

impl McpLaunchScope {
    pub fn from_params(params: &Value) -> Self {
        let mut bindings = CONTEXT.map(|(field, _)| {
            params
                .get(field)
                .and_then(Value::as_str)
                .filter(|value| {
                    !value.is_empty()
                        && value.len() <= 256
                        && value.bytes().all(|byte| {
                            byte.is_ascii_alphanumeric()
                                || matches!(byte, b':' | b'.' | b'_' | b'-')
                        })
                })
                .map(str::to_owned)
        });
        let lineage = params.get("prismRunLineage").is_some();
        // An incomplete delegated binding must not downgrade to an Assistant launch.
        if lineage && !matches!(bindings, [Some(_), Some(_), Some(_), _, Some(_)]) {
            bindings.fill(None);
        }
        Self {
            bindings,
            isolated: lineage || params.get("prismGoverned").and_then(Value::as_bool) == Some(true),
        }
    }

    pub fn isolated(&self) -> bool {
        self.isolated
    }

    pub fn apply(&self, command: &mut Command) {
        for ((_, key), value) in CONTEXT.into_iter().zip(&self.bindings) {
            if let Some(value) = value {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
    }

    pub fn apply_local(&self, command: &mut Command) -> io::Result<()> {
        self.apply(command);
        if matches!(self.bindings, [Some(_), Some(_), Some(_), ..]) {
            let root = crate::platform::paths::portable_data_dir_read_only()
                .map_err(|_| io::Error::other("cannot resolve selected LicoUp data root"))?;
            command
                .env("LICOUP_HOME", &root)
                .env("LICOUP_PORTABLE_DIR", root);
        }
        Ok(())
    }
}
