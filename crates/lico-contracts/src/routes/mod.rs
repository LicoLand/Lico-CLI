//! Canonical 8-domain route tables, descriptors, and legacy mapping.

pub mod conversation;
pub mod extensions;
pub mod gateway;
pub mod migrate;
pub mod network;
pub mod statistics;
pub mod system;
pub mod targets;

pub use conversation::{ISOLATED_NON_CONVERSATION_DOMAINS, is_isolated_non_conversation_cli_args};

use crate::domains::{CommandError, CommandResponse, DomainDescriptor, DomainId, RouteResolution};

/// Return all 8 canonical domain descriptors in catalog order.
pub fn domain_catalog() -> Vec<DomainDescriptor> {
    vec![
        targets::descriptor(),
        statistics::descriptor(),
        gateway::descriptor(),
        network::descriptor(),
        extensions::descriptor(),
        conversation::descriptor(),
        migrate::descriptor(),
        system::descriptor(),
    ]
}

/// Look up one domain descriptor by identifier.
pub fn find_domain_descriptor(id: DomainId) -> DomainDescriptor {
    match id {
        DomainId::Targets => targets::descriptor(),
        DomainId::Statistics => statistics::descriptor(),
        DomainId::Gateway => gateway::descriptor(),
        DomainId::Network => network::descriptor(),
        DomainId::Extensions => extensions::descriptor(),
        DomainId::Conversation => conversation::descriptor(),
        DomainId::Migrate => migrate::descriptor(),
        DomainId::System => system::descriptor(),
    }
}

/// Resolve canonical domain sub-arguments (arguments after `argv[1]`).
pub fn resolve_domain(id: DomainId, sub_args: &[String]) -> Result<RouteResolution, CommandError> {
    match id {
        DomainId::Targets => targets::resolve_canonical(sub_args),
        DomainId::Statistics => statistics::resolve_canonical(sub_args),
        DomainId::Gateway => gateway::resolve_canonical(sub_args),
        DomainId::Network => network::resolve_canonical(sub_args),
        DomainId::Extensions => extensions::resolve_canonical(sub_args),
        DomainId::Conversation => conversation::resolve_canonical(sub_args),
        DomainId::Migrate => migrate::resolve_canonical(sub_args),
        DomainId::System => system::resolve_canonical(sub_args),
    }
}

/// Execute a domain command handler inside its panic bulkhead.
pub fn execute_domain_bulkhead<F>(
    id: DomainId,
    sub_args: &[String],
    runner: F,
) -> Result<CommandResponse, CommandError>
where
    F: FnOnce(RouteResolution) -> Result<CommandResponse, CommandError>,
{
    match id {
        DomainId::Targets => targets::execute_bulkhead(sub_args, runner),
        DomainId::Statistics => statistics::execute_bulkhead(sub_args, runner),
        DomainId::Gateway => gateway::execute_bulkhead(sub_args, runner),
        DomainId::Network => network::execute_bulkhead(sub_args, runner),
        DomainId::Extensions => extensions::execute_bulkhead(sub_args, runner),
        DomainId::Conversation => conversation::execute_bulkhead(sub_args, runner),
        DomainId::Migrate => migrate::execute_bulkhead(sub_args, runner),
        DomainId::System => system::execute_bulkhead(sub_args, runner),
    }
}

/// Map a legacy argv invocation to its canonical 8-domain form if recognized.
pub fn map_legacy_command(args: &[String]) -> Option<Vec<String>> {
    targets::map_legacy(args)
        .or_else(|| statistics::map_legacy(args))
        .or_else(|| gateway::map_legacy(args))
        .or_else(|| network::map_legacy(args))
        .or_else(|| extensions::map_legacy(args))
        .or_else(|| conversation::map_legacy(args))
        .or_else(|| system::map_legacy(args))
}
