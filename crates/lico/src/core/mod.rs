// The full data-root archive owner lives in `lico-foundation`; `licoup migrate`
// reaches it through this re-export at the path it uses.
pub use lico_foundation::core::full_data_root_archive;
// The safe-archive extraction owner lives in `lico-foundation`; the host's
// package restore reaches it at the crate-root path it always used.
pub use lico_foundation::core::safe_archive;

// Linux currently exposes the portable contract without a native authorized-record backend.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub use lico_custody::core::authorized_secure_record;
pub use lico_custody::core::secret_store;
pub use lico_custody::core::security_capability;
pub use lico_mcp::core::mcp;
