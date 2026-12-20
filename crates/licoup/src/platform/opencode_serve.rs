//! OpenCode headless serve facade.
//!
//! Wire framing, readiness, and endpoint policy live in `a4aa_opencode` and
//! `a4aa::proto::openagent_serve`; this facade binds the host's local-service
//! serve engine onto `a4aa_opencode::SERVE_SPEC` ([`policy`]).

mod policy;

use anyhow::Result;
use serde_json::Value;

use super::local_service;

pub use super::local_service::ServeEndpoint;

/// The durable serve owner descriptor used by force-stop control. Control
/// reads the same state and pid records this owner writes.
pub(in crate::platform) const CONTROL_SPEC: super::local_service::ServeSpec = policy::SPEC;
/// The port this Agent's endpoint prefers, read from the package that owns it.
pub const DEFAULT_PORT: u16 = a4aa_opencode::SERVE_SPEC.default_port;

pub fn ensure(params: &Value) -> Result<Value> {
    local_service::serve::ensure(policy::SPEC, params)
}

pub fn start(params: &Value) -> Result<Value> {
    local_service::serve::start(policy::SPEC, params)
}

pub fn restart(params: &Value) -> Result<Value> {
    local_service::serve::restart(policy::SPEC, params)
}

pub fn stop(_params: &Value) -> Result<Value> {
    local_service::serve::stop(policy::SPEC)
}

pub fn status(_params: &Value) -> Result<Value> {
    local_service::serve::status(policy::SPEC)
}

pub fn ensure_attach_endpoint(executable: &str) -> Result<ServeEndpoint> {
    local_service::serve::ensure_attach_endpoint(policy::SPEC, executable)
}

pub fn select_available_port(preferred: u16) -> Result<u16> {
    local_service::serve::select_available_port(policy::SPEC, preferred)
}

pub fn select_available_port_with<F>(preferred: u16, is_bindable: F) -> Result<u16>
where
    F: Fn(u16) -> bool,
{
    local_service::serve::select_available_port_with(policy::SPEC, preferred, is_bindable)
}

pub fn is_reserved_conflict_port(port: u16) -> bool {
    local_service::serve::is_reserved_port(policy::SPEC, port)
}

#[cfg(test)]
pub(super) fn get_json(url: &str) -> std::result::Result<Value, local_service::http::HttpFailure> {
    local_service::http::get_json(url, std::time::Duration::from_secs(5))
}

#[cfg(test)]
mod tests;
