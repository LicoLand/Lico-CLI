//! Command routing and bulkhead owner for `licoup gateway`.

use licoup_cmd_types::{
    CommandError, CommandResponse, DomainChannel, DomainDescriptor, DomainId, LockPolicy,
    RouteResolution, RouteSpec, map_legacy_by_routes, run_with_bulkhead, validate_domain_args,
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
        &["gateway", "llm", "status"],
        &["gateway", "service", "status"],
        "LLM gateway status",
    ),
    route(
        &["gateway", "llm", "start"],
        &["gateway", "service", "start"],
        "Start LLM gateway",
    ),
    route(
        &["gateway", "llm", "stop"],
        &["gateway", "service", "stop"],
        "Stop LLM gateway",
    ),
    route(
        &["gateway", "llm", "initialize"],
        &["gateway", "service", "initialize"],
        "Initialize LLM gateway configuration",
    ),
    route(
        &["gateway", "llm", "usage"],
        &["gateway", "service", "usage"],
        "LLM gateway usage summary",
    ),
    route(
        &["gateway", "llm", "run"],
        &["gateway", "run"],
        "Run LLM gateway daemon process",
    ),
    route(
        &["gateway", "llm", "client-token"],
        &["gateway", "client-token"],
        "Issue or read LLM gateway client token",
    ),
    route(
        &["gateway", "llm", "inventory-reload"],
        &["gateway", "inventory", "reload"],
        "Reload LLM gateway readiness inventory",
    ),
    route(
        &["gateway", "llm", "autostart", "status"],
        &["gateway", "service", "autostart", "status"],
        "LLM gateway autostart status",
    ),
    route(
        &["gateway", "llm", "autostart", "enable"],
        &["gateway", "service", "autostart", "enable"],
        "Enable LLM gateway autostart",
    ),
    route(
        &["gateway", "llm", "autostart", "disable"],
        &["gateway", "service", "autostart", "disable"],
        "Disable LLM gateway autostart",
    ),
    route(
        &["gateway", "llm", "help"],
        &["gateway", "help"],
        "Show LLM gateway help",
    ),
    route(
        &["gateway", "credentials", "status"],
        &["llm-gateway", "credentials", "status"],
        "Credential vault status",
    ),
    route(
        &["gateway", "credentials", "list"],
        &["llm-gateway", "credentials", "list"],
        "List gateway credentials",
    ),
    route(
        &["gateway", "credentials", "migrate"],
        &["llm-gateway", "credentials", "migrate"],
        "Migrate gateway credentials",
    ),
    route(
        &["gateway", "credentials", "authorize"],
        &["llm-gateway", "credentials", "authorize"],
        "Authorize credential access",
    ),
    route(
        &["gateway", "credentials", "clear"],
        &["llm-gateway", "credentials", "clear"],
        "Clear gateway credentials",
    ),
    route(
        &["gateway", "credentials", "create"],
        &["llm-gateway", "credentials", "create"],
        "Create a gateway credential",
    ),
    route(
        &["gateway", "credentials", "delete"],
        &["llm-gateway", "credentials", "delete"],
        "Delete a gateway credential",
    ),
    route(
        &["gateway", "credentials", "lease"],
        &["llm-gateway", "credentials", "lease"],
        "Lease a gateway credential",
    ),
    route(
        &["gateway", "credentials", "update"],
        &["llm-gateway", "credentials", "update"],
        "Update a gateway credential",
    ),
    route(
        &["gateway", "agent-config", "plan"],
        &["llm-gateway", "agent-config", "plan"],
        "Plan agent gateway configuration",
    ),
    route(
        &["gateway", "agent-config", "apply"],
        &["llm-gateway", "agent-config", "apply"],
        "Apply agent gateway configuration",
    ),
    route(
        &["gateway", "channel", "status"],
        &["gateway", "channel", "status"],
        "Messaging channel status",
    ),
    route(
        &["gateway", "channel", "telegram", "credentials", "status"],
        &["gateway", "channel", "telegram", "credentials", "status"],
        "Telegram credential status",
    ),
    route(
        &["gateway", "channel", "telegram", "credentials", "set"],
        &["gateway", "channel", "telegram", "credentials", "set"],
        "Set Telegram credentials",
    ),
    route(
        &["gateway", "channel", "telegram", "credentials", "clear"],
        &["gateway", "channel", "telegram", "credentials", "clear"],
        "Clear Telegram credentials",
    ),
    route(
        &["gateway", "channel", "telegram", "pairing", "list"],
        &["gateway", "channel", "telegram", "pairing", "list"],
        "List Telegram pairings",
    ),
    route(
        &["gateway", "channel", "telegram", "pairing", "approve"],
        &["gateway", "channel", "telegram", "pairing", "approve"],
        "Approve Telegram pairing",
    ),
    route(
        &["gateway", "channel", "telegram", "pairing", "revoke"],
        &["gateway", "channel", "telegram", "pairing", "revoke"],
        "Revoke Telegram pairing",
    ),
    route(
        &["gateway", "channel", "telegram", "service", "status"],
        &["gateway", "channel", "telegram", "service", "status"],
        "Telegram channel service status",
    ),
    route(
        &["gateway", "channel", "telegram", "service", "start"],
        &["gateway", "channel", "telegram", "service", "start"],
        "Start Telegram channel service",
    ),
    route(
        &["gateway", "channel", "telegram", "service", "stop"],
        &["gateway", "channel", "telegram", "service", "stop"],
        "Stop Telegram channel service",
    ),
];

pub const fn descriptor() -> DomainDescriptor {
    DomainDescriptor {
        id: DomainId::Gateway,
        prefix: "gateway",
        channel: DomainChannel::OneShot,
        default_lock_policy: LockPolicy::None,
        summary: "LLM gateway service, credentials, agent config, and messaging channels.",
        routes: ROUTES,
    }
}

pub fn resolve_canonical(sub_args: &[String]) -> Result<RouteResolution, CommandError> {
    validate_domain_args(&descriptor(), sub_args)
}

pub fn map_legacy(args: &[String]) -> Option<Vec<String>> {
    // Do not remap `gateway channel ...` onto itself.
    if args.len() >= 2 && args[0] == "gateway" && args[1] == "channel" {
        return None;
    }
    map_legacy_by_routes(ROUTES, args)
}

pub fn execute_bulkhead<F>(sub_args: &[String], runner: F) -> Result<CommandResponse, CommandError>
where
    F: FnOnce(RouteResolution) -> Result<CommandResponse, CommandError>,
{
    run_with_bulkhead(DomainId::Gateway, || {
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
    fn resolves_gateway_llm_and_credentials_routes() {
        let r = resolve_canonical(&s(&["llm", "status"])).unwrap();
        assert_eq!(r.legacy_args, s(&["gateway", "service", "status"]));
        let r = resolve_canonical(&s(&["credentials", "list"])).unwrap();
        assert_eq!(r.legacy_args, s(&["llm-gateway", "credentials", "list"]));
        assert_eq!(
            map_legacy(&s(&["llm-gateway", "agent-config", "plan"])),
            Some(s(&["gateway", "agent-config", "plan"]))
        );
    }
}
