//! Canonical route specification for `lico extensions`.

use crate::domains::{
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
        &["extensions", "market", "source", "add"],
        &["market", "source-add"],
        "Register or update a Marketplace catalog source",
    ),
    route(
        &["extensions", "market", "source", "list"],
        &["market", "source-list"],
        "List configured Marketplace catalog sources",
    ),
    route(
        &["extensions", "market", "refresh"],
        &["market", "refresh"],
        "Fetch, verify, and cache configured Marketplace catalogs",
    ),
    route(
        &["extensions", "market", "list"],
        &["market", "list"],
        "List plugins in cached Marketplace catalogs",
    ),
    route(
        &["extensions", "market", "search"],
        &["market", "search"],
        "Search cached Marketplace catalogs",
    ),
    route(
        &["extensions", "market", "info"],
        &["market", "info"],
        "Show Marketplace metadata and local install state for a plugin",
    ),
    route(
        &["extensions", "market", "install"],
        &["market", "install"],
        "Install a Marketplace plugin into an isolated Restricted sandbox",
    ),
    route(
        &["extensions", "market", "update"],
        &["market", "update"],
        "Update one or all Marketplace plugins with C14 capability-delta gating",
    ),
    route(
        &["extensions", "rollback"],
        &["market", "rollback"],
        "Roll back a Marketplace plugin to its retained previous generation",
    ),
    route(
        &["extensions", "uninstall"],
        &["market", "uninstall"],
        "Uninstall a Marketplace plugin",
    ),
    route(
        &["extensions", "package", "catalog"],
        &["package", "catalog"],
        "List extension packages",
    ),
    route(
        &["extensions", "package", "install-plan"],
        &["package", "install-plan"],
        "Plan package installation",
    ),
    route(
        &["extensions", "package", "install-confirm"],
        &["package", "install-confirm"],
        "Confirm package installation",
    ),
    route(
        &["extensions", "package", "install-apply"],
        &["package", "install-apply"],
        "Apply package installation",
    ),
    route(
        &["extensions", "package", "import"],
        &["package", "import"],
        "Import a local extension package",
    ),
    route(
        &["extensions", "package", "enable"],
        &["package", "enable"],
        "Enable an installed package",
    ),
    route(
        &["extensions", "package", "disable"],
        &["package", "disable"],
        "Disable an installed package",
    ),
    route(
        &["extensions", "package", "uninstall-preview"],
        &["package", "uninstall-preview"],
        "Preview package uninstall",
    ),
    route(
        &["extensions", "package", "uninstall-drain"],
        &["package", "uninstall-drain"],
        "Drain package before uninstall",
    ),
    route(
        &["extensions", "package", "uninstall-collect"],
        &["package", "uninstall-collect"],
        "Collect uninstalled package artifacts",
    ),
    route(
        &["extensions", "package", "recover"],
        &["package", "recover"],
        "Recover a package journal",
    ),
    route(
        &["extensions", "package", "update-preview"],
        &["package", "update-preview"],
        "Preview package update",
    ),
    route(
        &["extensions", "package", "update-apply"],
        &["package", "update-apply"],
        "Apply package update",
    ),
    route(
        &["extensions", "package", "activate"],
        &["package", "activate"],
        "Activate a package generation",
    ),
    route(
        &["extensions", "package", "resource-select"],
        &["package", "resource-select"],
        "Select package resource",
    ),
    route(
        &["extensions", "ui", "catalog"],
        &["extension-host", "ui-catalog"],
        "List extension UI surfaces",
    ),
    route(
        &["extensions", "ui", "open"],
        &["extension-host", "ui-open"],
        "Open an extension UI surface",
    ),
    route(
        &["extensions", "ui", "action"],
        &["extension-host", "ui-action"],
        "Invoke an extension UI action",
    ),
    route(
        &["extensions", "ui", "permission-decide"],
        &["extension-host", "permission-decide"],
        "Decide an extension permission prompt",
    ),
    route(
        &["extensions", "host", "serve"],
        &["extension-host", "serve"],
        "Serve extension host",
    ),
    route(
        &["extensions", "host", "collaboration-runs"],
        &["extension-host", "collaboration-runs"],
        "Inspect collaboration runs",
    ),
    route(
        &["extensions", "collaboration", "status"],
        &["collaboration", "status"],
        "Collaboration status",
    ),
    route(
        &["extensions", "collaboration", "runner-trust", "import"],
        &["collaboration", "runner-trust", "import"],
        "Import runner trust",
    ),
    route(
        &["extensions", "collaboration", "runner-trust", "remove"],
        &["collaboration", "runner-trust", "remove"],
        "Remove runner trust",
    ),
    route(
        &["extensions", "collaboration", "enable"],
        &["collaboration", "enable"],
        "Enable collaboration",
    ),
    route(
        &["extensions", "collaboration", "install", "plan"],
        &["collaboration", "install", "plan"],
        "Plan collaboration install",
    ),
    route(
        &["extensions", "collaboration", "install", "apply"],
        &["collaboration", "install", "apply"],
        "Apply collaboration install",
    ),
    route(
        &["extensions", "collaboration", "install", "cancel"],
        &["collaboration", "install", "cancel"],
        "Cancel collaboration install",
    ),
    route(
        &["extensions", "collaboration", "workflow", "catalog"],
        &["collaboration", "workflow", "catalog"],
        "List collaboration workflows",
    ),
    route(
        &[
            "extensions",
            "collaboration",
            "workflow",
            "local-deployment",
            "plan",
        ],
        &["collaboration", "workflow", "local-deployment", "plan"],
        "Plan local workflow deployment",
    ),
    route(
        &[
            "extensions",
            "collaboration",
            "workflow",
            "local-deployment",
            "apply",
        ],
        &["collaboration", "workflow", "local-deployment", "apply"],
        "Apply local workflow deployment",
    ),
    route(
        &[
            "extensions",
            "collaboration",
            "workflow",
            "mcp-install",
            "plan",
        ],
        &["collaboration", "workflow", "mcp-install", "plan"],
        "Plan workflow MCP install",
    ),
    route(
        &[
            "extensions",
            "collaboration",
            "workflow",
            "mcp-install",
            "apply",
        ],
        &["collaboration", "workflow", "mcp-install", "apply"],
        "Apply workflow MCP install",
    ),
    route(
        &["extensions", "collaboration", "workflow", "cancel"],
        &["collaboration", "workflow", "cancel"],
        "Cancel workflow operation",
    ),
    route(
        &["extensions", "collaboration", "local-server", "status"],
        &["collaboration", "local-server", "status"],
        "Collaboration local server status",
    ),
    route(
        &["extensions", "collaboration", "local-server", "start"],
        &["collaboration", "local-server", "start"],
        "Start collaboration local server",
    ),
    route(
        &["extensions", "collaboration", "local-server", "stop"],
        &["collaboration", "local-server", "stop"],
        "Stop collaboration local server",
    ),
    route(
        &["extensions", "collaboration", "local-server", "uninstall"],
        &["collaboration", "local-server", "uninstall"],
        "Uninstall collaboration local server",
    ),
    route(
        &["extensions", "collaboration", "disable"],
        &["collaboration", "disable"],
        "Disable collaboration",
    ),
    route(
        &["extensions", "collaboration", "cleanup"],
        &["collaboration", "cleanup"],
        "Clean up collaboration state",
    ),
    route(
        &["extensions", "collaboration", "uninstall"],
        &["collaboration", "uninstall"],
        "Uninstall optional collaboration component",
    ),
];

pub const fn descriptor() -> DomainDescriptor {
    DomainDescriptor {
        id: DomainId::Extensions,
        prefix: "extensions",
        channel: DomainChannel::OneShot,
        default_lock_policy: LockPolicy::None,
        summary: "Extension packages, UI surfaces, extension host, and collaboration workflows.",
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
    run_with_bulkhead(DomainId::Extensions, || {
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
    fn resolves_extension_routes() {
        let r = resolve_canonical(&s(&["ui", "catalog"])).unwrap();
        assert_eq!(r.legacy_args, s(&["extension-host", "ui-catalog"]));
        assert_eq!(
            map_legacy(&s(&["package", "catalog", "--json"])),
            Some(s(&["extensions", "package", "catalog", "--json"]))
        );
    }
}
