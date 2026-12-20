//! Command routing, bulkhead, and channel-isolation policy for `licoup conversation`.

use licoup_cmd_types::{
    CommandError, CommandResponse, DomainChannel, DomainDescriptor, DomainId, LockPolicy,
    RouteResolution, RouteSpec, map_legacy_by_routes, run_with_bulkhead, validate_domain_args,
};

/// Non-conversation domain prefixes that MUST be rejected when sent over
/// `conversation serve --stdio` (`cli.execute`) so unrelated domains can never
/// multiplex onto the conversation pipe.
pub const ISOLATED_NON_CONVERSATION_DOMAINS: &[&str] = &[
    "targets",
    "statistics",
    "gateway",
    "network",
    "extensions",
    "migrate",
    "system",
];

/// Returns the offending non-conversation domain name if `args` attempts to
/// invoke one of the 7 isolated domains over the conversation stdio RPC pipe.
pub fn is_isolated_non_conversation_cli_args(args: &[String]) -> Option<&'static str> {
    let first = args.first()?.as_str();
    ISOLATED_NON_CONVERSATION_DOMAINS
        .iter()
        .copied()
        .find(|domain| *domain == first)
}

const fn route(
    path: &'static [&'static str],
    legacy_path: &'static [&'static str],
    summary: &'static str,
) -> RouteSpec {
    RouteSpec {
        path,
        legacy_path,
        lock_policy: LockPolicy::None,
        summary,
    }
}

pub const ROUTES: &[RouteSpec] = &[
    route(
        &["conversation", "room", "list"],
        &["conversations", "list"],
        "List conversation rooms",
    ),
    route(
        &["conversation", "room", "get"],
        &["conversation", "get"],
        "Get one conversation room",
    ),
    route(
        &["conversation", "room", "execute"],
        &["conversation", "execute"],
        "Execute a conversation room action",
    ),
    route(
        &["conversation", "room", "stream"],
        &["conversations", "stream"],
        "Stream conversation room events",
    ),
    route(
        &["conversation", "room", "append"],
        &["conversations", "append"],
        "Append to a conversation room",
    ),
    route(
        &["conversation", "room", "delete"],
        &["conversations", "delete"],
        "Delete a conversation room",
    ),
    route(
        &["conversation", "execute"],
        &["conversation", "execute"],
        "Execute canonical conversation action",
    ),
    route(
        &["conversation", "list"],
        &["conversation", "list"],
        "List conversations",
    ),
    route(
        &["conversation", "get"],
        &["conversation", "get"],
        "Get one conversation",
    ),
    route(
        &["conversation", "turn", "open"],
        &["agent", "conversation", "open"],
        "Open an agent conversation turn",
    ),
    route(
        &["conversation", "turn", "send"],
        &["agent", "conversation", "send"],
        "Send an agent conversation turn",
    ),
    route(
        &["conversation", "turn", "steer"],
        &["agent", "conversation", "steer"],
        "Steer an active turn",
    ),
    route(
        &["conversation", "turn", "cancel"],
        &["agent", "conversation", "cancel"],
        "Cancel an active turn",
    ),
    route(
        &["conversation", "turn", "capabilities"],
        &["agent", "conversation", "capabilities"],
        "Read turn capabilities",
    ),
    route(
        &["conversation", "turn", "stream"],
        &["agent", "conversation", "stream"],
        "Stream turn events",
    ),
    route(
        &["conversation", "turn", "cleanup"],
        &["agent", "conversation", "cleanup"],
        "Clean up completed turn state",
    ),
    route(
        &["conversation", "subagents", "catalog"],
        &["subagents", "catalog"],
        "List subagent catalog",
    ),
    route(
        &["conversation", "subagents", "execute"],
        &["subagents", "execute"],
        "Execute a subagent",
    ),
    route(
        &["conversation", "mcp", "start"],
        &["mcp", "start"],
        "Start Subagent MCP server",
    ),
    route(
        &["conversation", "mcp", "stop"],
        &["mcp", "stop"],
        "Stop Subagent MCP server",
    ),
    route(
        &["conversation", "mcp", "reload"],
        &["mcp", "reload"],
        "Reload Subagent MCP server",
    ),
    route(
        &["conversation", "mcp", "status"],
        &["mcp", "status"],
        "Inspect Subagent MCP server status",
    ),
    route(
        &["conversation", "mcp", "stdio"],
        &["mcp", "stdio"],
        "Run Subagent MCP over stdio",
    ),
    route(
        &["conversation", "mcp", "http", "preview"],
        &["mcp", "http", "preview"],
        "Preview MCP HTTP request",
    ),
    route(
        &["conversation", "mcp", "http", "execute"],
        &["mcp", "http", "execute"],
        "Execute MCP HTTP request",
    ),
    route(
        &["conversation", "serve"],
        &[],
        "Serve dedicated conversation/Prism/catalog JSON-RPC 2.0 stream (`--stdio`)",
    ),
];

pub const fn descriptor() -> DomainDescriptor {
    DomainDescriptor {
        id: DomainId::Conversation,
        prefix: "conversation",
        channel: DomainChannel::StdioRpc,
        default_lock_policy: LockPolicy::None,
        summary: "Canonical conversations, Prism rooms, turns, subagents, MCP, and dedicated stdio RPC.",
        routes: ROUTES,
    }
}

pub fn resolve_canonical(sub_args: &[String]) -> Result<RouteResolution, CommandError> {
    validate_domain_args(&descriptor(), sub_args)
}

pub fn map_legacy(args: &[String]) -> Option<Vec<String>> {
    // Do not remap canonical `conversation ...` calls.
    if args.first().map(String::as_str) == Some("conversation") {
        return None;
    }
    map_legacy_by_routes(ROUTES, args)
}

pub fn execute_bulkhead<F>(sub_args: &[String], runner: F) -> Result<CommandResponse, CommandError>
where
    F: FnOnce(RouteResolution) -> Result<CommandResponse, CommandError>,
{
    run_with_bulkhead(DomainId::Conversation, || {
        let resolution = resolve_canonical(sub_args)?;
        runner(resolution)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|i| (*i).to_owned()).collect()
    }

    #[test]
    fn isolates_all_seven_non_conversation_domains() {
        for domain in ISOLATED_NON_CONVERSATION_DOMAINS {
            assert_eq!(
                is_isolated_non_conversation_cli_args(&s(&[domain, "status"])),
                Some(*domain)
            );
        }
        assert_eq!(
            is_isolated_non_conversation_cli_args(&s(&["conversation", "list"])),
            None
        );
        assert_eq!(
            is_isolated_non_conversation_cli_args(&s(&["commands"])),
            None
        );
    }
}
