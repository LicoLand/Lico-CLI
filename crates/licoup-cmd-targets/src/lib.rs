//! Command routing and bulkhead owner for `licoup targets`.

use licoup_cmd_types::{
    CommandError, CommandResponse, DomainChannel, DomainDescriptor, DomainId, LockPolicy,
    RouteResolution, RouteSpec, map_legacy_by_routes, run_with_bulkhead, strip_trailing_json,
    validate_domain_args,
};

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
        &["targets", "catalog"],
        &["targets", "catalog"],
        "List known target agents",
    ),
    route(
        &["targets", "scan"],
        &["targets", "scan"],
        "Scan available target agents",
    ),
    route(
        &["targets", "inspect"],
        &["targets", "inspect"],
        "Inspect one target agent",
    ),
    route(
        &["targets", "add"],
        &["targets", "add"],
        "Register a custom target agent",
    ),
    route(
        &["targets", "model-selection"],
        &["targets", "model-selection"],
        "Inspect model selection options for a target agent",
    ),
    route(
        &["targets", "adapter", "catalog"],
        &["adapter", "catalog"],
        "List packaged agent adapters",
    ),
    route(
        &["targets", "adapter", "antigravity", "status"],
        &["adapter", "antigravity", "status"],
        "Check Antigravity adapter status",
    ),
    route(
        &["targets", "adapter", "antigravity", "install"],
        &["adapter", "antigravity", "install"],
        "Install Antigravity adapter",
    ),
    route(
        &["targets", "adapter", "antigravity", "uninstall"],
        &["adapter", "antigravity", "uninstall"],
        "Uninstall Antigravity adapter",
    ),
    route(
        &["targets", "adapter", "antigravity", "authorize"],
        &["adapter", "antigravity", "authorize"],
        "Authorize Antigravity adapter",
    ),
    route(
        &["targets", "adapter", "subagent-mcp", "status"],
        &["adapter", "subagent-mcp", "status"],
        "Check Subagent MCP adapter registration status",
    ),
    route(
        &["targets", "adapter", "subagent-mcp", "plan"],
        &["adapter", "subagent-mcp", "plan"],
        "Plan Subagent MCP adapter registration",
    ),
    route(
        &["targets", "adapter", "subagent-mcp", "install"],
        &["adapter", "subagent-mcp", "install"],
        "Install Subagent MCP adapter registration",
    ),
    route(
        &["targets", "skills", "list"],
        &["skill", "list"],
        "List discovered skills",
    ),
    route(
        &["targets", "skills", "get"],
        &["skill", "get"],
        "Read one skill definition",
    ),
    route(
        &["targets", "skills", "delete", "plan"],
        &["skill", "delete", "plan"],
        "Plan skill removal",
    ),
    route(
        &["targets", "skills", "delete", "apply"],
        &["skill", "delete", "apply"],
        "Apply skill removal",
    ),
    route(
        &["targets", "skills", "visibility", "set"],
        &["skill", "visibility", "set"],
        "Update skill visibility",
    ),
    route(
        &["targets", "hub", "catalog"],
        &["agent-hub", "catalog"],
        "Browse Agent Hub catalog",
    ),
    route(
        &["targets", "hub", "plan"],
        &["agent-hub", "plan"],
        "Plan Agent Hub action",
    ),
    route(
        &["targets", "hub", "apply"],
        &["agent-hub", "apply"],
        "Apply Agent Hub action",
    ),
    route(
        &["targets", "pair", "list"],
        &["agents", "pair", "list"],
        "List agent pairings",
    ),
    route(
        &["targets", "pair", "request"],
        &["agents", "pair", "request"],
        "Request an agent pairing",
    ),
    route(
        &["targets", "pair", "approve"],
        &["agents", "pair", "approve"],
        "Approve an agent pairing",
    ),
    route(
        &["targets", "pair", "revoke"],
        &["agents", "pair", "revoke"],
        "Revoke an agent pairing",
    ),
    route(
        &["targets", "opencode-serve", "ensure"],
        &["opencode-serve", "ensure"],
        "Ensure opencode-serve is running",
    ),
    route(
        &["targets", "opencode-serve", "start"],
        &["opencode-serve", "start"],
        "Start opencode-serve",
    ),
    route(
        &["targets", "opencode-serve", "stop"],
        &["opencode-serve", "stop"],
        "Stop opencode-serve",
    ),
    route(
        &["targets", "opencode-serve", "restart"],
        &["opencode-serve", "restart"],
        "Restart opencode-serve",
    ),
    route(
        &["targets", "opencode-serve", "status"],
        &["opencode-serve", "status"],
        "Inspect opencode-serve status",
    ),
];

pub const fn descriptor() -> DomainDescriptor {
    DomainDescriptor {
        id: DomainId::Targets,
        prefix: "targets",
        channel: DomainChannel::OneShot,
        default_lock_policy: LockPolicy::None,
        summary: "Target agents, adapters, skills, hub, pairings, and opencode-serve management.",
        routes: ROUTES,
    }
}

/// Resolve arguments after `targets` to a validated route and legacy argv.
pub fn resolve_canonical(sub_args: &[String]) -> Result<RouteResolution, CommandError> {
    let (trimmed, _json) = strip_trailing_json(sub_args);
    // Support dynamic `targets adapter <agent> status|install|uninstall|authorize`.
    if trimmed.len() >= 3
        && trimmed[0] == "adapter"
        && trimmed[1] != "catalog"
        && trimmed[1] != "subagent-mcp"
        && matches!(
            trimmed[2].as_str(),
            "status" | "install" | "uninstall" | "authorize"
        )
    {
        let mut canonical_args = vec!["targets".to_owned()];
        canonical_args.extend(trimmed.iter().cloned());
        let legacy_args = trimmed.to_vec();
        return Ok(RouteResolution {
            domain: DomainId::Targets,
            canonical_args,
            legacy_args,
            lock_policy: LockPolicy::None,
        });
    }
    validate_domain_args(&descriptor(), sub_args)
}

/// Map legacy CLI argv (e.g. `adapter catalog`, `skill list`, `agent-hub catalog`)
/// into canonical `targets ...` argv.
pub fn map_legacy(args: &[String]) -> Option<Vec<String>> {
    // Avoid remapping canonical `targets ...` calls onto themselves.
    if args.first().map(String::as_str) == Some("targets") {
        return None;
    }
    // Keep `skill usage ...` under `statistics`.
    if args.len() >= 2 && args[0] == "skill" && args[1] == "usage" {
        return None;
    }
    let (trimmed, has_json) = strip_trailing_json(args);
    if trimmed.len() >= 3
        && trimmed[0] == "adapter"
        && trimmed[1] != "catalog"
        && trimmed[1] != "subagent-mcp"
        && matches!(
            trimmed[2].as_str(),
            "status" | "install" | "uninstall" | "authorize"
        )
    {
        let mut out = vec!["targets".to_owned()];
        out.extend(trimmed.iter().cloned());
        if has_json {
            out.push("--json".to_owned());
        }
        return Some(out);
    }
    map_legacy_by_routes(ROUTES, args)
}

/// Validate and invoke `runner` inside the `targets` panic bulkhead.
pub fn execute_bulkhead<F>(sub_args: &[String], runner: F) -> Result<CommandResponse, CommandError>
where
    F: FnOnce(RouteResolution) -> Result<CommandResponse, CommandError>,
{
    run_with_bulkhead(DomainId::Targets, || {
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
    fn resolves_static_and_dynamic_targets_routes() {
        let r = resolve_canonical(&s(&["skills", "list"])).unwrap();
        assert_eq!(r.legacy_args, s(&["skill", "list"]));
        let r = resolve_canonical(&s(&["adapter", "codex", "status"])).unwrap();
        assert_eq!(r.legacy_args, s(&["adapter", "codex", "status"]));
        assert_eq!(
            map_legacy(&s(&["agent-hub", "catalog", "--json"])),
            Some(s(&["targets", "hub", "catalog", "--json"]))
        );
        assert_eq!(map_legacy(&s(&["skill", "usage", "scan"])), None);
    }
}
