//! Host local-service control bindings for Kilo Code (`kilo serve`).

use super::local_service;
use super::vendor_runtime::serve_openagent::kilo_code;

/// The durable serve owner descriptor force stop reads.
pub(crate) const CONTROL_SPEC: local_service::ServeSpec = kilo_code::CONTROL_SPEC;

/// The serve engine specification this Agent's policy describes.
#[cfg(test)]
pub(crate) fn kilo_serve_spec() -> local_service::ServeSpec {
    kilo_code::service_spec()
}

/// Reach the endpoint's active turn for force stop.
pub(crate) fn cancel(session_id: &str) -> local_service::turn_control::ControlDisposition {
    kilo_code::cancel(session_id)
}

#[cfg(test)]
mod tests;
