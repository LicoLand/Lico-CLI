//! Local-only provider-quota snapshot facade.
//!
//! The per-provider quota fetch approach (local agent credentials to provider
//! quota endpoints, app-server and loopback fallback lanes, adaptive refresh
//! discipline) is reimplemented from the documented behavior of CodexBar
//! (MIT, Peter Steinberger, github.com/steipete/CodexBar), which is credited
//! here as the approach reference. No CodexBar code is copied.

mod antigravity;
mod balance;
mod codex;
mod command;
mod contract;
mod credentials;
mod http;
mod kimi_code;
mod persistence;
mod redaction;
mod scheduler;

pub use command::snapshot;

pub(crate) fn cached_snapshots() -> std::collections::BTreeMap<&'static str, serde_json::Value> {
    let now = time::OffsetDateTime::now_utc();
    crate::platform::client_state::ClientStateStore::portable_read_only()
        .and_then(|store| persistence::load_retained(&store))
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(provider, state)| {
            let mut snapshot = state.snapshot?;
            if snapshot.provider != provider || snapshot.agent_id != provider.agent_id() {
                return None;
            }
            if snapshot.status == contract::QuotaStatus::Live {
                snapshot.status =
                    scheduler::status_for(&snapshot.captured_at, snapshot.stale_after_seconds, now);
            }
            let mut value = snapshot.wire_value();
            redaction::redact_outgoing(&mut value);
            Some((provider.agent_id(), value))
        })
        .collect()
}

#[cfg(test)]
mod tests;
