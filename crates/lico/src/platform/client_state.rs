// The generic local persistence owner now lives in `lico-client-state`. It is
// re-exported here at its former paths and former visibility, so the journal
// callers in this crate and the Agent inventory's discovery cache name one
// implementation. What stays is the command surface: `operations` is the only
// module in this directory that depends on the generated wire contract.
mod operations;

pub use lico_client_state::{ActivityLog, ClientStateStore, SnapshotRecord, SnapshotStore};
pub use operations::{activity_list, snapshots_list, snapshots_restore, state_get, state_set};

// The store's own rules stay reachable at the module paths this crate used
// before the move.
#[cfg(test)]
#[allow(unused_imports)]
pub(crate) use lico_client_state::TARGET_DISCOVERY_CACHE_COLLECTION;
pub(crate) use lico_client_state::collections;
#[allow(unused_imports)]
pub(crate) use lico_client_state::{TARGET_DISCOVERY_CACHE_SCHEMA, TargetRouteRecord};

#[cfg(test)]
mod tests;
