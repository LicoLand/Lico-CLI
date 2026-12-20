//! Command routing and bulkhead owner for `licoup statistics`.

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
        &["statistics", "token", "usage", "scan"],
        &["agent-usage", "scan"],
        "Scan local token usage records",
    ),
    route(
        &["statistics", "token", "usage", "report"],
        &["agent-usage", "report"],
        "Report aggregated token usage",
    ),
    route(
        &["statistics", "skill", "usage", "scan"],
        &["skill", "usage", "scan"],
        "Scan local skill usage records",
    ),
    route(
        &["statistics", "skill", "usage", "report"],
        &["skill", "usage", "report"],
        "Report aggregated skill usage",
    ),
    route(
        &["statistics", "resource", "usage", "scan"],
        &["resource-usage", "scan"],
        "Scan resource usage snapshot",
    ),
    route(
        &["statistics", "quota", "snapshot"],
        &["provider-quota", "snapshot"],
        "Capture provider quota snapshot",
    ),
    route(
        &["statistics", "models", "read"],
        &["model-registry", "read"],
        "Read cached model registry",
    ),
    route(
        &["statistics", "models", "refresh"],
        &["model-registry", "refresh"],
        "Refresh cached model registry",
    ),
];

pub const fn descriptor() -> DomainDescriptor {
    DomainDescriptor {
        id: DomainId::Statistics,
        prefix: "statistics",
        channel: DomainChannel::OneShot,
        default_lock_policy: LockPolicy::None,
        summary: "Token usage, skill usage, resource usage, provider quotas, and model registry.",
        routes: ROUTES,
    }
}

pub fn resolve_canonical(sub_args: &[String]) -> Result<RouteResolution, CommandError> {
    validate_domain_args(&descriptor(), sub_args)
}

pub fn map_legacy(args: &[String]) -> Option<Vec<String>> {
    if args.len() >= 2 && args[0] == "resource" && args[1] == "scan" {
        let mut out = vec![
            "statistics".to_owned(),
            "resource".to_owned(),
            "usage".to_owned(),
            "scan".to_owned(),
        ];
        out.extend(args[2..].iter().cloned());
        return Some(out);
    }
    map_legacy_by_routes(ROUTES, args)
}

pub fn execute_bulkhead<F>(sub_args: &[String], runner: F) -> Result<CommandResponse, CommandError>
where
    F: FnOnce(RouteResolution) -> Result<CommandResponse, CommandError>,
{
    run_with_bulkhead(DomainId::Statistics, || {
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
    fn maps_legacy_statistics_routes() {
        assert_eq!(
            map_legacy(&s(&["agent-usage", "report", "--json"])),
            Some(s(&["statistics", "token", "usage", "report", "--json"]))
        );
        let r = resolve_canonical(&s(&["quota", "snapshot"])).unwrap();
        assert_eq!(r.legacy_args, s(&["provider-quota", "snapshot"]));
    }
}
