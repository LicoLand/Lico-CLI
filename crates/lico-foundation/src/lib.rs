//! Shared low-level utilities used directly by the client crates.

pub mod core;
pub mod platform;
pub mod upstream_endpoints;

#[cfg(test)]
#[path = "../resource_schema.rs"]
mod resource_schema;
