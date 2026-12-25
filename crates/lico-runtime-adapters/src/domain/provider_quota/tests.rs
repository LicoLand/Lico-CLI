//! Focused provider-quota tests over synthetic inputs constructed in memory.

use super::command::{self, QuotaSource};
use super::contract::{
    ProviderQuotaSnapshot, QuotaFetchError, QuotaProvider, QuotaStatus, SNAPSHOT_COLLECTION,
    quota_capabilities,
};
use super::persistence::{client_state_store, load_retained};
use super::scheduler::{self, RefreshGate};
use super::{antigravity, codex, kimi_code, redaction};
use balance_detector::{BalanceFact, QuotaWindow as BalanceWindow};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use time::OffsetDateTime;

const SYNTHETIC_NOW: &str = "2026-08-29T00:00:00Z";

fn synthetic_credential(provider: &str, role: &str) -> String {
    [provider, role, "synthetic"].join("-")
}

fn synthetic_jwt(claims: Value) -> String {
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#);
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap());
    let signature = ["synthetic", "signature"].concat();
    [header, payload, signature].join(".")
}

fn codex_usage_payload() -> Value {
    json!({
        "rate_limit": {
            "primary_window": {
                "used_percent": 42.5,
                "limit_window_seconds": 18_000,
                "reset_at": 2_000_000_000
            },
            "secondary_window": {
                "used_percent": 110.0,
                "limit_window_seconds": 604_800,
                "reset_at": 2_000_003_600
            }
        }
    })
}

fn kimi_usage_payload() -> Value {
    json!({
        "usage": {
            "limit": 100,
            "used": 31,
            "resetTime": "2033-06-01T00:00:00Z"
        },
        "limits": [{
            "window": {"duration": 5, "timeUnit": "TIME_UNIT_HOUR"},
            "detail": {
                "limit": 100,
                "used": 10,
                "resetTime": "2033-05-01T05:00:00Z"
            }
        }],
        "user": {"membership": {"level": "LEVEL_ADVANCED"}}
    })
}

fn kimi_string_counter_payload() -> Value {
    json!({
        "usage": {
            "limit": "200",
            "used": "50",
            "resetTime": "2033-06-01T00:00:00Z"
        },
        "user": {"membership": {"level": "LEVEL_FREE"}}
    })
}

struct SyntheticKimiCredentials {
    document: String,
    access_token: String,
    refresh_token: String,
}

fn synthetic_kimi_credentials(expiry: i64) -> SyntheticKimiCredentials {
    let access_token = synthetic_jwt(json!({
        "sub": "fixture-kimi-user",
        "exp": expiry
    }));
    let refresh_token = synthetic_credential("kimi", "refresh");
    let document = json!({
        "access_token": access_token,
        "refresh_token": refresh_token,
        "expires_at": expiry
    })
    .to_string();
    SyntheticKimiCredentials {
        document,
        access_token,
        refresh_token,
    }
}

fn write_codex_auth(root: &Path) -> (PathBuf, String) {
    std::fs::create_dir_all(root).unwrap();
    let auth_path = root.join("auth.json");
    let access_token = synthetic_credential("codex", "access");
    let id_token = synthetic_jwt(json!({
        "email": "fixture@example.invalid",
        "chatgpt_plan_type": "plus"
    }));
    std::fs::write(
        &auth_path,
        json!({
            "tokens": {
                "access_token": access_token,
                "id_token": id_token
            }
        })
        .to_string(),
    )
    .unwrap();
    (auth_path, access_token)
}

fn fixed_now() -> OffsetDateTime {
    OffsetDateTime::parse(
        SYNTHETIC_NOW,
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap()
}

fn temp_root(label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!("lico-provider-quota-{label}-{nonce}"))
}

fn codex_source_with_payload(
    auth_path: PathBuf,
    expected_token: String,
    payload: Value,
) -> codex::CodexSource {
    codex::CodexSource::for_testing(
        Some(auth_path),
        None,
        Box::new(move |url, bearer| {
            assert_eq!(url, lico_foundation::upstream_endpoints::CODEX_USAGE);
            assert_eq!(bearer, expected_token);
            Ok(payload.clone())
        }),
        Box::new(|_| panic!("app-server fallback must not run for the hosted lane")),
    )
}

#[test]
fn provider_quota_codex_source_normalizes_synthetic_hosted_payload() {
    let root = temp_root("codex-source");
    let (auth_path, access_token) = write_codex_auth(&root);
    let source = codex_source_with_payload(auth_path, access_token.clone(), codex_usage_payload());
    let snapshot = source.fetch_snapshot(fixed_now()).unwrap();

    assert_eq!(snapshot.agent_id, "codex");
    assert_eq!(snapshot.provider, QuotaProvider::Codex);
    assert_eq!(snapshot.status, QuotaStatus::Live);
    assert_eq!(snapshot.captured_at, SYNTHETIC_NOW);
    assert_eq!(snapshot.windows.len(), 2);
    let session = &snapshot.windows[0];
    assert_eq!(session.label, "session");
    assert_eq!(session.used_percent, 42.5);
    assert_eq!(session.window_minutes, Some(300));
    assert_eq!(session.resets_at.as_deref(), Some("2033-05-18T03:33:20Z"));
    let weekly = &snapshot.windows[1];
    assert_eq!(weekly.label, "weekly");
    // Raw provider values pass through unclamped, even above 100.
    assert_eq!(weekly.used_percent, 110.0);
    assert_eq!(weekly.window_minutes, Some(10080));
    assert_eq!(weekly.resets_at.as_deref(), Some("2033-05-18T04:33:20Z"));
    // Identity labels come from the local auth-store claims.
    assert_eq!(
        snapshot.identity.account_label.as_deref(),
        Some("fixture@example.invalid")
    );
    assert_eq!(snapshot.identity.plan.as_deref(), Some("plus"));

    let wire = snapshot.wire_value().to_string();
    assert!(!wire.contains(&access_token));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn provider_quota_codex_source_normalizes_hosted_reserve_window() {
    let root = temp_root("codex-hosted-reserve");
    let (auth_path, access_token) = write_codex_auth(&root);
    let payload = json!({
        "rate_limit": {
            "primary_window": {"used_percent": 100.0},
            "secondary_window": {"used_percent": 100.0}
        },
        "additional_rate_limits": [{
            "metered_feature": "base_model_inference",
            "limit_name": "gpt-reserve",
            "rate_limit": {"primary_window": {"used_percent": 48.0}}
        }]
    });
    let source = codex_source_with_payload(auth_path, access_token, payload);
    let snapshot = source.fetch_snapshot(fixed_now()).unwrap();

    assert_eq!(snapshot.windows.len(), 3);
    assert_eq!(snapshot.windows[2].label, "Luna Reserve");
    assert_eq!(snapshot.windows[2].used_percent, 48.0);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn provider_quota_codex_source_falls_back_to_app_server_lane() {
    let payload = json!({
        "rateLimits": {
            "primary": {"usedPercent": 17.0, "windowMinutes": 300, "resetsAt": "2033-05-18T03:33:20Z"},
            "secondary": {"usedPercent": 3.0, "windowMinutes": 10080, "resetsAt": "2033-05-25T03:33:20Z"}
        }
    });
    let source = codex::CodexSource::for_testing(
        // No auth artifact: the hosted lane cannot run without a token.
        Some(temp_root("codex-fallback").join("absent-auth.json")),
        Some(PathBuf::from("fixture-codex-executable")),
        Box::new(|_, _| Err(QuotaFetchError::new("quota_endpoint_request_failed"))),
        Box::new(move |executable| {
            assert_eq!(executable, Path::new("fixture-codex-executable"));
            Ok(payload.clone())
        }),
    );
    let snapshot = source.fetch_snapshot(fixed_now()).unwrap();
    assert_eq!(snapshot.windows.len(), 2);
    assert_eq!(snapshot.windows[0].used_percent, 17.0);
    assert_eq!(snapshot.windows[0].window_minutes, Some(300));
    assert_eq!(
        snapshot.windows[0].resets_at.as_deref(),
        Some("2033-05-18T03:33:20Z")
    );
}

#[test]
fn provider_quota_codex_source_exposes_the_backend_reserve_window() {
    let payload = json!({
        "rateLimits": {
            "primary": {"usedPercent": 100.0, "windowMinutes": 300},
            "secondary": {"usedPercent": 100.0, "windowMinutes": 10080}
        },
        "rateLimitsByLimitId": {
            "base_model_inference": {
                "limitId": "base_model_inference",
                "limitName": "gpt-reserve",
                "primary": {"usedPercent": 48.0, "windowMinutes": 300}
            }
        }
    });
    let source = codex::CodexSource::for_testing(
        Some(temp_root("codex-reserve").join("absent-auth.json")),
        Some(PathBuf::from("fixture-codex-executable")),
        Box::new(|_, _| Err(QuotaFetchError::new("quota_endpoint_request_failed"))),
        Box::new(move |_| Ok(payload.clone())),
    );

    let snapshot = source.fetch_snapshot(fixed_now()).unwrap();
    assert_eq!(snapshot.windows.len(), 3);
    assert_eq!(snapshot.windows[0].label, "session");
    assert_eq!(snapshot.windows[1].label, "weekly");
    assert_eq!(snapshot.windows[2].label, "Luna Reserve");
    assert_eq!(snapshot.windows[2].used_percent, 48.0);
}

#[test]
fn provider_quota_codex_app_server_response_skips_notifications() {
    let messages = [
        json!({"jsonrpc": "2.0", "method": "account/updated", "params": {}}),
        json!({"jsonrpc": "2.0", "id": 1, "result": {"ready": true}}),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "rateLimits": {
                    "primary": {"usedPercent": 17.0}
                }
            }
        }),
    ];
    let bytes = messages
        .iter()
        .map(|message| serde_json::to_string(message).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
        .into_bytes();
    let result = codex::parse_rate_limits_response(&bytes).unwrap();
    assert_eq!(
        result["rateLimits"]["primary"]["usedPercent"].as_f64(),
        Some(17.0)
    );
    assert!(codex::parse_rate_limits_response(b"{}").is_err());
    let rejected = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "error": {"code": -32602, "message": "invalid params"}
    }))
    .unwrap();
    let error = codex::parse_rate_limits_response(&rejected).unwrap_err();
    assert_eq!(error.code, "codex_app_server_capability_rejected");
}

#[test]
fn provider_quota_kimi_code_source_normalizes_synthetic_payload() {
    let root = temp_root("kimi-code-source");
    let credentials = synthetic_kimi_credentials(2_000_000_000);
    let credentials_dir = root.join("credentials");
    std::fs::create_dir_all(&credentials_dir).unwrap();
    let credentials_path = credentials_dir.join("kimi-code.json");
    std::fs::write(&credentials_path, &credentials.document).unwrap();
    let device_id_path = root.join("device_id");
    std::fs::write(&device_id_path, "fixture-device-id").unwrap();
    let expected_token = credentials.access_token.clone();
    let source = kimi_code::KimiCodeSource::for_testing(
        Some(credentials_path),
        Some(device_id_path),
        Box::new(move |url, headers| {
            assert_eq!(url, lico_foundation::upstream_endpoints::KIMI_CODE_USAGES);
            let owned: Vec<(String, String)> = headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect();
            assert_eq!(
                owned[0],
                (
                    "Authorization".to_string(),
                    format!("Bearer {expected_token}")
                )
            );
            assert!(owned.contains(&("X-Msh-Platform".to_string(), "kimi_code_cli".to_string())));
            assert!(owned.contains(&(
                "X-Msh-Device-Id".to_string(),
                "fixture-device-id".to_string()
            )));
            Ok(kimi_usage_payload())
        }),
    );
    let snapshot = source.fetch_snapshot(fixed_now()).unwrap();

    assert_eq!(snapshot.agent_id, "kimi-code");
    assert_eq!(snapshot.provider, QuotaProvider::KimiCode);
    assert_eq!(snapshot.status, QuotaStatus::Live);
    assert_eq!(snapshot.windows.len(), 2);
    let weekly = &snapshot.windows[0];
    assert_eq!(weekly.label, "weekly");
    assert_eq!(weekly.used_percent, 31.0);
    assert_eq!(weekly.window_minutes, Some(10080));
    assert_eq!(weekly.resets_at.as_deref(), Some("2033-06-01T00:00:00Z"));
    let session = &snapshot.windows[1];
    assert_eq!(session.label, "session");
    assert_eq!(session.used_percent, 10.0);
    assert_eq!(session.window_minutes, Some(300));
    assert_eq!(session.resets_at.as_deref(), Some("2033-05-01T05:00:00Z"));
    assert_eq!(snapshot.identity.plan.as_deref(), Some("Advanced"));
    assert_eq!(
        snapshot.identity.account_label.as_deref(),
        Some("fixture-kimi-user")
    );

    let wire = snapshot.wire_value().to_string();
    assert!(!wire.contains(&credentials.access_token));
    assert!(!wire.contains(&credentials.refresh_token));
    assert!(!wire.contains("fixture-device-id"));

    // The same read bound to the credential-derived account: weekly and
    // session windows in the balance-detector fact vocabulary.
    let balance = snapshot.balance.as_ref().expect("bound read");
    assert_eq!(balance.binding.provider_ref, "licoup.kimi-code");
    assert_eq!(balance.binding.account_ref, "fixture-kimi-user");
    assert_eq!(balance.binding.account_epoch, "2000000000");
    assert_eq!(
        balance.facts,
        vec![
            BalanceFact::Quota {
                window: BalanceWindow::Weekly,
                remaining_percent: Some("69".to_owned()),
                remaining_amount: None,
                unit: None,
                resets_at: Some("2033-06-01T00:00:00Z".to_owned()),
            },
            BalanceFact::Quota {
                window: BalanceWindow::Session,
                remaining_percent: Some("90".to_owned()),
                remaining_amount: None,
                unit: None,
                resets_at: Some("2033-05-01T05:00:00Z".to_owned()),
            },
        ]
    );
    // The wire projection stays on the windows: the bound read and its
    // binding structure never serialize.
    assert!(!wire.contains("providerRef"));
    assert!(!wire.contains("accountEpoch"));
    assert!(!wire.contains("remainingPercent"));
    std::fs::remove_dir_all(root).unwrap();
}

/// A payload that names the account it describes is refused before any field
/// is read: identity belongs to the host's binding, not the response.
#[test]
fn provider_quota_kimi_code_source_refuses_self_asserted_payload() {
    let root = temp_root("kimi-code-self-asserted");
    let credentials = synthetic_kimi_credentials(2_000_000_000);
    let credentials_dir = root.join("credentials");
    std::fs::create_dir_all(&credentials_dir).unwrap();
    let credentials_path = credentials_dir.join("kimi-code.json");
    std::fs::write(&credentials_path, &credentials.document).unwrap();
    let source = kimi_code::KimiCodeSource::for_testing(
        Some(credentials_path),
        Some(root.join("device_id")),
        Box::new(|_, _| {
            Ok(json!({
                "usage": {"limit": 100, "used": 31, "resetTime": "2033-06-01T00:00:00Z"},
                "account": {"id": "payload-asserted"}
            }))
        }),
    );
    let error = source.fetch_snapshot(fixed_now()).unwrap_err();
    assert_eq!(error.code, "balance_self_asserted");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn provider_quota_kimi_code_source_accepts_string_counters() {
    let root = temp_root("kimi-code-string-counters");
    let credentials = synthetic_kimi_credentials(2_000_000_000);
    let credentials_dir = root.join("credentials");
    std::fs::create_dir_all(&credentials_dir).unwrap();
    let credentials_path = credentials_dir.join("kimi-code.json");
    std::fs::write(&credentials_path, credentials.document).unwrap();
    let source = kimi_code::KimiCodeSource::for_testing(
        Some(credentials_path),
        Some(root.join("device_id")),
        Box::new(move |_, _| Ok(kimi_string_counter_payload())),
    );
    let snapshot = source.fetch_snapshot(fixed_now()).unwrap();
    assert_eq!(snapshot.status, QuotaStatus::Live);
    assert_eq!(snapshot.windows.len(), 1);
    assert_eq!(snapshot.windows[0].used_percent, 25.0);
    assert_eq!(snapshot.identity.plan.as_deref(), Some("Free"));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn provider_quota_kimi_code_source_rejects_expired_token_without_fetching() {
    let root = temp_root("kimi-code-expired");
    let credentials_dir = root.join("credentials");
    std::fs::create_dir_all(&credentials_dir).unwrap();
    let credentials_path = credentials_dir.join("kimi-code.json");
    let credentials = synthetic_kimi_credentials(946_684_800);
    std::fs::write(&credentials_path, credentials.document).unwrap();
    let fetch_called = std::sync::Arc::new(AtomicBool::new(false));
    let fetch_flag = std::sync::Arc::clone(&fetch_called);
    let source = kimi_code::KimiCodeSource::for_testing(
        Some(credentials_path),
        None,
        Box::new(move |_, _| {
            fetch_flag.store(true, Ordering::Relaxed);
            Err(QuotaFetchError::new("must not reach the network"))
        }),
    );
    let error = source.fetch_snapshot(fixed_now()).unwrap_err();
    assert_eq!(error.code, "kimi_code_token_expired");
    assert!(!fetch_called.load(Ordering::Relaxed));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn provider_quota_kimi_code_source_missing_credentials_and_windows() {
    let root = temp_root("kimi-code-missing");
    let missing = kimi_code::KimiCodeSource::for_testing(
        Some(root.join("credentials").join("kimi-code.json")),
        None,
        Box::new(|_, _| unreachable!("no credentials, no fetch")),
    );
    let error = missing.fetch_snapshot(fixed_now()).unwrap_err();
    assert_eq!(error.code, "kimi_code_credentials_unreadable");

    let credentials = synthetic_kimi_credentials(2_000_000_000);
    let credentials_dir = root.join("credentials");
    std::fs::create_dir_all(&credentials_dir).unwrap();
    let credentials_path = credentials_dir.join("kimi-code.json");
    std::fs::write(&credentials_path, credentials.document).unwrap();
    let empty = kimi_code::KimiCodeSource::for_testing(
        Some(credentials_path),
        None,
        Box::new(|_, _| Ok(json!({"user": {}}))),
    );
    let error = empty.fetch_snapshot(fixed_now()).unwrap_err();
    assert_eq!(error.code, "kimi_code_quota_windows_missing");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn provider_quota_antigravity_source_unavailable_without_binding() {
    let source = antigravity::AntigravitySource::for_testing(
        None,
        Box::new(|_| panic!("no request may run without a discovered binding")),
    );
    let error = source.fetch_snapshot(fixed_now()).unwrap_err();
    assert_eq!(error.code, "antigravity_loopback_lane_unavailable");
}

#[test]
fn provider_quota_scheduler_backoff_cadence_staleness_and_backfill() {
    let now = fixed_now();

    // Active vs idle cadence.
    assert_eq!(scheduler::cadence_seconds(true), 180);
    assert_eq!(scheduler::cadence_seconds(false), 1800);

    // Consecutive-failure backoff doubles from the base and caps.
    let first = scheduler::next_due_after_failure(now, 1);
    let second = scheduler::next_due_after_failure(now, 2);
    let capped = scheduler::next_due_after_failure(now, 32);
    let parse = |value: &str| {
        OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339).unwrap()
    };
    assert_eq!((parse(&first) - now).whole_seconds(), 120);
    assert_eq!((parse(&second) - now).whole_seconds(), 240);
    assert_eq!(
        (parse(&capped) - now).whole_seconds(),
        scheduler::FAILURE_BACKOFF_CAP_SECONDS as i64
    );

    // Due selection.
    assert!(scheduler::is_due(None, now));
    assert!(scheduler::is_due(Some("2026-08-28T23:00:00Z"), now));
    assert!(!scheduler::is_due(Some("2026-08-29T00:03:00Z"), now));

    // Stale marking keeps the capture age visible through capturedAt.
    assert_eq!(
        scheduler::status_for("2026-08-29T00:00:00Z", 3600, now),
        QuotaStatus::Live
    );
    assert_eq!(
        scheduler::status_for("2026-08-28T21:00:00Z", 3600, now),
        QuotaStatus::Stale
    );

    // Missing reset timestamps backfill from the cached snapshot by label.
    let cached = vec![super::contract::QuotaWindow {
        label: "session".to_owned(),
        used_percent: 10.0,
        window_minutes: Some(300),
        resets_at: Some("2033-05-18T03:33:20Z".to_owned()),
        reset_description: String::new(),
        ..super::contract::QuotaWindow::default()
    }];
    let mut fresh = vec![super::contract::QuotaWindow {
        label: "session".to_owned(),
        used_percent: 11.0,
        window_minutes: Some(300),
        resets_at: None,
        reset_description: String::new(),
        ..super::contract::QuotaWindow::default()
    }];
    scheduler::backfill_reset_timestamps(&mut fresh, &cached);
    assert_eq!(fresh[0].resets_at.as_deref(), Some("2033-05-18T03:33:20Z"));

    // Single-flight coalescing guard.
    let gate = RefreshGate::new();
    let permit = gate.try_acquire().expect("first refresh acquires");
    assert!(gate.try_acquire().is_none(), "second refresh coalesces");
    drop(permit);
    assert!(
        gate.try_acquire().is_some(),
        "guard releases for the next tick"
    );
}

struct FixtureSource {
    snapshot: Option<ProviderQuotaSnapshot>,
}

impl QuotaSource for FixtureSource {
    fn fetch(&self, now: OffsetDateTime) -> Result<ProviderQuotaSnapshot, QuotaFetchError> {
        self.snapshot
            .clone()
            .map(|mut snapshot| {
                snapshot.captured_at = scheduler::format_rfc3339(now);
                snapshot
            })
            .ok_or_else(|| QuotaFetchError::new("fixture_fetch_failed"))
    }
}

fn synthetic_snapshot(provider: QuotaProvider, resets_at: Option<&str>) -> ProviderQuotaSnapshot {
    ProviderQuotaSnapshot {
        agent_id: provider.agent_id().to_owned(),
        provider,
        status: QuotaStatus::Live,
        windows: vec![super::contract::QuotaWindow {
            label: "session".to_owned(),
            used_percent: 42.5,
            window_minutes: Some(300),
            resets_at: resets_at.map(str::to_owned),
            reset_description: "5-hour window".to_owned(),
            ..super::contract::QuotaWindow::default()
        }],
        identity: Default::default(),
        captured_at: SYNTHETIC_NOW.to_owned(),
        stale_after_seconds: 3600,
        balance: None,
    }
}

fn registry(entries: Vec<(QuotaProvider, ProviderQuotaSnapshot)>) -> command::SourceRegistry {
    entries
        .into_iter()
        .map(|(provider, snapshot)| {
            (
                provider,
                Box::new(FixtureSource {
                    snapshot: Some(snapshot),
                }) as Box<dyn QuotaSource>,
            )
        })
        .collect()
}

fn snapshot_wire_keys() -> [&'static str; 7] {
    [
        "agentId",
        "provider",
        "status",
        "windows",
        "identity",
        "capturedAt",
        "staleAfterSeconds",
    ]
}

#[test]
fn provider_quota_projection_emits_fixed_wire_shape() {
    let root = temp_root("wire-shape");
    let sources = registry(vec![
        (
            QuotaProvider::Codex,
            synthetic_snapshot(QuotaProvider::Codex, Some("2033-05-18T03:33:20Z")),
        ),
        (
            QuotaProvider::KimiCode,
            synthetic_snapshot(QuotaProvider::KimiCode, None),
        ),
    ]);
    let result = command::snapshot_with_sources(
        &json!({
            "stateRoot": root.to_string_lossy(),
            "now": SYNTHETIC_NOW,
            "forceRefresh": true
        }),
        &sources,
        &RefreshGate::new(),
    )
    .unwrap();

    assert_eq!(result["ok"], true);
    assert_eq!(result["schemaVersion"], "v0.0.1:provider-quota-snapshots-1");
    assert_eq!(result["generatedAt"], SYNTHETIC_NOW);
    let snapshots = result["snapshots"].as_array().unwrap();
    assert_eq!(snapshots.len(), 2);
    for snapshot in snapshots {
        let mut keys = snapshot
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        keys.sort_unstable();
        let mut expected = snapshot_wire_keys();
        expected.sort_unstable();
        assert_eq!(keys, expected);
    }
    let codex = snapshots
        .iter()
        .find(|snapshot| snapshot["provider"] == "codex")
        .unwrap();
    assert_eq!(codex["status"], "live");
    let window = &codex["windows"][0];
    assert_eq!(window["label"], "session");
    assert_eq!(window["usedPercent"], 42.5);
    assert_eq!(window["windowMinutes"], 300);
    assert_eq!(window["resetsAt"], "2033-05-18T03:33:20Z");
    assert_eq!(window["resetDescription"], "5-hour window");
    // Capability flags reach the projection from the packaged inventory.
    let capabilities = result["capabilities"].as_array().unwrap();
    assert!(
        capabilities
            .iter()
            .any(|entry| entry["agentId"] == "codex" && entry["provider"] == "codex")
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn provider_quota_agents_without_a_source_are_absent_from_snapshots() {
    let root = temp_root("absent-source");
    let sources = registry(vec![(
        QuotaProvider::Codex,
        synthetic_snapshot(QuotaProvider::Codex, Some("2033-05-18T03:33:20Z")),
    )]);
    let result = command::snapshot_with_sources(
        &json!({
            "stateRoot": root.to_string_lossy(),
            "now": SYNTHETIC_NOW,
            "agent": "opencode",
            "forceRefresh": true
        }),
        &sources,
        &RefreshGate::new(),
    )
    .unwrap();
    let snapshots = result["snapshots"].as_array().unwrap();
    assert!(
        snapshots.is_empty(),
        "an agent with no quota source renders no entry and no placeholder"
    );

    let serialized = result.to_string();
    assert!(!serialized.contains("opencode"));
    std::fs::remove_dir_all(root).unwrap();
}

#[path = "tests_retention.rs"]
mod retention;
