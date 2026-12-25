//! Command routing and bulkhead owner for `licoup network`.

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
        &["network", "status"],
        &["devices", "status"],
        "Inspect device enrollment and pairing status",
    ),
    route(
        &["network", "enroll"],
        &["devices", "enroll"],
        "Enroll this device with a Station",
    ),
    route(
        &["network", "sync"],
        &["devices", "sync"],
        "Synchronize paired device state",
    ),
    route(
        &["network", "unpair"],
        &["devices", "unpair"],
        "Unpair a device",
    ),
    route(
        &["network", "pair", "offer"],
        &["devices", "pair", "offer"],
        "Create a pairing offer",
    ),
    route(
        &["network", "pair", "claim"],
        &["devices", "pair", "claim"],
        "Claim a pairing offer",
    ),
    route(
        &["network", "pair", "cancel"],
        &["devices", "pair", "cancel"],
        "Cancel a pairing attempt",
    ),
    route(
        &["network", "message", "send"],
        &["devices", "message", "send"],
        "Send a paired-device message",
    ),
    route(
        &["network", "message", "results"],
        &["devices", "message", "results"],
        "Read paired-device message results",
    ),
    route(
        &["network", "serve"],
        &[],
        "Run the isolated Cordinary station receive loop (`--stdio`)",
    ),
];

pub const fn descriptor() -> DomainDescriptor {
    DomainDescriptor {
        id: DomainId::Network,
        prefix: "network",
        channel: DomainChannel::OneShot,
        default_lock_policy: LockPolicy::None,
        summary: "Cordinary device enrollment, pairing, messaging, and isolated station receive loop.",
        routes: ROUTES,
    }
}

pub fn resolve_canonical(sub_args: &[String]) -> Result<RouteResolution, CommandError> {
    validate_domain_args(&descriptor(), sub_args)
}

pub fn map_legacy(args: &[String]) -> Option<Vec<String>> {
    map_legacy_by_routes(ROUTES, args)
}

pub fn execute_bulkhead<F>(sub_args: &[String], runner: F) -> Result<CommandResponse, CommandError>
where
    F: FnOnce(RouteResolution) -> Result<CommandResponse, CommandError>,
{
    run_with_bulkhead(DomainId::Network, || {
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
    fn maps_devices_to_network_routes() {
        assert_eq!(
            map_legacy(&s(&["devices", "status", "--json"])),
            Some(s(&["network", "status", "--json"]))
        );
        let r = resolve_canonical(&s(&["pair", "offer"])).unwrap();
        assert_eq!(r.legacy_args, s(&["devices", "pair", "offer"]));
    }
}
