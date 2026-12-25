//! The native paths the canonical model identities' callers already use.
//!
//! The registry itself moved to `lico-model-catalog`, which owns declared
//! canonical identity, the provider and historical aliases, the private catalog
//! cache and the refresh of the public source. Every former path stays
//! reachable through this re-export for the consumers that still live in
//! `lico`: the FFI command layer, the usage projection, the workflow
//! runtime and the Agent inventory port this host composes.
//!
//! Identity is a declaration, not entitlement: this module supplies which model
//! a selector names. Observed availability is a separate fact, and the probe
//! that produces it arrives through the catalogue port the crate root composes.
//!
//! A native unit test states its expectations against a synthetic snapshot.
//! Under `cfg(test)` the default snapshot is empty/synthetic so unit tests do
//! not touch disk or network; under `feature = "test-support"` (used by `lico`
//! unit tests), the override stays `None` unless `with_test_snapshot` is active,
//! preserving real file-backed cache behavior for integration tests.

#[cfg(not(any(test, feature = "test-support")))]
pub use lico_model_catalog::identity::{
    CanonicalModel, RegistrySnapshot, model_display_name, read, refresh, refresh_cached_snapshot,
    refresh_cached_snapshot_for_state_root, snapshot,
};

#[cfg(any(test, feature = "test-support"))]
pub use lico_model_catalog::identity::{CanonicalModel, RegistrySnapshot, model_display_name};

#[cfg(any(test, feature = "test-support"))]
use lico_model_catalog::identity::{SnapshotProvenance, snapshot_report};
#[cfg(any(test, feature = "test-support"))]
use std::path::Path;
#[cfg(any(test, feature = "test-support"))]
use std::sync::Arc;

#[cfg(test)]
thread_local! {
    static TEST_SNAPSHOT: std::cell::RefCell<Option<Arc<RegistrySnapshot>>> =
        std::cell::RefCell::new(Some(Arc::new(RegistrySnapshot::empty())));
}

#[cfg(all(not(test), feature = "test-support"))]
thread_local! {
    static TEST_SNAPSHOT: std::cell::RefCell<Option<Arc<RegistrySnapshot>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(any(test, feature = "test-support"))]
fn active_test_snapshot() -> Option<Arc<RegistrySnapshot>> {
    TEST_SNAPSHOT.with(|snapshot| snapshot.borrow().clone())
}

#[cfg(any(test, feature = "test-support"))]
pub fn snapshot() -> Arc<RegistrySnapshot> {
    active_test_snapshot().unwrap_or_else(lico_model_catalog::identity::snapshot)
}

#[cfg(any(test, feature = "test-support"))]
pub fn refresh_cached_snapshot() -> Arc<RegistrySnapshot> {
    active_test_snapshot().unwrap_or_else(lico_model_catalog::identity::refresh_cached_snapshot)
}

#[cfg(any(test, feature = "test-support"))]
pub fn refresh_cached_snapshot_for_state_root(state_root: Option<&Path>) -> Arc<RegistrySnapshot> {
    active_test_snapshot().unwrap_or_else(|| {
        lico_model_catalog::identity::refresh_cached_snapshot_for_state_root(state_root)
    })
}

#[cfg(any(test, feature = "test-support"))]
pub fn read() -> serde_json::Value {
    if let Some(snapshot) = active_test_snapshot() {
        snapshot_report(
            &snapshot,
            true,
            "ready",
            &SnapshotProvenance::default(),
            None,
        )
    } else {
        lico_model_catalog::identity::read()
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn refresh() -> serde_json::Value {
    if active_test_snapshot().is_some() {
        read()
    } else {
        lico_model_catalog::identity::refresh()
    }
}

/// Run one closure against a synthetic snapshot, restoring the previous one
/// afterwards.
#[cfg(any(test, feature = "test-support"))]
pub fn with_test_snapshot<T>(snapshot: RegistrySnapshot, action: impl FnOnce() -> T) -> T {
    struct Restore(Option<Arc<RegistrySnapshot>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_SNAPSHOT.with(|slot| {
                slot.replace(self.0.take());
            });
        }
    }
    let previous = TEST_SNAPSHOT.with(|current| current.replace(Some(Arc::new(snapshot))));
    let _restore = Restore(previous);
    action()
}
