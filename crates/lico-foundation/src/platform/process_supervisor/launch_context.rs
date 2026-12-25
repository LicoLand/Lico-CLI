//! Host-only caller bindings shared by local Agent launchers. The conversation
//! host, not the process environment, authenticates a run reference.

use serde_json::Value;
use std::fmt;
use std::process::Command;

const CONTEXT: [(&str, &str); 5] = [
    ("agentId", "LICO_MCP_CALLER_PROVIDER"),
    ("conversationId", "LICO_MCP_CONVERSATION_ID"),
    ("membershipId", "LICO_MCP_MEMBERSHIP_ID"),
    ("parentDispatchId", "LICO_MCP_PARENT_DISPATCH_ID"),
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
    pub fn environment_keys() -> impl Iterator<Item = &'static str> {
        CONTEXT.into_iter().map(|(_, key)| key)
    }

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
        if !matches!(bindings, [Some(_), Some(_), Some(_), ..])
            || (params.get("parentDispatchId").is_some() && bindings[3].is_none())
            || (lineage && bindings[4].is_none())
        {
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
        command
            .env_remove("LICO_HOME")
            .env_remove("LICO_PORTABLE_DIR")
            .env_remove("LICOUP_HOME")
            .env_remove("LICOUP_PORTABLE_DIR")
            .env_remove("LICO_CLI_BIN")
            .env_remove("LICOUP_CLI_BIN")
            .env_remove("LICOUP_MCP_CALLER_PROVIDER")
            .env_remove("LICOUP_MCP_CONVERSATION_ID")
            .env_remove("LICOUP_MCP_MEMBERSHIP_ID")
            .env_remove("LICOUP_MCP_PARENT_DISPATCH_ID");
        for (key, value) in Self::environment_keys().zip(&self.bindings) {
            if let Some(value) = value {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
    }
}
