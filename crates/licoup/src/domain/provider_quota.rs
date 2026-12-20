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

pub use balance::{DepletedBalanceWindow, depleted_windows_from_bound_balance};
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

/// Evaluate retained `ProviderQuotaSnapshot`s through `balance-detector`
/// (`BoundBalance` -> `BalanceFact::Quota`) and return:
/// 1. active `balance_window_depleted` windows across providers, and
/// 2. agents whose live retained snapshot currently has zero depleted windows.
pub(crate) fn current_depleted_windows_and_healthy_agents()
-> (Vec<DepletedBalanceWindow>, Vec<String>) {
    let now = time::OffsetDateTime::now_utc();
    let Ok(store) = crate::platform::client_state::ClientStateStore::portable_read_only() else {
        return (Vec::new(), Vec::new());
    };
    let Ok(retained) = persistence::load_retained(&store) else {
        return (Vec::new(), Vec::new());
    };
    let mut depleted = Vec::new();
    let mut healthy = Vec::new();
    for (provider, state) in retained {
        let Some(mut snap) = state.snapshot else {
            continue;
        };
        if snap.provider != provider || snap.agent_id != provider.agent_id() {
            continue;
        }
        if snap.status == contract::QuotaStatus::Live {
            snap.status = scheduler::status_for(&snap.captured_at, snap.stale_after_seconds, now);
        }
        if snap.status == contract::QuotaStatus::Unavailable {
            continue;
        }
        let bound = match snap.balance.as_ref() {
            Some(existing) => Some(existing.clone()),
            None => balance::bind(
                provider,
                balance::LOCAL_ACCOUNT,
                balance::FIXED_EPOCH,
                &snap.windows,
                &snap.captured_at,
            )
            .ok(),
        };
        let Some(bound) = bound else {
            continue;
        };
        let mut agent_depleted = depleted_windows_from_bound_balance(
            provider.agent_id(),
            &bound,
            now,
            snap.stale_after_seconds,
        );
        if snap.status != contract::QuotaStatus::Live {
            // A stale snapshot without an explicit future `resets_at` cannot
            // prove an ongoing window exhaustion.
            agent_depleted.retain(|w| w.resets_at.is_some());
        }
        if agent_depleted.is_empty() {
            if snap.status == contract::QuotaStatus::Live {
                healthy.push(provider.agent_id().to_owned());
            }
        } else {
            depleted.extend(agent_depleted);
        }
    }
    (depleted, healthy)
}

/// Active `balance_window_depleted` fact for `agent_id`, if any.
pub(crate) fn depleted_window_for_agent(agent_id: &str) -> Option<DepletedBalanceWindow> {
    let canonical = licoup_a4aa_bridge::profile_custody::to_licoup_agent_id(agent_id);
    let (depleted, _) = current_depleted_windows_and_healthy_agents();
    depleted.into_iter().find(|w| w.agent_id == canonical)
}

/// Seed a retained quota snapshot into `<portable_root>`'s client state store
/// after validating its `balance-detector` `BoundBalance` projection.
pub fn seed_bound_quota_snapshot(
    portable_root: &std::path::Path,
    agent_id: &str,
    used_percent: f64,
    window_label: &str,
    resets_at: Option<&str>,
    captured_at: &str,
) -> anyhow::Result<balance_detector::BoundBalance> {
    let provider = contract::QuotaProvider::parse(agent_id)
        .ok_or_else(|| anyhow::anyhow!("unsupported_quota_provider:{agent_id}"))?;
    let windows = vec![contract::QuotaWindow {
        label: window_label.to_owned(),
        used_percent,
        used: None,
        limit: None,
        remaining: None,
        window_minutes: None,
        resets_at: resets_at.map(str::to_owned),
        reset_description: String::new(),
    }];
    let bound = balance::bind(
        provider,
        balance::LOCAL_ACCOUNT,
        balance::FIXED_EPOCH,
        &windows,
        captured_at,
    )?;
    let snap = contract::ProviderQuotaSnapshot {
        agent_id: provider.agent_id().to_owned(),
        provider,
        status: contract::QuotaStatus::Live,
        windows,
        identity: contract::QuotaIdentity::default(),
        captured_at: captured_at.to_owned(),
        stale_after_seconds: contract::DEFAULT_STALE_AFTER_SECONDS,
        balance: Some(bound.clone()),
    };
    let store = crate::platform::client_state::ClientStateStore::new(
        licoup_client_state::paths::state_root_for_data_home(portable_root),
    )?;
    persistence::persist_provider(
        &store,
        provider,
        Some(&snap),
        0,
        Some(captured_at),
        None,
        captured_at,
    )?;
    Ok(bound)
}

#[cfg(test)]
mod tests;
