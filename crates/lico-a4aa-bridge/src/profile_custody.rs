//! Dual-Mode Zero-Conflict profile materialization and custody failover:
//!
//! 1. **Mode 1 — Interactive Chat & Prism `@` Inline Dispatch** (`agents-with-profiles`):
//!    Composes per-turn [`awp::ProfilePatch`] over the target's published
//!    [`a4aa::AgentCard`], stamping the host's `RuntimeSource`-resolved executable
//!    onto every lane while keeping `model: None, effort: None` whenever the user
//!    did not explicitly select them (never clobbering downstream session settings,
//!    never introducing hardcoded fallback model lists).
//!
//! 2. **Mode 2 — Named Specialist Role Presets & Automated Workflow Bindings**
//!    (`virtual-agent`):
//!    Opens the tamper-evident sealed `virtual-agent` store (`registry.seal.json` +
//!    `baseline.json`), filters `availability` windows and [`awp::CooldownBook`]
//!    entries, resolves ordered `primary` + `fallbacks` failover chains with
//!    `RuntimeSource` executable stamping, parks failing profiles on classified
//!    provider refusals, and records [`Custody`] metadata on execution receipts.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub use awp;
pub use virtual_agent;
pub use virtual_agent::serve::{Custody, ResolvedCandidate, Selector};

use a4aa::{AdapterError, AgentSpec, FailureClass};

/// Skill/target selector prefix identifying a `Virtual-Agent` managed preset.
pub const VIRTUAL_AGENT_PREFIX: &str = "virtual-agent:";
/// Canonical skill/role reference prefix for a `Virtual-Agent` binding.
pub const VIRTUAL_BINDING_PREFIX: &str = "virtual-agent:binding/";
/// Canonical skill/role reference prefix for a `Virtual-Agent` profile.
pub const VIRTUAL_PROFILE_PREFIX: &str = "virtual-agent:profile/";

/// Map an upstream `a4aa` card id or alias onto LicoUp's canonical target id.
pub fn to_licoup_agent_id(card_or_agent_id: &str) -> &str {
    match card_or_agent_id.trim() {
        "claude" | "claude-code" => "claude-code",
        "dsh" | "deepseek" | "deepseek-harness" => "deepseek-harness",
        "kilocode" | "kilo" | "kilo-code" => "kilo-code",
        "kimicode" | "kimi" | "kimi-code" => "kimi-code",
        "open-claw" | "openclaw" => "openclaw",
        "commandcode" | "command-code" => "command-code",
        other => other,
    }
}

/// Parse a `virtual-agent:binding/<name>`, `virtual-agent:profile/<name>`, or
/// shorthand `va:<binding>` selector string.
pub fn parse_virtual_selector(raw: &str) -> Option<Selector<'_>> {
    let trimmed = raw.trim();
    if let Some(binding) = trimmed
        .strip_prefix(VIRTUAL_BINDING_PREFIX)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(Selector::Binding(binding));
    }
    if let Some(profile) = trimmed
        .strip_prefix(VIRTUAL_PROFILE_PREFIX)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(Selector::Profile(profile));
    }
    if let Some(rest) = trimmed
        .strip_prefix(VIRTUAL_AGENT_PREFIX)
        .or_else(|| trimmed.strip_prefix("va:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(profile) = rest
            .strip_prefix("profile/")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(Selector::Profile(profile));
        }
        let binding = rest.strip_prefix("binding/").map(str::trim).unwrap_or(rest);
        if !binding.is_empty() {
            return Some(Selector::Binding(binding));
        }
    }
    None
}

/// Materialized Mode 1 interactive turn configuration produced through `AwP`.
#[derive(Clone, Debug, PartialEq)]
pub struct MaterializedInteractiveTurn {
    pub program: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub instructions: Option<String>,
    pub specs: Vec<AgentSpec>,
}

/// Compose a Mode 1 interactive turn through `awp::ProfilePatch` + `VirtualAgent::with_program`.
///
/// Unspecified `requested_model` and `requested_effort` remain `None` on the
/// materialized [`awp::Profile`], ensuring downstream session settings are
/// never clobbered.
pub fn materialize_interactive_turn(
    agent_id: &str,
    resolved_executable: &str,
    requested_model: Option<&str>,
    requested_effort: Option<&str>,
    private_instructions: Option<&str>,
    cwd: Option<&Path>,
) -> Option<MaterializedInteractiveTurn> {
    let card = crate::card_for(agent_id)?;
    let mut patch =
        build_caller_patch(requested_model, requested_effort, private_instructions, cwd);
    patch.agent = Some(card.id.to_owned());
    let profile = awp::Profile::from_patch("interactive", patch).ok()?;
    let agent = awp::VirtualAgent::new(profile, card.specs()).with_program(resolved_executable);
    Some(MaterializedInteractiveTurn {
        program: agent.spec().command.program.clone(),
        model: agent.profile().model.clone(),
        effort: agent.profile().effort.clone(),
        instructions: agent.profile().instructions.clone(),
        specs: agent.lane_specs().to_vec(),
    })
}

/// Build an [`awp::ProfilePatch`] from optional caller overrides, preserving `None`
/// for any blank or omitted field.
pub fn build_caller_patch(
    requested_model: Option<&str>,
    requested_effort: Option<&str>,
    private_instructions: Option<&str>,
    cwd: Option<&Path>,
) -> awp::ProfilePatch {
    awp::ProfilePatch {
        model: requested_model
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        effort: requested_effort
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        instructions: private_instructions
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        cwd: cwd.map(Path::to_path_buf),
        ..awp::ProfilePatch::default()
    }
}

/// Process-wide cooldown ledger tracking transient quota/rate-limit/auth failures
/// across `Virtual-Agent` failover chains.
pub fn shared_cooldown_book() -> &'static Mutex<awp::CooldownBook> {
    static BOOK: OnceLock<Mutex<awp::CooldownBook>> = OnceLock::new();
    BOOK.get_or_init(|| Mutex::new(awp::CooldownBook::new()))
}

/// Record a classified provider refusal against `profile` in `cooldowns`.
pub fn record_profile_refusal(
    cooldowns: &Mutex<awp::CooldownBook>,
    profile: &awp::Profile,
    class: FailureClass,
    retry_after_ms: Option<u64>,
) {
    let mut err =
        AdapterError::permanent("provider_refusal", "turn/execute").with_failure_class(class);
    err.retry_after_ms = retry_after_ms;
    let mut guard = cooldowns.lock().unwrap_or_else(|p| p.into_inner());
    let _ = guard.record(profile, &err, &awp::jiff::Timestamp::now());
}

/// Depleted subscription/quota window fact observed via `balance-detector`
/// (`balance_window_depleted`, distinct from transient per-minute rate limits).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DepletedWindowFact {
    pub agent_id: String,
    pub window: String,
    pub resets_at: Option<String>,
    pub retry_after_ms: Option<u64>,
}

fn balance_depleted_profiles() -> &'static Mutex<BTreeSet<String>> {
    static PARKED: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();
    PARKED.get_or_init(|| Mutex::new(BTreeSet::new()))
}

/// Synchronize `balance_window_depleted` observations from `balance-detector`
/// into `cooldowns` for every affected profile in `va_root`, returning the
/// profile ids parked due to depleted balance windows.
///
/// Profiles previously parked solely by `balance_window_depleted` whose backing
/// agent now reports a live healthy snapshot (`healthy_live_agents`) are
/// automatically re-admitted.
pub fn sync_depleted_balance_windows(
    va_root: &Path,
    cooldowns: &Mutex<awp::CooldownBook>,
    depleted: &[DepletedWindowFact],
    healthy_live_agents: &[String],
) -> Vec<String> {
    let Ok(Some(store)) = virtual_agent::Store::open_if_present(va_root) else {
        return Vec::new();
    };
    let Ok(doc) = store.load() else {
        return Vec::new();
    };
    let mut parked_ids = Vec::new();
    let mut tracked = balance_depleted_profiles()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    for (profile_id, patch) in &doc.profiles {
        let Some(agent_name) = patch.agent.as_deref() else {
            continue;
        };
        let canonical_agent = to_licoup_agent_id(agent_name);
        if let Some(fact) = depleted
            .iter()
            .find(|d| to_licoup_agent_id(&d.agent_id) == canonical_agent)
        {
            if let Ok(profile) = awp::Profile::from_patch(profile_id.clone(), patch.clone()) {
                record_profile_refusal(
                    cooldowns,
                    &profile,
                    FailureClass::QuotaExhausted,
                    fact.retry_after_ms,
                );
                tracked.insert(profile_id.clone());
                parked_ids.push(profile_id.clone());
            }
        } else if tracked.contains(profile_id)
            && healthy_live_agents
                .iter()
                .any(|a| to_licoup_agent_id(a) == canonical_agent)
        {
            let mut book = cooldowns.lock().unwrap_or_else(|p| p.into_inner());
            let _ = book.clear(profile_id);
            tracked.remove(profile_id);
        }
    }
    parked_ids
}

/// Public projection of a sealed `Virtual-Agent` binding or profile discovered
/// for LicoUp's specialist role catalog (`native_roles`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredVirtualRole {
    /// Canonical skill/role reference (`virtual-agent:binding/<name>` or `virtual-agent:profile/<name>`).
    pub id: String,
    /// LicoUp target agent id of the primary profile (`codex`, `claude-code`, etc.).
    pub host_agent_id: String,
    /// Binding or profile slug.
    pub slug: String,
    /// Human-readable display label.
    pub name: String,
    /// Preferred model declared on the primary profile, if any.
    pub preferred_model: Option<String>,
    /// Preferred reasoning effort declared on the primary profile, if any.
    pub preferred_reasoning_effort: Option<String>,
    /// Whether the sealed profile carries non-empty instructions (kept off public snapshots).
    pub has_instructions: bool,
}

/// Discover sealed `Virtual-Agent` bindings and profiles under `va_root` without
/// creating an uninitialized store on disk.
///
/// If `va_root` contains a tampered `registry.json`, `store.load()` verifies
/// `registry.seal.json` + `baseline.json` and either auto-recovers from
/// `registry.sealed.json` or fails closed (returning empty rather than admitting
/// unsealed state).
pub fn discover_virtual_roles(va_root: &Path) -> Vec<DiscoveredVirtualRole> {
    let Ok(Some(store)) = virtual_agent::Store::open_if_present(va_root) else {
        return Vec::new();
    };
    let Ok(doc) = store.load() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (binding_name, binding) in &doc.bindings {
        let Some(primary) = doc.profiles.get(binding.profile()) else {
            continue;
        };
        let Some(agent_name) = primary.agent.as_deref() else {
            continue;
        };
        let host_agent_id = to_licoup_agent_id(agent_name).to_owned();
        out.push(DiscoveredVirtualRole {
            id: format!("{VIRTUAL_BINDING_PREFIX}{binding_name}"),
            host_agent_id,
            slug: binding_name.clone(),
            name: format!("VA Binding: {binding_name}"),
            preferred_model: primary.model.clone(),
            preferred_reasoning_effort: primary.effort.clone(),
            has_instructions: primary
                .instructions
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty()),
        });
    }
    for (profile_name, profile) in &doc.profiles {
        let Some(agent_name) = profile.agent.as_deref() else {
            continue;
        };
        let host_agent_id = to_licoup_agent_id(agent_name).to_owned();
        out.push(DiscoveredVirtualRole {
            id: format!("{VIRTUAL_PROFILE_PREFIX}{profile_name}"),
            host_agent_id,
            slug: profile_name.clone(),
            name: format!("VA Profile: {profile_name}"),
            preferred_model: profile.model.clone(),
            preferred_reasoning_effort: profile.effort.clone(),
            has_instructions: profile
                .instructions
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty()),
        });
    }
    out
}

/// Resolve an ordered `Virtual-Agent` failover chain from `va_root`, verifying
/// `registry.seal.json`, filtering `availability` windows & `cooldowns`, and
/// stamping `RuntimeSource`-resolved executables across all lanes.
pub fn resolve_custody_chain<F>(
    va_root: &Path,
    selector: Selector<'_>,
    caller_patch: Option<&awp::ProfilePatch>,
    cooldowns: &Mutex<awp::CooldownBook>,
    resolve_program: F,
) -> Result<Vec<ResolvedCandidate>, String>
where
    F: Fn(&str, &awp::Profile) -> Option<PathBuf>,
{
    resolve_custody_chain_at(
        va_root,
        selector,
        caller_patch,
        cooldowns,
        &awp::jiff::Timestamp::now(),
        resolve_program,
    )
}

/// Deterministic wall-clock variant of [`resolve_custody_chain`].
pub fn resolve_custody_chain_at<F>(
    va_root: &Path,
    selector: Selector<'_>,
    caller_patch: Option<&awp::ProfilePatch>,
    cooldowns: &Mutex<awp::CooldownBook>,
    now: &awp::jiff::Timestamp,
    resolve_program: F,
) -> Result<Vec<ResolvedCandidate>, String>
where
    F: Fn(&str, &awp::Profile) -> Option<PathBuf>,
{
    let store = virtual_agent::Store::open_if_present(va_root)
        .map_err(|e| format!("virtual_agent_store_error: {e}"))?
        .ok_or_else(|| "virtual_agent_store_missing".to_owned())?;
    let snapshot = cooldowns.lock().unwrap_or_else(|p| p.into_inner()).clone();
    virtual_agent::serve::resolve_virtual_chain_at(
        &store,
        selector,
        caller_patch,
        Some(&snapshot),
        now,
        resolve_program,
    )
    .map_err(|e| format!("virtual_agent_resolution_failed: {e}"))
}

/// Classify a failed turn's diagnostic fields into an [`a4aa::FailureClass`] for
/// [`awp::CooldownBook`] parking and decide whether ordered `fallbacks` failover
/// is permitted.
pub fn classify_turn_refusal(
    error_code: &str,
    error_message: &str,
    http_status: Option<i32>,
    retryable_hint: Option<bool>,
) -> Option<(FailureClass, Option<u64>, bool)> {
    let lower_code = error_code.to_ascii_lowercase();
    let combined = format!("{error_code}: {error_message}");
    if let Some((class, delay_ms)) = a4aa::classify_refusal(&combined) {
        return Some((class, delay_ms, true));
    }
    if http_status == Some(429)
        || lower_code.contains("rate_limit")
        || lower_code.contains("ratelimit")
    {
        return Some((FailureClass::RateLimited, None, true));
    }
    if lower_code.contains("quota") || lower_code.contains("billing") {
        return Some((FailureClass::QuotaExhausted, None, true));
    }
    if matches!(http_status, Some(401 | 403))
        || lower_code.contains("auth")
        || lower_code.contains("unauthorized")
    {
        return Some((FailureClass::AuthExpired, None, true));
    }
    if matches!(http_status, Some(500..=599))
        || lower_code.contains("executable_missing")
        || lower_code.contains("spawn_failed")
        || lower_code.contains("start_failed")
        || lower_code.contains("health_failed")
        || lower_code.contains("overloaded")
        || retryable_hint == Some(true)
    {
        return Some((FailureClass::ModelOverloaded, None, true));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::SystemTime;

    #[test]
    fn mode1_interactive_patch_preserves_none_model_and_effort_and_stamps_all_lanes() {
        let materialized = materialize_interactive_turn(
            "opencode",
            "/custom/app/Contents/MacOS/opencode",
            None,
            None,
            Some("follow workspace rules"),
            Some(Path::new("/tmp")),
        )
        .expect("opencode card exists");
        assert_eq!(materialized.program, "/custom/app/Contents/MacOS/opencode");
        assert_eq!(materialized.model, None);
        assert_eq!(materialized.effort, None);
        assert_eq!(
            materialized.instructions.as_deref(),
            Some("follow workspace rules")
        );
        assert!(materialized.specs.len() >= 2);
        for spec in &materialized.specs {
            assert_eq!(spec.command.program, "/custom/app/Contents/MacOS/opencode");
        }
    }

    #[test]
    fn mode2_sealed_store_discovery_tamper_rollback_and_failover_chain_work() {
        let tmp = std::env::temp_dir().join(format!(
            "licoup-va-bridge-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let store = virtual_agent::Store::open(&tmp).unwrap();
        let doc: awp::RegistryDocument = serde_json::from_value(json!({
            "agents": {
                "claude": crate::spec_for("claude-code").unwrap(),
                "codex": crate::spec_for("codex").unwrap()
            },
            "profiles": {
                "primary-claude": {
                    "agent": "claude",
                    "model": "claude-sonnet-4-6",
                    "effort": "high",
                    "instructions": "Review carefully."
                },
                "fallback-codex": {
                    "agent": "codex",
                    "model": "gpt-5.4"
                }
            },
            "bindings": {
                "reviewer": {
                    "profile": "primary-claude",
                    "fallbacks": ["fallback-codex"]
                }
            }
        }))
        .unwrap();
        store.save(&doc, "seed").unwrap();

        // Unsealed side-channel tamper of registry.json is automatically rolled back
        // to registry.sealed.json when verified against registry.seal.json + baseline.json.
        std::fs::write(tmp.join("registry.json"), b"{\"tampered\":true}").unwrap();
        let roles = discover_virtual_roles(&tmp);
        assert!(roles.iter().any(|r| {
            r.id == "virtual-agent:binding/reviewer"
                && r.host_agent_id == "claude-code"
                && r.preferred_model.as_deref() == Some("claude-sonnet-4-6")
                && r.has_instructions
        }));

        let cooldowns = Mutex::new(awp::CooldownBook::new());
        let chain = resolve_custody_chain(
            &tmp,
            parse_virtual_selector("virtual-agent:binding/reviewer").unwrap(),
            None,
            &cooldowns,
            |_agent_id, _profile| Some(PathBuf::from("/bin/sh")),
        )
        .unwrap();
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[0].custody.profile, "primary-claude");
        assert_eq!(chain[1].custody.profile, "fallback-codex");

        // Record quota exhaustion on primary -> next resolution promotes fallback-codex!
        let (class, delay, eligible) =
            classify_turn_refusal("agent_quota_exhausted", "usage limit reached", None, None)
                .expect("classified");
        assert_eq!(class, FailureClass::QuotaExhausted);
        assert!(eligible);
        record_profile_refusal(&cooldowns, chain[0].agent.profile(), class, delay);

        let after_cooldown = resolve_custody_chain(
            &tmp,
            Selector::Binding("reviewer"),
            None,
            &cooldowns,
            |_agent_id, _profile| Some(PathBuf::from("/bin/sh")),
        )
        .unwrap();
        assert_eq!(after_cooldown.len(), 1);
        assert_eq!(after_cooldown[0].custody.profile, "fallback-codex");

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
