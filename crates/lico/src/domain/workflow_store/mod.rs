//! Native host re-export of the independent durable workflow store crate.
//!
//! Durable strategy state, command queues, subscriptions, admission control and
//! their routing contracts are owned by `lico-workflow-store`. This module
//! keeps the stable `lico::domain::workflow_store` path the host's own
//! consumers already use and holds no implementation of its own.
pub use lico_workflow_store::*;
