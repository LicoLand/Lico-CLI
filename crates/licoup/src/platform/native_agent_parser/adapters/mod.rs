//! The fourteen per-Agent parsers this host composes, and the parser set it
//! injects into the adapter SDK.
//!
//! `licoup-agent-adapter-sdk` owns the shared half — the byte-line ingress
//! contract, the adapter declaration, the transition vocabulary, the framing
//! and envelope helpers, the driver registry and the registry lookup. This tree
//! owns the composition that names all fourteen and hands them to the SDK
//! through `AdapterParserSet`, backed by `a4aa` / `acop` protocol reducers via
//! `crate::platform::vendor_runtime` (and `licoup-agent-lico-agent` for the
//! first-party Lico Agent runtime).

#[cfg(test)]
pub(in crate::platform) use crate::platform::vendor_runtime::serve_openagent::opencode;

use crate::platform::vendor_runtime;
use licoup_agent_adapter_sdk::port::{AdapterParserSet, ParserRegistration};

/// The adapter declarations this host's fourteen Agent parsers report, in
/// `RuntimeAdapter` order.
pub(in crate::platform) static REGISTRATIONS: [ParserRegistration; 14] = [
    vendor_runtime::antigravity::REGISTRATION,
    vendor_runtime::claude_code::REGISTRATION,
    vendor_runtime::codex::REGISTRATION,
    vendor_runtime::acp_standard::copilot::REGISTRATION,
    vendor_runtime::gateways::hermes::REGISTRATION,
    vendor_runtime::serve_openagent::kilo_code::REGISTRATION,
    vendor_runtime::acp_standard::kimi_code::REGISTRATION,
    vendor_runtime::gateways::openclaw::REGISTRATION,
    vendor_runtime::serve_openagent::opencode::REGISTRATION,
    vendor_runtime::pi::REGISTRATION,
    licoup_agent_lico_agent::registration::REGISTRATION,
    vendor_runtime::deepseek_harness::REGISTRATION,
    vendor_runtime::acp_standard::devin::REGISTRATION,
    vendor_runtime::acp_standard::factory::REGISTRATION,
];

/// The parser registrations this host injects into the adapter SDK.
pub(in crate::platform) fn registrations() -> &'static [ParserRegistration] {
    &REGISTRATIONS
}

/// The parser set this host composes for production: every per-Agent parser it
/// holds, and no replay arm.
///
/// The replay harness is a test surface, so the arms are compiled only for the
/// test build (see `replay::replay_parser_set`), and a production reader of
/// `AdapterParserSet::replay_for` gets the fail-closed answer rather than an
/// arm this build does not carry.
pub(in crate::platform) const fn parser_set() -> AdapterParserSet {
    AdapterParserSet {
        registrations,
        ..AdapterParserSet::unavailable()
    }
}
