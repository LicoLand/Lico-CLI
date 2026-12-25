//! The replay arms this host composes, and the corpus checks that drive them.
//!
//! `lico-agent-adapter-sdk` owns the shared replay harness — corpus
//! resolution, the recorded-frame model, the fail-closed properties and the
//! projection comparison. This tree owns the arms: one per Agent, each
//! constructing the same parser that Agent's production driver constructs.
//!
//! The arms are compiled for the test build only, exactly as they were before
//! the SDK split, because the harness is a test surface and a production build
//! calls no arm. The checks below are the family's own: they are a claim about
//! the composition of the thirteen parsers, so they live where both halves —
//! the parsers and the corpus — are in view, and they keep the crate-test paths
//! the fixture tools filter on.

pub(in crate::platform) mod adapters;

pub(in crate::platform) use lico_agent_adapter_sdk::replay::FrameReplay;

use lico_agent_adapter_sdk::replay::{
    fixture_document, fixture_root, record_projections, recording_root, replay, replay_corpus,
};

/// The parser set the family checks drive: the host's registrations and the
/// replay arms that belong to them.
pub(in crate::platform) fn replay_parser_set() -> lico_agent_adapter_sdk::port::AdapterParserSet {
    lico_agent_adapter_sdk::port::AdapterParserSet {
        registrations: super::adapters::registrations,
        replay: adapters::replay_arm_for_scenario,
    }
}

/// Projection recorder. Not a check: it rewrites the projections of a corpus
/// copy from the real parsers, and the tool that owns fixture generation runs
/// it before a fixture can be reviewed. It never runs in the normal test set.
#[test]
#[ignore = "recorder: rewrites fixture projections from the real parsers"]
fn adapter_replay_record_projections() {
    let root = recording_root();
    let recorded = record_projections(&replay_parser_set(), &root);
    assert!(
        recorded > 0,
        "no replay fixtures found under {root:?}: nothing was recorded"
    );
    println!("recorded projections for {recorded} fixtures under {root:?}");
}

#[test]
fn adapter_replay_corpus_is_complete_and_frame_deterministic() {
    let _ = replay_corpus(&replay_parser_set(), &fixture_root());
}

#[test]
fn corpus_digests_cover_redacted_content_including_parser_projections() {
    use lico_agent_adapter_sdk::replay::{SCENARIOS, registered_adapters};
    use sha2::{Digest, Sha256};
    let root = fixture_root();
    let adapters = registered_adapters(&replay_parser_set());
    assert!(!adapters.is_empty());
    for adapter in adapters {
        for scenario in SCENARIOS {
            let mut content = fixture_document(&root, &adapter, scenario);
            let fields = content.as_object_mut().unwrap();
            let redaction = fields.remove("redaction").expect("fixture redaction");
            assert_eq!(
                redaction["algorithm"], "lico-transcript-redaction-v1",
                "{adapter}/{scenario}"
            );
            // Review attestations are added after the redacted content is hashed.
            fields.remove("review");
            fields["provenance"]
                .as_object_mut()
                .unwrap()
                .remove("humanReviewed");
            content.sort_all_objects();
            let digest = Sha256::digest(serde_json::to_vec(&content).unwrap());
            assert_eq!(
                redaction["contentSha256"],
                format!("sha256:{digest:x}"),
                "{adapter}/{scenario}"
            );
        }
    }
}

#[test]
fn native_resume_uses_launch_context_not_a_fresh_handshake() {
    use lico_agent_adapter_sdk::replay::{recorded_frames, registered_adapters};

    let set = replay_parser_set();
    let adapters = registered_adapters(&set);
    assert_eq!(adapters.len(), 14);
    for adapter in adapters {
        let (fresh_id, rejection) = match adapter.as_str() {
            "codex" => (
                "fresh-synthetic-thread",
                "codex_thread_resume_identity_mismatch",
            ),
            "claude-code" => ("fresh-synthetic-session", "claude_code_session_mismatch"),
            "antigravity" => (
                "11111111-2222-3333-4444-555555555555",
                "antigravity_cli_session_drift",
            ),
            "lico-agent" => (
                "11111111-2222-3333-4444-555555555555",
                "lico_agent_session_identity_mismatch",
            ),
            "deepseek-harness" => ("session-1", "session_mismatch"),
            "pi" => ("pi-synthetic-1", ""),
            "opencode" => ("open-1", "acp_session_id_mismatch"),
            "kilo-code" => ("kilo-1", "acp_session_id_mismatch"),
            "hermes" => ("fresh-session", "hermes_acp_session_mismatch"),
            "openclaw" => (
                "agent:main:acp:fresh-session",
                "openclaw_acp_session_mismatch",
            ),
            "copilot" | "kimi-code" | "devin" | "factory" => {
                ("fresh-session", "acp_session_id_mismatch")
            }
            other => panic!("missing launch expectation for {other}"),
        };
        let fresh = fixture_document(&fixture_root(), &adapter, "normal-turn");
        for mutate in [false, true] {
            let mut frames = recorded_frames(&fresh, &adapter, "normal-turn");
            if mutate {
                let target = if fresh_id.starts_with("11111111-") {
                    "99999999-9999-4999-8999-999999999999"
                } else {
                    "unrelated-fresh-session-99"
                };
                assert!(frames.iter().any(|frame| frame.payload.contains(fresh_id)));
                for frame in &mut frames {
                    frame.payload = frame.payload.replace(fresh_id, target);
                }
            }
            let mut arm = set.replay_for_scenario(&adapter, "native-resume").unwrap();
            let mut effects = Vec::new();
            for frame in &frames {
                effects.extend(arm.feed(frame).unwrap());
                if effects
                    .iter()
                    .any(|e| e.get("error").is_some() || e.get("fail").is_some())
                {
                    break;
                }
            }
            if adapter == "pi" {
                assert!(
                    effects.is_empty(),
                    "without switch_session no prompt is sent: {effects:?}"
                );
            } else {
                assert!(
                    effects
                        .iter()
                        .any(|e| e["error"] == rejection || e["fail"]["error"] == rejection),
                    "{adapter}: {effects:?}"
                );
            }
            if matches!(
                adapter.as_str(),
                "copilot" | "hermes" | "kimi-code" | "openclaw" | "devin" | "factory"
            ) {
                let request = &effects[0]["message"];
                assert_eq!(request["method"], "session/load", "{adapter}");
                let requested = if adapter == "openclaw" {
                    "agent:main:acp:native-session"
                } else {
                    "native-session"
                };
                assert_eq!(request["params"]["sessionId"], requested);
                assert!(
                    !effects
                        .iter()
                        .any(|e| e["message"]["method"] == "session/prompt")
                );
            }
        }
    }
}

#[test]
fn adapter_replay_rejects_a_projection_the_parser_did_not_produce() {
    let root = fixture_root();
    let mut document = fixture_document(&root, "codex", "streaming-interruption");
    document["frames"][1]["projection"] = serde_json::json!([{"effect": "never-recorded-fact"}]);
    let error = replay(
        &replay_parser_set(),
        &document,
        "codex",
        "streaming-interruption",
    )
    .expect_err("a projection the parser does not produce must fail replay");
    assert!(
        error.contains("adapter=codex scenario=streaming-interruption frame=1"),
        "unexpected projection attribution: {error}"
    );
    assert!(
        error.contains("projection mismatch"),
        "unexpected projection failure: {error}"
    );
}

#[test]
fn adapter_replay_attributes_a_drifted_frame_to_its_exact_index() {
    let root = fixture_root();
    let mut document = fixture_document(&root, "claude-code", "normal-turn");
    // The terminal frame is the one whose drift can only show on itself: an
    // earlier frame carries the identity and prompt acknowledgement the later
    // frames are checked against, so a parser that rejects it reports the
    // first frame that no longer matches rather than the frame that was edited.
    let drifted = document["frames"]
        .as_array()
        .expect("fixture frames")
        .len()
        .checked_sub(1)
        .expect("fixture has a frame");
    document["frames"][drifted]["payload"] =
        serde_json::json!(r#"{"type":"unknown-vendor-frame"}"#);
    let error = replay(
        &replay_parser_set(),
        &document,
        "claude-code",
        "normal-turn",
    )
    .expect_err("a drifted frame must fail replay");
    assert!(
        error.contains(&format!(
            "adapter=claude-code scenario=normal-turn frame={drifted}"
        )),
        "unexpected drift attribution: {error}"
    );
}

#[test]
#[should_panic(expected = "projection missing")]
fn adapter_replay_fails_closed_on_an_unrecorded_frame() {
    let document = serde_json::json!({
        "frames": [{
            "index": 0,
            "direction": "agent-to-client",
            "channel": "stdio-jsonrpc",
            "payload": "{}",
        }],
    });
    let _ = replay(&replay_parser_set(), &document, "codex", "normal-turn");
}
