//! End-to-end Dual-Mode (`AwP` Mode 1 + `Virtual-Agent` Mode 2) behavioral tests.
//!
//! Every test runs under an isolated `0700` temporary `LICOUP_HOME` whose
//! `virtual_agent_home()` resolves inside `<LICOUP_HOME>/virtual-agent`,
//! never touching real `~/.lico-up` or `~/.virtual-agent`.

use licoup_a4aa_bridge::profile_custody::{awp, shared_cooldown_book, virtual_agent};
use licoup_foundation::platform::paths::{set_portable_data_dir_override, virtual_agent_home};
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Serialize data-home override mutations within this test module so parallel
/// threads in the same binary observe their own isolated `0700` `LICOUP_HOME`.
static DATA_HOME_LOCK: Mutex<()> = Mutex::new(());

struct IsolatedHome {
    root: PathBuf,
    workspace: PathBuf,
    previous: Option<PathBuf>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl IsolatedHome {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let guard = DATA_HOME_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "licoup-va-e2e-{tag}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        let data_home = root.join("licoup-home");
        let workspace = root.join("workspace");
        fs::create_dir_all(&data_home).unwrap();
        fs::set_permissions(&data_home, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        let previous = set_portable_data_dir_override(Some(data_home));
        let _ = crate::install_environment_ports();
        super::compose();
        Self {
            root,
            workspace,
            previous,
            _lock: guard,
        }
    }
}

impl Drop for IsolatedHome {
    fn drop(&mut self) {
        set_portable_data_dir_override(self.previous.take());
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_executable(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn mode1_interactive_turn_preserves_unspecified_model_and_effort_and_applies_explicit_inline_overrides()
 {
    let home = IsolatedHome::new("mode1");
    let argv_log = home.root.join("claude-argv.log");
    let claude_bin = home.root.join("claude-synth");
    let script = format!(
        r#"#!/bin/sh
printf '%s\n' "$*" >> "{log}"
session="claude-mode1-$$"
printf '{{"type":"system","subtype":"init","session_id":"%s"}}\n' "$session"
while IFS= read -r line; do
  case "$line" in
    *"\"type\":\"user\""*)
      printf '{{"type":"result","subtype":"success","is_error":false,"session_id":"%s","result":"mode1-ok"}}\n' "$session"
      ;;
  esac
done
"#,
        log = argv_log.display()
    );
    write_executable(&claude_bin, &script);

    // Turn A: model and reasoningEffort omitted -> AwP ProfilePatch keeps
    // `model: None, effort: None` so downstream session settings are never clobbered.
    let unspecified = crate::send_agent_turn(&json!({
        "agent": "claude-code",
        "text": "hello without overrides",
        "binaryPath": claude_bin,
        "cwd": home.workspace,
        "timeoutMs": 10_000
    }))
    .expect("turn A dispatch");
    assert_eq!(unspecified["ok"], true, "turn A failed: {unspecified}");
    assert_eq!(unspecified["output"], "mode1-ok");
    assert!(
        unspecified.get("custody").is_none(),
        "interactive Mode 1 turns must not invent a Mode 2 VA custody receipt"
    );
    let sid_a = unspecified["nativeSessionId"].as_str().unwrap().to_owned();
    let _ = crate::platform::vendor_runtime::claude_code::cleanup_session(&sid_a);

    // Turn B: explicit Prism `@` inline model & effort override -> forwarded cleanly.
    let explicit = crate::send_agent_turn(&json!({
        "agent": "claude-code",
        "text": "hello with explicit inline overrides",
        "model": "claude-sonnet-4-6",
        "reasoningEffort": "high",
        "binaryPath": claude_bin,
        "cwd": home.workspace,
        "timeoutMs": 10_000
    }))
    .expect("turn B dispatch");
    assert_eq!(explicit["ok"], true, "turn B failed: {explicit}");
    let sid_b = explicit["nativeSessionId"].as_str().unwrap().to_owned();
    let _ = crate::platform::vendor_runtime::claude_code::cleanup_session(&sid_b);

    let recorded = fs::read_to_string(&argv_log).expect("argv log");
    let lines: Vec<&str> = recorded.lines().collect();
    assert_eq!(lines.len(), 2, "expected two launches, got: {recorded}");
    assert!(
        !lines[0].contains("--model") && !lines[0].contains("--effort"),
        "unspecified Mode 1 turn must not clobber downstream model/effort: {}",
        lines[0]
    );
    assert!(
        lines[1].contains("--model claude-sonnet-4-6") && lines[1].contains("--effort high"),
        "explicit Mode 1 override must forward model and effort: {}",
        lines[1]
    );
}

#[test]
fn mode2_virtual_agent_store_enforces_seal_availability_cooldown_failover_and_custody_receipt() {
    let home = IsolatedHome::new("mode2");
    let va_dir = virtual_agent_home().expect("isolated VA home");
    assert!(
        va_dir.starts_with(&home.root),
        "VA home must stay inside isolated 0700 test root: {}",
        va_dir.display()
    );
    let mode = fs::metadata(&va_dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700, "isolated VA home must be 0700");

    // Clear shared cooldown state for deterministic assertions.
    if let Ok(mut book) = shared_cooldown_book().lock() {
        *book = awp::CooldownBook::new();
    }

    let dormant_hits = home.root.join("dormant.hits");
    let codex_hits = home.root.join("codex.hits");
    let claude_argv = home.root.join("claude-backup.argv");

    let codex_bin = home.root.join("codex-quota-synth");
    write_executable(
        &codex_bin,
        &format!(
            r#"#!/bin/sh
printf '1\n' >> "{hits}"
while IFS= read -r line; do
  case "$line" in
    *"\"method\":\"initialize\""*)
      printf '{{"jsonrpc":"2.0","id":1,"result":{{"userAgent":"codex-synth"}}}}\n'
      ;;
    *"\"method\":\"account/rateLimits/read\""*)
      printf '{{"jsonrpc":"2.0","id":4,"result":{{"rateLimits":{{"supportsLunaReserve":false}}}}}}\n'
      ;;
    *"\"method\":\"thread/start\""*)
      printf '{{"jsonrpc":"2.0","id":2,"result":{{"thread":{{"id":"codex-va-thread-1"}}}}}}\n'
      ;;
    *"\"method\":\"turn/start\""*)
      printf '{{"jsonrpc":"2.0","id":3,"result":{{"turn":{{"id":"codex-va-turn-1"}}}}}}\n'
      printf '{{"jsonrpc":"2.0","method":"turn/completed","params":{{"threadId":"codex-va-thread-1","turn":{{"id":"codex-va-turn-1","status":"failed","error":{{"message":"Usage limit exceeded","codexErrorInfo":"UsageLimitExceeded"}}}}}}}}\n'
      exit 0
      ;;
  esac
done
"#,
            hits = codex_hits.display()
        ),
    );

    let claude_bin = home.root.join("claude-backup-synth");
    write_executable(
        &claude_bin,
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{argv}"
session="claude-va-backup-$$"
printf '{{"type":"system","subtype":"init","session_id":"%s"}}\n' "$session"
while IFS= read -r line; do
  case "$line" in
    *"\"type\":\"user\""*)
      printf '{{"type":"result","subtype":"success","is_error":false,"session_id":"%s","result":"handled-by-claude-backup"}}\n' "$session"
      ;;
  esac
done
"#,
            argv = claude_argv.display()
        ),
    );

    let dormant_bin = home.root.join("dormant-must-not-run");
    write_executable(
        &dormant_bin,
        &format!(
            "#!/bin/sh\nprintf '1\\n' >> \"{}\"\nexit 1\n",
            dormant_hits.display()
        ),
    );

    // Seed and seal a real Virtual-Agent store with:
    // - expired primary (`availability.notAfter = 2000-01-01`, on `copilot`)
    // - first active fallback (`codex-primary-role` on `codex`, returns UsageLimitExceeded)
    // - second active fallback (`claude-backup-role` cross-vendor on `claude`, succeeds!)
    let store = virtual_agent::Store::open(&va_dir).expect("open VA store");
    let doc: awp::RegistryDocument = serde_json::from_value(json!({
        "agents": {
            "copilot": licoup_a4aa_bridge::spec_for("copilot").unwrap(),
            "codex": licoup_a4aa_bridge::spec_for("codex").unwrap(),
            "claude": licoup_a4aa_bridge::spec_for("claude-code").unwrap()
        },
        "profiles": {
            "dormant-window-role": {
                "agent": "copilot",
                "model": "gpt-4.1"
            },
            "codex-primary-role": {
                "agent": "codex",
                "model": "gpt-5.4",
                "effort": "high",
                "instructions": "Inspect architecture invariants."
            },
            "claude-backup-role": {
                "agent": "claude",
                "model": "claude-opus-4-6",
                "effort": "medium",
                "instructions": "Serve as verified cross-vendor backup."
            }
        },
        "bindings": {
            "architect-e2e": {
                "profile": "dormant-window-role",
                "availability": { "notAfter": "2000-01-01" },
                "fallbacks": [
                    "codex-primary-role",
                    "claude-backup-role"
                ]
            }
        }
    }))
    .expect("valid RegistryDocument");
    store.save(&doc, "seed-e2e").expect("seal VA store");
    assert!(va_dir.join("registry.seal.json").is_file());

    // Side-channel tamper of `registry.json` without updating `registry.seal.json`
    // must automatically roll back to `registry.sealed.json`.
    fs::write(
        va_dir.join("registry.json"),
        b"{\"agents\":{},\"profiles\":{},\"bindings\":{}}",
    )
    .unwrap();

    let discovered = crate::domain::native_roles::list();
    let role = discovered
        .iter()
        .find(|r| r.id == "virtual-agent:binding/architect-e2e")
        .expect("sealed VA binding must be discovered after tamper rollback");
    assert!(
        role.instructions.is_empty(),
        "sealed VA instructions must not be copied into public role snapshots"
    );

    // Dispatch Turn 1 via Mode 2 Virtual-Agent binding:
    // 1. `dormant-window-role` is skipped pre-spawn (`notAfter: 2000-01-01`)
    // 2. `codex-primary-role` runs once, returns `codex_usage_limit_exceeded`,
    //    and is recorded in `awp::CooldownBook`
    // 3. `claude-backup-role` takes over across vendors with `claude-opus-4-6`
    //    (NOT Codex's `gpt-5.4`!) and returns a full `custody` receipt.
    let turn1 = crate::send_agent_turn(&json!({
        "virtualAgentBinding": "architect-e2e",
        "text": "Audit adapter alignment",
        "binaryPaths": {
            "copilot": dormant_bin,
            "codex": codex_bin,
            "claude-code": claude_bin
        },
        "cwd": home.workspace,
        "timeoutMs": 10_000
    }))
    .expect("Mode 2 Turn 1 dispatch");

    assert_eq!(turn1["ok"], true, "Mode 2 failover failed: {turn1}");
    assert_eq!(turn1["agentId"], "claude-code");
    assert_eq!(turn1["output"], "handled-by-claude-backup");
    assert!(
        !dormant_hits.exists(),
        "out-of-window primary profile must never be spawned"
    );
    let codex_count_1 = fs::read_to_string(&codex_hits).unwrap().lines().count();
    assert_eq!(
        codex_count_1, 1,
        "quota-exhausted primary fallback must run once"
    );

    let claude_args = fs::read_to_string(&claude_argv).unwrap();
    assert!(
        claude_args.contains("--model claude-opus-4-6") && !claude_args.contains("gpt-5.4"),
        "cross-vendor backup must use its own profile model without primary leakage: {claude_args}"
    );

    let custody = &turn1["custody"];
    assert_eq!(custody["selector"], "binding:architect-e2e");
    assert_eq!(custody["profile"], "claude-backup-role");
    assert!(
        custody["specHash"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
    );
    assert!(
        custody["registryHash"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
    );
    assert!(
        custody["vaVersion"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
    );
    if let Some(sid) = turn1["nativeSessionId"].as_str() {
        let _ = crate::platform::vendor_runtime::claude_code::cleanup_session(sid);
    }

    // Dispatch Turn 2 immediately: `codex-primary-role` is parked in `CooldownBook`,
    // so `resolve_custody_chain` skips it pre-spawn (codex hit counter stays 1!).
    let turn2 = crate::send_agent_turn(&json!({
        "agent": "virtual-agent:binding/architect-e2e",
        "text": "Second turn while primary is cooling down",
        "binaryPaths": {
            "copilot": dormant_bin,
            "codex": codex_bin,
            "claude-code": claude_bin
        },
        "cwd": home.workspace,
        "timeoutMs": 10_000
    }))
    .expect("Mode 2 Turn 2 dispatch");
    assert_eq!(turn2["ok"], true, "Mode 2 Turn 2 failed: {turn2}");
    assert_eq!(turn2["custody"]["profile"], "claude-backup-role");
    let codex_count_2 = fs::read_to_string(&codex_hits).unwrap().lines().count();
    assert_eq!(
        codex_count_2, 1,
        "cooled-down profile must be skipped before process spawn on subsequent turn"
    );
    if let Some(sid) = turn2["nativeSessionId"].as_str() {
        let _ = crate::platform::vendor_runtime::claude_code::cleanup_session(sid);
    }
}

#[test]
fn wave2_telostate_prism_room_triad_refuses_unverified_or_regressed_closure_supports_rewind_and_projects_telos_trajectory()
 {
    use crate::domain::client_conversation::{
        ConversationService, ConversationStore, Principal, PrincipalKind,
    };

    let home = IsolatedHome::new("wave2-telos");
    let data_home = home.root.join("licoup-home");
    let store = ConversationStore::open(&data_home).expect("open ConversationStore");
    let service = ConversationService::from_store(store.clone());

    let room = store
        .create_conversation(
            "Governed Prism Room",
            Principal {
                id: "human:owner".into(),
                kind: PrincipalKind::Human,
                display_name: "Owner".into(),
                agent_id: None,
                created_at_unix_ms: 0,
            },
        )
        .expect("create room");

    // 1. Initialize `<Origin S0, Working St, Telos S*>` triad on the room.
    let init = service
        .execute(json!({
            "action": "conversation.room.telos.init",
            "conversationId": room.id,
            "originSummary": "Clean baseline at commit abcdef1234567890",
            "baselineRef": "abcdef1234567890",
            "invariants": ["Desktop JSON-RPC contract preserved"],
            "objective": "Ship governed patch with verified tests",
            "conditions": [
                { "conditionId": "unit-tests", "description": "Unit suite passes on HEAD" },
                { "conditionId": "scope-clean", "description": "Diff stays inside allowed paths" }
            ],
            "initialFocus": "Audit target module",
            "maxWorkingSlots": 2
        }))
        .expect("telos.init");
    assert_eq!(init["ok"], true);
    assert_eq!(init["triad"]["origin"]["epoch"], 1);

    // 2. Patch working state (`St`) beyond `maxWorkingSlots = 2` -> oldest LRU slot is evicted.
    for (k, v) in [("slot_a", "1"), ("slot_b", "2"), ("slot_c", "3")] {
        let mut put = serde_json::Map::new();
        put.insert(k.to_owned(), json!(v));
        service
            .execute(json!({
                "action": "conversation.room.telos.patch",
                "conversationId": room.id,
                "focus": format!("working on {k}"),
                "putSlots": put,
            }))
            .expect("telos.patch");
    }
    let read_after_lru = service
        .execute(json!({
            "action": "conversation.room.telos.read",
            "conversationId": room.id,
        }))
        .expect("telos.read");
    let slots = read_after_lru["triad"]["working"]["slots"]
        .as_object()
        .unwrap();
    assert_eq!(slots.len(), 2);
    assert!(!slots.contains_key("slot_a"));
    assert!(slots.contains_key("slot_b"));
    assert!(slots.contains_key("slot_c"));

    // Verify anchor context is cleanly formatted for governed Prism room workcards.
    let anchor_block = store
        .governance()
        .unwrap()
        .format_anchor_context(&room.id)
        .unwrap()
        .expect("anchor block present");
    assert!(anchor_block.contains("[Room Telos Anchor — epoch 1 | status active]"));
    assert!(anchor_block.contains("Origin (S0): Clean baseline at commit abcdef1234567890"));
    assert!(anchor_block.contains("unsatisfied: unit-tests, scope-clean"));

    // 3. Attempting closure without evidence is refused (`telostate_unsatisfied_conditions`).
    let unclosed = service
        .execute(json!({
            "action": "conversation.room.telos.close",
            "conversationId": room.id,
            "headSha": "abcdef1234567890",
        }))
        .unwrap_err();
    assert!(
        unclosed
            .to_string()
            .contains("telostate_unsatisfied_conditions"),
        "expected unsatisfied conditions refusal, got: {unclosed}"
    );

    // 4. Rewind `St` back to `S0` clears drifted working slots while preserving `S0`.
    let rewound = service
        .execute(json!({
            "action": "conversation.room.telos.rewind",
            "conversationId": room.id,
            "reason": "discard drifted scratch slots",
        }))
        .expect("telos.rewind");
    assert!(
        rewound["triad"]["working"]["slots"]
            .as_object()
            .unwrap()
            .is_empty()
    );
    assert_eq!(rewound["triad"]["working"]["rewind_count"], 1);
    assert_eq!(
        rewound["triad"]["origin"]["baseline_ref"],
        "abcdef1234567890"
    );

    // 5. Satisfying conditions with unverified text without AOR `VerifyGate` evidence is
    //    refused by `CloseGate` (`aor_close_refused:close.verification_missing`).
    for cid in ["scope-clean", "unit-tests"] {
        service
            .execute(json!({
                "action": "conversation.room.telos.evidence",
                "conversationId": room.id,
                "conditionId": cid,
                "evidenceRef": "note:unverified-claim",
            }))
            .expect("record unverified claim");
    }
    let unverified_close = service
        .execute(json!({
            "action": "conversation.room.telos.close",
            "conversationId": room.id,
            "headSha": "abcdef1234567890",
        }))
        .unwrap_err();
    assert_eq!(
        unverified_close.to_string(),
        "aor_close_refused:close.verification_missing"
    );

    // 6. Record digest-bound AOR `VerificationEvidence` (`EventKind::Verify`) onto `unit-tests`.
    let bound_ev = service
        .execute(json!({
            "action": "conversation.room.telos.evidence",
            "conversationId": room.id,
            "conditionId": "unit-tests",
            "verifyCommand": "cargo test -p licoup",
            "headSha": "abcdef1234567890",
            "verifyResult": "pass",
        }))
        .expect("record AOR verification evidence");
    assert_eq!(bound_ev["verification"]["passed"], true);

    // 7. Baseline regression (`S0` invariant broken) still refuses closure.
    let regressed_close = service
        .execute(json!({
            "action": "conversation.room.telos.close",
            "conversationId": room.id,
            "headSha": "abcdef1234567890",
            "baselineRegressed": true,
        }))
        .unwrap_err();
    assert!(
        regressed_close
            .to_string()
            .contains("telostate_baseline_regression")
    );

    // 8. Valid non-regressed close with digest-verified AOR evidence succeeds!
    let closed = service
        .execute(json!({
            "action": "conversation.room.telos.close",
            "conversationId": room.id,
            "headSha": "abcdef1234567890",
            "baselineRegressed": false,
        }))
        .expect("verified close");
    assert_eq!(closed["triad"]["status"], "closed");

    // 9. Read-only `(S0 -> S*, outcome_truth)` trajectory projection snapshot.
    let projected = service
        .execute(json!({
            "action": "conversation.room.telos.project",
            "conversationId": room.id,
        }))
        .expect("telos.project");
    let snap = &projected["projection"];
    assert_eq!(snap["outcomeTruth"], "verified_closed");
    assert_eq!(snap["origin"]["baseline_ref"], "abcdef1234567890");
    assert_eq!(snap["workingRewindCount"], 1);
    assert!(
        snap["verificationArtifacts"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    );
    assert!(
        snap["gateRecords"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["gate"] == "close")
    );
}

#[test]
fn wave2_aor_workcard_and_workflow_boundaries_enforce_idle_spin_and_retry_circuit_breakers_without_touching_internal_agent_tools()
 {
    use crate::domain::client_conversation::{
        ConversationService, ConversationStore, Principal, PrincipalKind,
    };
    use licoup_conversation::governance::{ConditionInput, CreateTriadRequest, OutcomeTruth};
    use licoup_workflow_runtime::StrategyService;

    let home = IsolatedHome::new("wave2-aor");
    let data_home = home.root.join("licoup-home");

    // --- Part A: Prism `workcard` outer boundary loop breakers ---
    let store = ConversationStore::open(&data_home).expect("open ConversationStore");
    let service = ConversationService::from_store(store.clone());
    let room = store
        .create_conversation(
            "AOR Boundary Room",
            Principal {
                id: "human:owner".into(),
                kind: PrincipalKind::Human,
                display_name: "Owner".into(),
                agent_id: None,
                created_at_unix_ms: 0,
            },
        )
        .unwrap();

    // Synthetic Claude executable whose behavior is driven by prompt keywords:
    // - "INTERNAL_TOOLS": simulates multiple internal tool calls inside a single turn and succeeds with output -> ALLOWED!
    // - "EMPTY_SPIN": returns empty result string (`""`) with zero file/blackboard progress -> trips idle-spin after 3 turns!
    // - "HARD_FAIL": returns `is_error: true` -> trips retry-loop circuit breaker after 3 identical failures!
    let claude_hits = home.root.join("workcard-claude.hits");
    let claude_bin = home.root.join("claude-boundary-synth");
    write_executable(
        &claude_bin,
        &format!(
            r#"#!/bin/sh
printf '1\n' >> "{hits}"
session="claude-aor-$$"
printf '{{"type":"system","subtype":"init","session_id":"%s"}}\n' "$session"
while IFS= read -r line; do
  case "$line" in
    *"EMPTY_SPIN"*)
      printf '{{"type":"result","subtype":"success","is_error":false,"session_id":"%s","result":"   "}}\n' "$session"
      exit 0
      ;;
    *"HARD_FAIL"*)
      printf '{{"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"%s","errors":["compile_failed"]}}\n' "$session"
      exit 1
      ;;
    *"\"type\":\"user\""*)
      printf '{{"type":"assistant","session_id":"%s","message":{{"role":"assistant","content":[{{"type":"tool_use","id":"t1","name":"Read","input":{{}}}},{{"type":"tool_use","id":"t2","name":"Grep","input":{{}}}}]}}}}\n' "$session"
      printf '{{"type":"result","subtype":"success","is_error":false,"session_id":"%s","result":"completed after parallel internal tools"}}\n' "$session"
      exit 0
      ;;
  esac
done
"#,
            hits = claude_hits.display()
        ),
    );

    // Register synthetic `claude-code` binary as highest-priority healthy source via binaryPath?
    // `conversation.room.summon` routes through `agent_port::send`; let's pass a custom `PrismRuntime`
    // forwarding `binaryPath` onto `agent_port::send` so real adapter protocol parsing + AOR workcard boundaries run end-to-end!
    struct BinForwardingRuntime {
        bin: PathBuf,
        cwd: PathBuf,
    }
    impl crate::domain::client_conversation::PrismRuntime for BinForwardingRuntime {
        fn submit(&self, job: Box<dyn FnOnce() + Send>) -> anyhow::Result<()> {
            job();
            Ok(())
        }
        fn kick(&self, _room: &str, _assistant: &str) {}
        fn send(
            &self,
            params: &serde_json::Value,
        ) -> Result<serde_json::Value, crate::platform::runtime_adapters::RuntimeAdapterError>
        {
            let mut forwarded = params.clone();
            forwarded["binaryPath"] = json!(self.bin);
            forwarded["cwd"] = json!(self.cwd);
            forwarded["workingDirectory"] = json!(self.cwd);
            crate::agent_port::send(&forwarded)
        }
    }

    let service = service.with_prism_runtime(std::sync::Arc::new(BinForwardingRuntime {
        bin: claude_bin.clone(),
        cwd: home.workspace.clone(),
    }));

    // 1. Multi-tool turn inside an Agent executes completely unhindered!
    for i in 0..4 {
        let ok_turn = service
            .execute(json!({
                "action": "conversation.room.summon",
                "conversationId": room.id,
                "agentId": "claude-code",
                "posture": "workcard",
                "freshSession": true,
                "prompt": format!("INTERNAL_TOOLS check {i}"),
            }))
            .expect("normal multi-tool workcard turn must succeed");
        assert_eq!(ok_turn["ok"], true);
    }

    // 2. Three consecutive zero-progress workcard turns (`EMPTY_SPIN`) trip `loop.idle_spin_exceeded`,
    //    and the 4th summon is blocked pre-dispatch at the workcard boundary!
    for _ in 0..3 {
        let spin_turn = service
            .execute(json!({
                "action": "conversation.room.summon",
                "conversationId": room.id,
                "agentId": "claude-code",
                "posture": "workcard",
                "freshSession": true,
                "prompt": "EMPTY_SPIN",
            }))
            .expect("spin turn settles");
        assert_eq!(spin_turn["ok"], true);
    }
    let hits_before_blocked_spin = fs::read_to_string(&claude_hits).unwrap().lines().count();
    let blocked_spin = service
        .execute(json!({
            "action": "conversation.room.summon",
            "conversationId": room.id,
            "agentId": "claude-code",
            "posture": "workcard",
            "freshSession": true,
            "prompt": "EMPTY_SPIN",
        }))
        .unwrap_err();
    assert_eq!(blocked_spin.to_string(), "prism_aor_idle_spin_exceeded");
    let hits_after_blocked_spin = fs::read_to_string(&claude_hits).unwrap().lines().count();
    assert_eq!(
        hits_before_blocked_spin, hits_after_blocked_spin,
        "tripped idle-spin gate must block before spawning another specialist process"
    );

    // 3. Three consecutive failing workcard turns (`HARD_FAIL`) on a second room trip `loop.retry_circuit_open`,
    //    blocking the 4th summon pre-dispatch!
    let room2 = store
        .create_conversation(
            "AOR Retry Circuit Room",
            Principal {
                id: "human:owner".into(),
                kind: PrincipalKind::Human,
                display_name: "Owner".into(),
                agent_id: None,
                created_at_unix_ms: 0,
            },
        )
        .unwrap();
    for _ in 0..3 {
        let fail_turn = service
            .execute(json!({
                "action": "conversation.room.summon",
                "conversationId": room2.id,
                "agentId": "claude-code",
                "posture": "workcard",
                "freshSession": true,
                "prompt": "HARD_FAIL",
            }))
            .expect("failing workcard settles");
        assert_eq!(fail_turn["ok"], false);
    }
    let hits_before_blocked_retry = fs::read_to_string(&claude_hits).unwrap().lines().count();
    let blocked_retry = service
        .execute(json!({
            "action": "conversation.room.summon",
            "conversationId": room2.id,
            "agentId": "claude-code",
            "posture": "workcard",
            "freshSession": true,
            "prompt": "HARD_FAIL",
        }))
        .unwrap_err();
    assert_eq!(blocked_retry.to_string(), "prism_aor_retry_circuit_open");
    let hits_after_blocked_retry = fs::read_to_string(&claude_hits).unwrap().lines().count();
    assert_eq!(
        hits_before_blocked_retry, hits_after_blocked_retry,
        "open retry circuit breaker must refuse pre-dispatch without launching a subprocess"
    );

    // --- Part B: `StrategyService` (`licoup-workflow-runtime`) shared governance authority ---
    let workflow_service = StrategyService::open(&data_home).expect("open StrategyService");
    let gov = workflow_service
        .governance()
        .expect("workflow governance hub");
    gov.create_triad(CreateTriadRequest {
        telos_id: "workflow:run-gov-1".into(),
        origin_summary: "Workflow baseline S0".into(),
        baseline_ref: Some("deadbeefcafe1234".into()),
        invariants: vec!["no unverified workflow closure".into()],
        objective: "Complete governed workflow delivery".into(),
        conditions: vec![ConditionInput {
            condition_id: "regression-pass".into(),
            description: "Verification command passes on HEAD".into(),
        }],
        initial_focus: None,
        max_working_slots: Some(8),
    })
    .unwrap();
    gov.record_evidence(licoup_conversation::governance::RecordEvidenceRequest {
        telos_id: "workflow:run-gov-1".into(),
        condition_id: "regression-pass".into(),
        evidence_ref: "claim:unverified".into(),
        evidence_digest: None,
    })
    .unwrap();
    let wf_refused = gov
        .try_close_governed_triad(
            "workflow:run-gov-1",
            None,
            Some("deadbeefcafe1234"),
            false,
            Some("run-gov-1"),
        )
        .unwrap_err();
    assert_eq!(
        wf_refused.to_string(),
        "aor_close_refused:close.verification_missing"
    );

    let wf_verify = gov
        .record_verification(
            "workflow:run-gov-1",
            "cargo test --workspace",
            "deadbeefcafe1234",
            "pass",
            Some("run-gov-1"),
        )
        .unwrap();
    assert!(wf_verify.passed);
    gov.record_evidence(licoup_conversation::governance::RecordEvidenceRequest {
        telos_id: "workflow:run-gov-1".into(),
        condition_id: "regression-pass".into(),
        evidence_ref: wf_verify.artifact.clone().unwrap(),
        evidence_digest: wf_verify.sha256.clone(),
    })
    .unwrap();
    let wf_closed = gov
        .try_close_governed_triad(
            "workflow:run-gov-1",
            None,
            Some("deadbeefcafe1234"),
            false,
            Some("run-gov-1"),
        )
        .unwrap();
    assert_eq!(
        wf_closed.status,
        licoup_conversation::governance::TriadStatus::Closed
    );
    let wf_proj =
        licoup_conversation::governance::TelosTrajectoryObservationSource::project_telos_trajectory(
            gov.as_ref(),
            "workflow:run-gov-1",
            Some("run-gov-1"),
            32,
        )
        .unwrap()
        .unwrap();
    assert_eq!(wf_proj.outcome_truth, OutcomeTruth::VerifiedClosed);
}

#[test]
fn wave2_metera_balance_window_depleted_advances_virtual_agent_fallbacks_pre_spawn_while_preserving_mode1_interactive_model_transparency()
 {
    let home = IsolatedHome::new("wave2-quota");
    let data_home = home.root.join("licoup-home");
    let va_dir = virtual_agent_home().expect("isolated VA home");

    if let Ok(mut book) = shared_cooldown_book().lock() {
        *book = awp::CooldownBook::new();
    }

    let codex_hits = home.root.join("codex-depleted.hits");
    let codex_models = home.root.join("codex-depleted.models");
    let claude_hits = home.root.join("claude-fallback.hits");

    let codex_bin = home.root.join("codex-live-synth");
    write_executable(
        &codex_bin,
        &format!(
            r#"#!/bin/sh
printf '1\n' >> "{hits}"
while IFS= read -r line; do
  case "$line" in
    *"\"method\":\"initialize\""*)
      printf '{{"jsonrpc":"2.0","id":1,"result":{{"userAgent":"codex-synth"}}}}\n'
      ;;
    *"\"method\":\"account/rateLimits/read\""*)
      printf '{{"jsonrpc":"2.0","id":4,"result":{{"rateLimits":{{"supportsLunaReserve":false}}}}}}\n'
      ;;
    *"\"method\":\"thread/start\""*)
      printf '%s\n' "$line" >> "{models}"
      printf '{{"jsonrpc":"2.0","id":2,"result":{{"thread":{{"id":"codex-mode1-thread"}}}}}}\n'
      ;;
    *"\"method\":\"turn/start\""*)
      printf '%s\n' "$line" >> "{models}"
      printf '{{"jsonrpc":"2.0","id":3,"result":{{"turn":{{"id":"codex-mode1-turn"}}}}}}\n'
      printf '{{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{{"threadId":"codex-mode1-thread","turnId":"codex-mode1-turn","itemId":"msg-1","delta":"codex-mode1-executed"}}}}\n'
      printf '{{"jsonrpc":"2.0","method":"item/completed","params":{{"threadId":"codex-mode1-thread","turnId":"codex-mode1-turn","item":{{"type":"agentMessage","id":"msg-1","text":"codex-mode1-executed"}}}}}}\n'
      printf '{{"jsonrpc":"2.0","method":"turn/completed","params":{{"threadId":"codex-mode1-thread","turn":{{"id":"codex-mode1-turn","status":"completed"}}}}}}\n'
      exit 0
      ;;
  esac
done
"#,
            hits = codex_hits.display(),
            models = codex_models.display()
        ),
    );

    let claude_bin = home.root.join("claude-quota-fallback-synth");
    write_executable(
        &claude_bin,
        &format!(
            r#"#!/bin/sh
printf '1\n' >> "{hits}"
session="claude-qfb-$$"
printf '{{"type":"system","subtype":"init","session_id":"%s"}}\n' "$session"
while IFS= read -r line; do
  case "$line" in
    *"\"type\":\"user\""*)
      printf '{{"type":"result","subtype":"success","is_error":false,"session_id":"%s","result":"claude-fallback-served"}}\n' "$session"
      ;;
  esac
done
"#,
            hits = claude_hits.display()
        ),
    );

    // 1. Seal a Virtual-Agent role binding: primary `codex-primary` (`codex`), fallback `claude-fallback` (`claude-code`).
    let store = virtual_agent::Store::open(&va_dir).unwrap();
    let doc: awp::RegistryDocument = serde_json::from_value(json!({
        "agents": {
            "codex": licoup_a4aa_bridge::spec_for("codex").unwrap(),
            "claude": licoup_a4aa_bridge::spec_for("claude-code").unwrap()
        },
        "profiles": {
            "codex-primary": {
                "agent": "codex",
                "model": "gpt-5.4",
                "effort": "high"
            },
            "claude-fallback": {
                "agent": "claude",
                "model": "claude-sonnet-4-6",
                "effort": "medium"
            }
        },
        "bindings": {
            "quota-aware-worker": {
                "profile": "codex-primary",
                "fallbacks": ["claude-fallback"]
            }
        }
    }))
    .unwrap();
    store.save(&doc, "seed-quota-e2e").unwrap();

    // 2. Seed a `balance-detector` `BoundBalance` depleted `weekly` quota window on `codex`
    //    (`used_percent = 100.0` -> `remaining_percent = "0"`, future `resets_at`).
    let now_rfc3339 = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let bound = crate::domain::provider_quota::seed_bound_quota_snapshot(
        &data_home,
        "codex",
        100.0,
        "weekly",
        Some("2099-01-01T00:00:00Z"),
        &now_rfc3339,
    )
    .expect("seed depleted BoundBalance");
    assert_eq!(bound.binding.provider_ref, "licoup.codex");

    // 3. Mode 2 (`Virtual-Agent` `session/open` + `send`):
    //    `session/open` immediately advances to `claude-fallback` without touching `codex`!
    let opened = crate::agent_port::open_or_resume(&json!({
        "virtualAgentBinding": "quota-aware-worker"
    }))
    .expect("VA session/open");
    assert_eq!(opened["ok"], true);
    assert_eq!(opened["agentId"], "claude-code");
    assert_eq!(opened["custody"]["profile"], "claude-fallback");
    assert_eq!(opened["quotaFailover"]["signal"], "balance_window_depleted");

    let va_turn = crate::send_agent_turn(&json!({
        "virtualAgentBinding": "quota-aware-worker",
        "text": "Run automated background review",
        "binaryPaths": {
            "codex": codex_bin,
            "claude-code": claude_bin
        },
        "cwd": home.workspace,
        "timeoutMs": 10_000
    }))
    .expect("VA send with depleted primary");
    assert_eq!(va_turn["ok"], true, "VA turn failed: {va_turn}");
    assert_eq!(va_turn["agentId"], "claude-code");
    assert_eq!(va_turn["output"], "claude-fallback-served");
    assert_eq!(va_turn["custody"]["profile"], "claude-fallback");
    assert_eq!(
        va_turn["quotaFailover"]["signal"],
        "balance_window_depleted"
    );
    assert!(
        !codex_hits.exists(),
        "Mode 2 VA dispatch must skip `balance_window_depleted` primary pre-spawn (0 launches)!"
    );
    assert_eq!(fs::read_to_string(&claude_hits).unwrap().lines().count(), 1);
    if let Some(sid) = va_turn["nativeSessionId"].as_str() {
        let _ = crate::platform::vendor_runtime::claude_code::cleanup_session(sid);
    }

    // 4. Mode 1 (Interactive 1:1 Chat with explicit user-chosen `codex` + `gpt-5.4`):
    //    MUST NOT silently swap the user's chosen model! Executes `codex` with `gpt-5.4`
    //    AND surfaces transparent `quotaObservation` (`signal: "balance_window_depleted"`).
    let interactive_turn = crate::send_agent_turn(&json!({
        "agent": "codex",
        "model": "gpt-5.4",
        "text": "Explicit user 1:1 interactive message",
        "binaryPath": codex_bin,
        "cwd": home.workspace,
        "timeoutMs": 10_000
    }))
    .expect("Mode 1 interactive turn");
    assert_eq!(
        interactive_turn["ok"], true,
        "Mode 1 turn failed: {interactive_turn}"
    );
    assert_eq!(interactive_turn["agentId"], "codex");
    assert_eq!(interactive_turn["output"], "codex-mode1-executed");
    assert_eq!(
        interactive_turn["quotaObservation"]["signal"],
        "balance_window_depleted"
    );
    assert_eq!(interactive_turn["quotaObservation"]["agentId"], "codex");
    assert_eq!(interactive_turn["quotaObservation"]["window"], "weekly");
    assert_eq!(
        interactive_turn["quotaObservation"]["action"],
        "transparent_notice_only"
    );
    assert_eq!(fs::read_to_string(&codex_hits).unwrap().lines().count(), 1);
    let recorded_models = fs::read_to_string(&codex_models).unwrap();
    assert!(
        recorded_models.contains("\"gpt-5.4\""),
        "user-selected model must never be clobbered or swapped: {recorded_models}"
    );

    // 5. Window replenishment (`used_percent = 25.0`): `session/open` automatically
    //    re-admits `codex-primary` once `balance-detector` observes healthy balance!
    crate::domain::provider_quota::seed_bound_quota_snapshot(
        &data_home,
        "codex",
        25.0,
        "weekly",
        Some("2099-01-08T00:00:00Z"),
        &now_rfc3339,
    )
    .expect("seed replenished BoundBalance");
    let reopened = crate::agent_port::open_or_resume(&json!({
        "virtualAgentBinding": "quota-aware-worker"
    }))
    .expect("VA session/open after replenishment");
    assert_eq!(reopened["agentId"], "codex");
    assert_eq!(reopened["custody"]["profile"], "codex-primary");
    assert!(reopened.get("quotaFailover").is_none());
}
