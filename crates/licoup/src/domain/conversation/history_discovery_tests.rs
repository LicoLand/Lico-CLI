use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_root(label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!("lico-conversation-discovery-{label}-{nonce}"))
}

#[test]
fn discovery_accepts_history_and_prunes_non_history_trees() {
    let root = temp_root("bounded");
    fs::create_dir_all(root.join("sessions")).unwrap();
    fs::create_dir_all(root.join("node_modules/package")).unwrap();
    fs::write(root.join("sessions/session.jsonl"), b"{}\n").unwrap();
    fs::write(root.join("node_modules/package/ignored.jsonl"), b"{}\n").unwrap();
    let roots = [HistoryRoot {
        path: root.clone(),
        source_kind: "test".to_owned(),
        explicitly_selected: false,
    }];
    let discovery = discover_history_files(
        HistoryAdapter::Codex,
        &roots,
        HistoryDiscoveryOptions::default(),
    );
    assert_eq!(discovery.candidates.len(), 1);
    assert!(
        discovery
            .skipped
            .iter()
            .any(|skip| skip["reason"] == "excluded_non_history_directory")
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn kilo_auto_discovery_skips_non_session_trees_but_honors_explicit_roots() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join(".local/share/kilo");
    for directory in [
        "tasks/123",
        "storage/session/abc",
        "storage/cache",
        "extensions",
        "globalStorage",
        "log",
        "cache",
    ] {
        let dir = root.join(directory);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("session.jsonl"), b"{}\n").unwrap();
    }
    fs::write(root.join("kilo.db"), b"").unwrap();
    let discover = |params| {
        discover_history_files(
            HistoryAdapter::KiloCode,
            &super::super::source_catalog::history_roots(HistoryAdapter::KiloCode, &params),
            HistoryDiscoveryOptions::default(),
        )
    };
    let auto = discover(json!({"homeDir":home.path()}));
    assert_eq!(auto.files_seen, 3);
    assert!(auto.candidates.iter().any(|c| c.path.ends_with("kilo.db")));
    assert!(
        auto.candidates
            .iter()
            .any(|c| c.path.ends_with("tasks/123/session.jsonl"))
    );
    assert!(
        auto.candidates
            .iter()
            .any(|c| c.path.ends_with("storage/session/abc/session.jsonl"))
    );
    let selected = discover(json!({"root":root}));
    assert_eq!(selected.files_seen, 8);
}

#[test]
fn discovery_does_not_stat_denied_network_volumes() {
    fn posix(parts: &[&str]) -> PathBuf {
        PathBuf::from(format!("/{}", parts.join("/")))
    }
    let discovery = discover_history_files(
        HistoryAdapter::Codex,
        &[HistoryRoot {
            path: posix(&["Volumes", "team-share", "sessions"]),
            source_kind: "codex-session-store".to_owned(),
            explicitly_selected: false,
        }],
        HistoryDiscoveryOptions::default(),
    );
    assert!(discovery.candidates.is_empty());
    assert!(
        discovery
            .skipped
            .iter()
            .any(|skip| skip["reason"] == "denied_personal_location")
    );
}

#[test]
fn explicitly_selected_root_is_not_rejected_as_automatic_discovery() {
    let path = PathBuf::from(format!(
        "/{}",
        ["Volumes", "selected", "sessions"].join("/")
    ));
    let discovery = discover_history_files(
        HistoryAdapter::Codex,
        &[HistoryRoot {
            path,
            source_kind: "codex-session-store".to_owned(),
            explicitly_selected: true,
        }],
        HistoryDiscoveryOptions::default(),
    );
    assert!(
        !discovery
            .skipped
            .iter()
            .any(|skip| skip["reason"] == "denied_personal_location")
    );
}

#[cfg(unix)]
#[test]
fn discovery_does_not_follow_symlink_into_personal_library() {
    let Some(home) = licoup_foundation::platform::paths::user_home_from_env() else {
        return;
    };
    let root = temp_root("symlink-escape");
    fs::create_dir_all(&root).unwrap();
    let link = root.join("escaped-session.jsonl");
    std::os::unix::fs::symlink(home.join("Desktop").join("secret-session.jsonl"), &link).unwrap();
    let discovery = discover_history_files(
        HistoryAdapter::Codex,
        &[HistoryRoot {
            path: root.clone(),
            source_kind: "codex-session-store".to_owned(),
            explicitly_selected: false,
        }],
        HistoryDiscoveryOptions::default(),
    );
    assert!(discovery.candidates.is_empty());
    assert!(
        discovery
            .skipped
            .iter()
            .any(|skip| skip["reason"] == "denied_symlink_escape")
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn exact_codex_discovery_only_keeps_the_requested_rollout() {
    let root = temp_root("exact");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("rollout-wanted.jsonl"), b"{}\n").unwrap();
    fs::write(root.join("rollout-other.jsonl"), b"{}\n").unwrap();
    let roots = [HistoryRoot {
        path: root.clone(),
        source_kind: "codex-session-store".to_owned(),
        explicitly_selected: false,
    }];
    let discovery = discover_history_files(
        HistoryAdapter::Codex,
        &roots,
        HistoryDiscoveryOptions {
            archive_mode: false,
            exact_session_ids: vec!["wanted".to_owned()],
        },
    );
    assert_eq!(discovery.candidates.len(), 1);
    assert!(
        discovery.candidates[0]
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.contains("wanted"))
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn exact_codex_discovery_rejects_substring_identity_collisions() {
    let root = temp_root("exact-codex-collision");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("rollout-2026-wanted.jsonl"), b"{}\n").unwrap();
    fs::write(root.join("rollout-2026-wanted-extra.jsonl"), b"{}\n").unwrap();
    let discovery = discover_history_files(
        HistoryAdapter::Codex,
        &[HistoryRoot {
            path: root.clone(),
            source_kind: "codex-session-store".to_owned(),
            explicitly_selected: false,
        }],
        HistoryDiscoveryOptions {
            archive_mode: false,
            exact_session_ids: vec!["wanted".to_owned()],
        },
    );
    assert_eq!(discovery.candidates.len(), 1);
    assert_eq!(
        discovery.candidates[0]
            .path
            .file_name()
            .and_then(|name| name.to_str()),
        Some("rollout-2026-wanted.jsonl")
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn exact_claude_discovery_only_keeps_the_requested_transcript() {
    let root = temp_root("exact-claude");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("wanted.jsonl"), b"{}\n").unwrap();
    fs::write(root.join("other.jsonl"), b"{}\n").unwrap();
    let roots = [HistoryRoot {
        path: root.clone(),
        source_kind: "claude-project-transcripts".to_owned(),
        explicitly_selected: false,
    }];
    let discovery = discover_history_files(
        HistoryAdapter::ClaudeCode,
        &roots,
        HistoryDiscoveryOptions {
            archive_mode: false,
            exact_session_ids: vec!["wanted".to_owned()],
        },
    );
    assert_eq!(discovery.candidates.len(), 1);
    assert_eq!(
        discovery.candidates[0]
            .path
            .file_name()
            .and_then(|name| name.to_str()),
        Some("wanted.jsonl")
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn exact_discovery_keeps_delegated_transcripts_of_the_requested_conversation() {
    let root = temp_root("exact-delegated");
    let conversation = root.join("wanted");
    fs::create_dir_all(conversation.join("subagents")).unwrap();
    fs::create_dir_all(root.join("other/subagents")).unwrap();
    fs::write(root.join("wanted.jsonl"), b"{}\n").unwrap();
    fs::write(
        conversation.join("subagents").join("agent-task.jsonl"),
        b"{}\n",
    )
    .unwrap();
    fs::write(root.join("other.jsonl"), b"{}\n").unwrap();
    fs::write(
        root.join("other/subagents").join("agent-elsewhere.jsonl"),
        b"{}\n",
    )
    .unwrap();
    let adapter = HistoryAdapter::ClaudeCode;
    let source_kind = "claude-project-transcripts";
    let roots = [HistoryRoot {
        path: root.clone(),
        source_kind: source_kind.to_owned(),
        explicitly_selected: false,
    }];
    let discovery = discover_history_files(
        adapter,
        &roots,
        HistoryDiscoveryOptions {
            archive_mode: false,
            exact_session_ids: vec!["wanted".to_owned()],
        },
    );
    let mut names = discovery
        .candidates
        .iter()
        .filter_map(|candidate| candidate.path.file_name())
        .filter_map(|name| name.to_str())
        .map(str::to_string)
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(
        names,
        vec!["agent-task.jsonl".to_string(), "wanted.jsonl".to_string()],
        "a delegated task of the requested conversation must stay in scope"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn exact_claude_prunes_unrelated_project_children_only() {
    let root = temp_root("exact-prune-claude");
    let wanted_project = root.join("wanted-project");
    fs::create_dir_all(wanted_project.join("wanted/subagents")).unwrap();
    fs::write(wanted_project.join("wanted.jsonl"), b"{}\n").unwrap();
    fs::write(
        wanted_project.join("wanted/subagents/agent-task.jsonl"),
        b"{}\n",
    )
    .unwrap();
    fs::create_dir_all(wanted_project.join("unrelated-dir")).unwrap();
    fs::write(wanted_project.join("unrelated-dir/nested.jsonl"), b"{}\n").unwrap();
    let other_project = root.join("other-project");
    fs::create_dir_all(&other_project).unwrap();
    fs::write(other_project.join("other.jsonl"), b"{}\n").unwrap();
    let discovery = discover_history_files(
        HistoryAdapter::ClaudeCode,
        &[HistoryRoot {
            path: root.clone(),
            source_kind: "claude-project-transcripts".to_owned(),
            explicitly_selected: false,
        }],
        HistoryDiscoveryOptions {
            archive_mode: false,
            exact_session_ids: vec!["wanted".to_owned()],
        },
    );
    let mut names = discovery
        .candidates
        .iter()
        .filter_map(|candidate| candidate.path.file_name())
        .filter_map(|name| name.to_str())
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(names, vec!["agent-task.jsonl", "wanted.jsonl"]);
    assert!(
        discovery
            .skipped
            .iter()
            .any(|entry| entry.get("reason").and_then(Value::as_str) == Some("exact_session_miss")),
        "the unrelated conversation directory is pruned"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn exact_kimi_keeps_agents_of_the_requested_session_only() {
    let root = temp_root("exact-prune-kimi");
    fs::create_dir_all(root.join("workdir-a/session-one/agents/agent-1")).unwrap();
    fs::create_dir_all(root.join("workdir-a/session-two/agents/agent-1")).unwrap();
    fs::write(
        root.join("workdir-a/session-one/agents/agent-1/wire.jsonl"),
        b"{}\n",
    )
    .unwrap();
    fs::write(
        root.join("workdir-a/session-two/agents/agent-1/wire.jsonl"),
        b"{}\n",
    )
    .unwrap();
    let discovery = discover_history_files(
        HistoryAdapter::KimiCode,
        &[HistoryRoot {
            path: root.clone(),
            source_kind: "kimi-code-session-store".to_owned(),
            explicitly_selected: false,
        }],
        HistoryDiscoveryOptions {
            archive_mode: false,
            exact_session_ids: vec!["session-one".to_owned()],
        },
    );
    assert_eq!(discovery.candidates.len(), 1);
    assert!(
        discovery.candidates[0]
            .path
            .ends_with("session-one/agents/agent-1/wire.jsonl")
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn exact_codex_rollouts_stay_unpruned_because_sessions_are_flat_files() {
    let root = temp_root("exact-unpruned-codex");
    fs::create_dir_all(root.join("2026/08/01")).unwrap();
    fs::write(
        root.join("2026/08/01/rollout-2026-08-01T00-00-00-wanted.jsonl"),
        b"{}\n",
    )
    .unwrap();
    fs::write(
        root.join("2026/08/01/rollout-2026-08-01T00-00-01-other.jsonl"),
        b"{}\n",
    )
    .unwrap();
    let discovery = discover_history_files(
        HistoryAdapter::Codex,
        &[HistoryRoot {
            path: root.clone(),
            source_kind: "codex-session-store".to_owned(),
            explicitly_selected: false,
        }],
        HistoryDiscoveryOptions {
            archive_mode: false,
            exact_session_ids: vec!["wanted".to_owned()],
        },
    );
    assert_eq!(discovery.candidates.len(), 1);
    assert!(
        discovery.candidates[0]
            .path
            .ends_with("rollout-2026-08-01T00-00-00-wanted.jsonl")
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn hermes_store_walk_stays_inside_the_session_layout() {
    let root = temp_root("hermes-store-layout");
    fs::create_dir_all(root.join("sessions")).unwrap();
    fs::create_dir_all(root.join("profiles/island/sessions")).unwrap();
    fs::create_dir_all(root.join("profiles/island/cache")).unwrap();
    fs::create_dir_all(root.join("tools/venv/lib")).unwrap();
    fs::create_dir_all(root.join("logs")).unwrap();
    fs::write(root.join("state.db"), b"fixture").unwrap();
    fs::write(root.join("imported-session.jsonl"), b"{}\n").unwrap();
    fs::write(root.join("sessions/dump.json"), b"{}\n").unwrap();
    fs::write(root.join("profiles/island/state.db"), b"fixture").unwrap();
    fs::write(root.join("profiles/island/sessions/dump.json"), b"{}\n").unwrap();
    fs::write(root.join("profiles/island/cache/state.json"), b"{}\n").unwrap();
    fs::write(root.join("tools/venv/lib/module.json"), b"{}\n").unwrap();
    fs::write(root.join("logs/gateway.log"), b"log\n").unwrap();
    let discovery = discover_history_files(
        HistoryAdapter::Hermes,
        &[HistoryRoot {
            path: root.clone(),
            source_kind: "hermes-home".to_owned(),
            explicitly_selected: false,
        }],
        HistoryDiscoveryOptions::default(),
    );
    let mut admitted = discovery
        .candidates
        .iter()
        .map(|candidate| {
            candidate
                .path
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .to_string()
        })
        .collect::<Vec<_>>();
    admitted.sort();
    assert_eq!(
        admitted,
        vec![
            "imported-session.jsonl",
            "profiles/island/sessions/dump.json",
            "profiles/island/state.db",
            "sessions/dump.json",
            "state.db",
        ]
    );
    for pruned in ["tools", "logs", "profiles/island/cache"] {
        assert!(
            discovery.skipped.iter().any(|entry| {
                entry.get("reason").and_then(Value::as_str)
                    == Some("excluded_non_history_directory")
                    && entry
                        .get("path")
                        .and_then(Value::as_str)
                        .is_some_and(|path| path.ends_with(pruned))
            }),
            "{pruned} must be pruned without descending"
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn hermes_explicitly_selected_root_keeps_the_full_walk() {
    let root = temp_root("hermes-selected-root");
    fs::create_dir_all(root.join("archive")).unwrap();
    fs::write(root.join("archive/dump.json"), b"{}\n").unwrap();
    let discovery = discover_history_files(
        HistoryAdapter::Hermes,
        &[HistoryRoot {
            path: root.clone(),
            source_kind: "override-root".to_owned(),
            explicitly_selected: true,
        }],
        HistoryDiscoveryOptions::default(),
    );
    assert_eq!(discovery.candidates.len(), 1);
    assert!(discovery.candidates[0].path.ends_with("archive/dump.json"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn complete_history_discovery_exhausts_former_global_limits() {
    let root = temp_root("copilot-unbounded-transcript");
    fs::create_dir_all(&root).unwrap();
    for index in 0..8_001 {
        fs::write(root.join(format!("session-{index:05}.jsonl")), b"{}\n").unwrap();
        fs::write(root.join(format!("ignored-{index:05}.tmp")), b"ignored").unwrap();
    }
    let mut deep = root.clone();
    for index in 0..33 {
        deep = deep.join(format!("level-{index}"));
    }
    fs::create_dir_all(&deep).unwrap();
    let transcript = deep.join("deep-session.jsonl");
    let file = fs::File::create(&transcript).unwrap();
    file.set_len(32 * 1024 * 1024 + 1).unwrap();

    let discovery = discover_history_files(
        HistoryAdapter::Codex,
        &[HistoryRoot {
            path: root.clone(),
            source_kind: "codex-session-store".to_owned(),
            explicitly_selected: false,
        }],
        HistoryDiscoveryOptions::default(),
    );

    assert_eq!(discovery.candidates.len(), 8_002);
    assert!(discovery.directory_entries_seen > 16_000);
    assert!(
        discovery
            .candidates
            .iter()
            .any(|candidate| candidate.path == transcript)
    );
    assert!(!discovery.skipped.iter().any(|skip| {
        skip["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("limit") || reason.contains("too_large"))
    }));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn copilot_agent_owned_layout_is_not_rejected_by_name_or_depth() {
    let root = temp_root("copilot-unbounded-layout");
    let mut transcript_parent = root.join("build");
    for index in 0..=32 {
        transcript_parent = transcript_parent.join(format!("level-{index}"));
    }
    fs::create_dir_all(&transcript_parent).unwrap();
    let transcript = transcript_parent.join("session.jsonl");
    fs::write(&transcript, b"{}\n").unwrap();

    let discovery = discover_history_files(
        HistoryAdapter::Copilot,
        &[HistoryRoot {
            path: root.clone(),
            source_kind: "vscode-copilot-workspace-storage".to_owned(),
            explicitly_selected: false,
        }],
        HistoryDiscoveryOptions::default(),
    );

    assert_eq!(discovery.candidates.len(), 1);
    assert_eq!(discovery.candidates[0].path, transcript);
    fs::remove_dir_all(root).unwrap();
}
