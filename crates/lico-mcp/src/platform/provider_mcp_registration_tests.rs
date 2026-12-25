use super::*;

#[test]
fn foreign_namespaced_entry_fails_closed() {
    let config = json!({"mcpServers": {
        SERVER_ID: {"command": "foreign"}
    }});
    assert_eq!(
        ensure_owned_entry_unambiguous(
            &config,
            ProviderConfigKind::Antigravity,
            Path::new("/absent-connector")
        ),
        Err(RegistrationError::OwnedEntryAmbiguous)
    );
}

#[test]
fn same_connector_under_another_key_is_reported_instead_of_registered_twice() {
    let root = std::env::temp_dir().join(format!(
        "licoup-provider-duplicate-{}",
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&root).unwrap();
    let connector = root.join("lico-subagent-mcp");
    fs::write(&connector, b"synthetic connector").unwrap();
    let connector = fs::canonicalize(&connector).unwrap();

    // The shape a superseded registration wrote: the connector's own
    // reported identity as the key, no ownership fields, no `--caller`.
    let mut servers = Map::new();
    servers.insert(
        "lico-up-subagents".to_owned(),
        json!({
            "type": "stdio",
            "command": connector.to_string_lossy(),
            "args": [],
            "env": {}
        }),
    );
    let legacy_key = json!({"mcpServers": servers});
    assert_eq!(
        ensure_owned_entry_unambiguous(&legacy_key, ProviderConfigKind::ClaudeCode, &connector),
        Err(RegistrationError::DuplicateConnectorEntry)
    );

    // The same connector under an arbitrary key, matched by its command.
    let arbitrary_key = json!({"mcpServers": {
        "some-server": {"command": connector.to_string_lossy()}
    }});
    assert_eq!(
        ensure_owned_entry_unambiguous(&arbitrary_key, ProviderConfigKind::ClaudeCode, &connector),
        Err(RegistrationError::DuplicateConnectorEntry)
    );

    // A bare name is resolved through the client's PATH, so it cannot be
    // canonicalized here. It still names the same connector.
    let bare_name = json!({"mcpServers": {
        "some-server": {"command": "lico-subagent-mcp"}
    }});
    assert_eq!(
        ensure_owned_entry_unambiguous(&bare_name, ProviderConfigKind::ClaudeCode, &connector),
        Err(RegistrationError::DuplicateConnectorEntry)
    );

    // A bare name for a different connector stays legal.
    let bare_other = json!({"mcpServers": {
        "some-server": {"command": "some-other-connector"}
    }});
    assert_eq!(
        ensure_owned_entry_unambiguous(&bare_other, ProviderConfigKind::ClaudeCode, &connector),
        Ok(())
    );

    // A sibling entry for a different connector stays legal.
    let other = root.join("other-connector");
    fs::write(&other, b"synthetic connector").unwrap();
    let unrelated = json!({"mcpServers": {
        "other": {"command": fs::canonicalize(&other).unwrap().to_string_lossy()}
    }});
    assert_eq!(
        ensure_owned_entry_unambiguous(&unrelated, ProviderConfigKind::ClaudeCode, &connector),
        Ok(())
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn exact_owned_entry_is_recognized_without_touching_siblings() {
    let root = std::env::temp_dir().join(format!("licoup-provider-mcp-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let connector = root.join("lico-subagent-mcp");
    fs::write(&connector, b"synthetic connector").unwrap();
    let connector = fs::canonicalize(connector).unwrap();
    let config = json!({"mcpServers": {
        "other": {"command": "other"},
        SERVER_ID: {
            "command": connector.to_string_lossy(),
            "args": ["--caller", "antigravity"],
            "env": context_environment(),
            "disabled": false,
            "managedBy": MANAGED_BY,
            "schemaVersion": ENTRY_SCHEMA,
            "provider": "antigravity"
        }
    }});
    assert!(entry(&config).is_some_and(|entry| {
        entry_is_exact(
            entry,
            ProviderConfigKind::Antigravity,
            &connector,
            &["--caller".into(), "antigravity".into()],
        )
    }));
    assert!(config["mcpServers"].get("other").is_some());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn antigravity_owned_entry_requires_gemini_env_interpolation() {
    let root =
        std::env::temp_dir().join(format!("licoup-provider-agy-env-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let connector = root.join("lico-subagent-mcp");
    fs::write(&connector, b"synthetic connector").unwrap();
    let connector = fs::canonicalize(connector).unwrap();
    let mut entry = json!({
        "command": connector.to_string_lossy(),
        "args": ["--caller", "antigravity"],
        "disabled": false,
        "managedBy": MANAGED_BY,
        "schemaVersion": ENTRY_SCHEMA,
        "provider": "antigravity"
    })
    .as_object()
    .cloned()
    .unwrap();
    assert!(!entry_is_exact(
        &entry,
        ProviderConfigKind::Antigravity,
        &connector,
        &["--caller".into(), "antigravity".into()]
    ));
    entry.insert("env".to_owned(), json!({}));
    assert!(!entry_is_exact(
        &entry,
        ProviderConfigKind::Antigravity,
        &connector,
        &["--caller".into(), "antigravity".into()]
    ));
    entry.insert("env".to_owned(), context_environment());
    assert!(entry_is_exact(
        &entry,
        ProviderConfigKind::Antigravity,
        &connector,
        &["--caller".into(), "antigravity".into()]
    ));
    assert_eq!(
        context_environment(),
        json!({
            "LICO_MCP_CALLER_PROVIDER":"${LICO_MCP_CALLER_PROVIDER}",
            "LICO_MCP_CONVERSATION_ID":"${LICO_MCP_CONVERSATION_ID}",
            "LICO_MCP_MEMBERSHIP_ID":"${LICO_MCP_MEMBERSHIP_ID}",
            "LICO_MCP_PARENT_DISPATCH_ID":"${LICO_MCP_PARENT_DISPATCH_ID}",
            "PRISM_RUN_LINEAGE":"${PRISM_RUN_LINEAGE}"
        })
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn claude_code_owned_entry_uses_shell_env_interpolation() {
    let root = std::env::temp_dir().join(format!(
        "licoup-provider-claude-env-{}",
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&root).unwrap();
    let connector = root.join("lico-subagent-mcp");
    fs::write(&connector, b"synthetic connector").unwrap();
    let connector = fs::canonicalize(connector).unwrap();
    let mut entry = json!({
        "command": connector.to_string_lossy(),
        "args": ["--caller", "claude-code"],
        "disabled": false,
        "managedBy": MANAGED_BY,
        "schemaVersion": ENTRY_SCHEMA,
        "provider": "claude-code"
    })
    .as_object()
    .cloned()
    .unwrap();
    assert!(!entry_is_exact(
        &entry,
        ProviderConfigKind::ClaudeCode,
        &connector,
        &["--caller".into(), "claude-code".into()]
    ));
    entry.insert("env".to_owned(), json!({}));
    assert!(!entry_is_exact(
        &entry,
        ProviderConfigKind::ClaudeCode,
        &connector,
        &["--caller".into(), "claude-code".into()]
    ));
    entry.insert("env".to_owned(), context_environment());
    assert!(entry_is_exact(
        &entry,
        ProviderConfigKind::ClaudeCode,
        &connector,
        &["--caller".into(), "claude-code".into()]
    ));
    assert_eq!(ProviderConfigKind::ClaudeCode.provider_id(), "claude-code");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn approval_is_single_use_and_bound_to_unchanged_config_bytes() {
    let root =
        std::env::temp_dir().join(format!("licoup-provider-approval-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let connector = root.join("lico-subagent-mcp");
    fs::write(&connector, b"synthetic connector").unwrap();
    let config_path = root.join("mcp.json");
    let config_digest = digest_bytes(b"<absent>");
    let skill_path = root.join("skills/licoup-guide/SKILL.md");
    let skill_digest = digest_bytes(b"<absent>");
    let shared_skill_path = root.join("shared/skills/licoup-guide/SKILL.md");
    let digest = plan_digest(
        ProviderConfigKind::Antigravity,
        &connector,
        &config_path,
        &shared_skill_path,
        &config_digest,
        &skill_digest,
        &mcp_args(ProviderConfigKind::Antigravity, &connector).unwrap(),
    )
    .unwrap();
    let plan = RegistrationPlan {
        kind: ProviderConfigKind::Antigravity,
        connector,
        config_path: config_path.clone(),
        shared_skill_path,
        config_digest,
        skill_path,
        skill_digest,
        skill_was_absent: true,
        digest,
    };
    let mut permit = plan.approve(true, plan.digest()).unwrap();
    fs::write(&config_path, b"{\"mcpServers\":{}}").unwrap();
    assert_eq!(
        install(&plan, &mut permit),
        Err(RegistrationError::ConfigChanged)
    );
    assert_eq!(
        install(&plan, &mut permit),
        Err(RegistrationError::ApprovalConsumed)
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn one_approval_delivers_owned_entry_and_skill_without_touching_sibling() {
    let root =
        std::env::temp_dir().join(format!("licoup-provider-delivery-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let connector = root.join("lico-subagent-mcp");
    fs::write(&connector, b"synthetic connector").unwrap();
    let connector = fs::canonicalize(connector).unwrap();
    let config_path = root.join("mcp.json");
    let config_source = br#"{"mcpServers":{"other":{"command":"other"}}}"#;
    fs::write(&config_path, config_source).unwrap();
    let config_digest = digest_bytes(config_source);
    let skill_path = root.join("skills/licoup-guide/SKILL.md");
    let skill_digest = digest_bytes(b"<absent>");
    let shared_skill_path = root.join("shared/skills/licoup-guide/SKILL.md");
    let digest = plan_digest(
        ProviderConfigKind::Antigravity,
        &connector,
        &config_path,
        &shared_skill_path,
        &config_digest,
        &skill_digest,
        &mcp_args(ProviderConfigKind::Antigravity, &connector).unwrap(),
    )
    .unwrap();
    let plan = RegistrationPlan {
        kind: ProviderConfigKind::Antigravity,
        connector,
        config_path: config_path.clone(),
        shared_skill_path: shared_skill_path.clone(),
        config_digest,
        skill_path: skill_path.clone(),
        skill_digest,
        skill_was_absent: true,
        digest,
    };
    let mut permit = plan.approve(true, plan.digest()).unwrap();
    install(&plan, &mut permit).unwrap();
    let config: Value = serde_json::from_slice(&fs::read(config_path).unwrap()).unwrap();
    assert!(config["mcpServers"].get("other").is_some());
    assert!(config["mcpServers"].get(SERVER_ID).is_some());
    assert_eq!(
        config["mcpServers"][SERVER_ID]["env"],
        context_environment()
    );
    assert_eq!(fs::read_to_string(skill_path).unwrap(), SKILL_SOURCE);
    assert_eq!(fs::read_to_string(shared_skill_path).unwrap(), SKILL_SOURCE);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn shared_surface_publication_serves_the_embedded_skill_as_an_unverified_copy() {
    let root =
        std::env::temp_dir().join(format!("licoup-provider-shared-{}", uuid::Uuid::new_v4()));
    let shared = shared_skill_path_in(&root);
    assert_eq!(
        shared,
        root.join(".agents")
            .join("skills")
            .join(lico_contracts::ports_runtime_mcp::LICO_GUIDE_SKILL_ID)
            .join("SKILL.md")
    );
    assert_eq!(publish_shared_skill(&shared), Some(shared.clone()));
    assert_eq!(fs::read_to_string(&shared).unwrap(), SKILL_SOURCE);
    // A copy that already exists is refreshed but never claimed as created,
    // so a failed config write cannot remove another connector's copy.
    assert_eq!(publish_shared_skill(&shared), None);
    fs::write(&shared, b"another connector version").unwrap();
    assert_eq!(publish_shared_skill(&shared), None);
    assert_eq!(fs::read_to_string(&shared).unwrap(), SKILL_SOURCE);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn explicit_config_path_must_canonicalize_to_a_reviewed_candidate() {
    let root =
        std::env::temp_dir().join(format!("licoup-provider-explicit-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let connector = root.join("lico-subagent-mcp");
    fs::write(&connector, b"synthetic connector").unwrap();
    let home = paths::user_home_from_env().unwrap();
    let foreign = root.join("foreign.json");
    fs::write(&foreign, b"{\"mcpServers\":{}}").unwrap();
    assert_eq!(
        RegistrationPlan::prepare_with_config_path(
            ProviderConfigKind::Antigravity,
            &connector,
            &foreign,
        )
        .unwrap_err(),
        RegistrationError::ConfigPathUnsupported
    );
    let relative = Path::new("mcp_config.json");
    assert_eq!(
        RegistrationPlan::prepare_with_config_path(
            ProviderConfigKind::Antigravity,
            &connector,
            relative,
        )
        .unwrap_err(),
        RegistrationError::ConfigPathUnsupported
    );
    let missing = home
        .join(".gemini")
        .join("config")
        .join("definitely-absent-mcp_config.json");
    assert_eq!(
        RegistrationPlan::prepare_with_config_path(
            ProviderConfigKind::Antigravity,
            &connector,
            &missing,
        )
        .unwrap_err(),
        RegistrationError::ConfigPathUnsupported
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn explicit_antigravity_candidates_both_admitted_with_path_bound_digest() {
    let home = paths::user_home_from_env().unwrap();
    let official = home.join(".gemini").join("config").join("mcp_config.json");
    let legacy = home
        .join(".gemini")
        .join("antigravity")
        .join("mcp_config.json");
    if !official.exists() || !legacy.exists() {
        // The both-present environment is exercised by the installed
        // contract run; without it this unit stays a pure admission check.
        return;
    }
    let root = std::env::temp_dir().join(format!("licoup-provider-agy-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let connector = root.join("lico-subagent-mcp");
    fs::write(&connector, b"synthetic connector").unwrap();
    let connector = fs::canonicalize(connector).unwrap();
    // Default resolution stays fail-closed while both candidates exist.
    assert_eq!(
        RegistrationPlan::prepare(ProviderConfigKind::Antigravity, &connector).unwrap_err(),
        RegistrationError::ConfigAmbiguous
    );
    let official_plan = RegistrationPlan::prepare_with_config_path(
        ProviderConfigKind::Antigravity,
        &connector,
        &official,
    )
    .unwrap();
    let legacy_plan = RegistrationPlan::prepare_with_config_path(
        ProviderConfigKind::Antigravity,
        &connector,
        &legacy,
    )
    .unwrap();
    assert_ne!(official_plan.digest(), legacy_plan.digest());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn reviewed_candidate_matching_is_exact_and_canonical() {
    let root = std::env::temp_dir().join(format!("licoup-provider-match-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let candidate = root.join("mcp_config.json");
    fs::write(&candidate, b"{}").unwrap();
    let canonical = fs::canonicalize(&candidate).unwrap();
    let candidates = vec![candidate.clone()];
    assert!(path_matches_reviewed_candidate(&canonical, &candidates));
    assert!(path_matches_reviewed_candidate(&candidate, &candidates));
    let sibling = root.join("other.json");
    fs::write(&sibling, b"{}").unwrap();
    let sibling = fs::canonicalize(sibling).unwrap();
    assert!(!path_matches_reviewed_candidate(&sibling, &candidates));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn codex_toml_registration_preserves_existing_settings_and_supports_licoup_stdio() {
    let root = std::env::temp_dir().join(format!("licoup-codex-toml-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let connector = root.join("lico");
    fs::write(&connector, b"synthetic lico").unwrap();
    let connector = fs::canonicalize(&connector).unwrap();
    let config_path = root.join("config.toml");
    let existing_toml = b"model = \"gpt-5\"\n\n[mcp_servers.other]\ncommand = \"other-mcp\"\n";
    let mut config = parse_config_for(ProviderConfigKind::Codex, Some(existing_toml)).unwrap();
    ensure_owned_entry_unambiguous_doc(&config, ProviderConfigKind::Codex, &connector).unwrap();
    let expected = connector_args(ProviderConfigKind::Codex, &connector, None).unwrap();
    insert_owned_entry(
        &mut config,
        ProviderConfigKind::Codex,
        &connector,
        &expected,
    )
    .unwrap();
    write_config_doc(&config_path, &config).unwrap();

    let written = fs::read(&config_path).unwrap();
    let reparsed = parse_config_for(ProviderConfigKind::Codex, Some(&written)).unwrap();
    assert!(config_entry_is_exact(
        &reparsed,
        ProviderConfigKind::Codex,
        &connector,
        &expected
    ));
    let text = String::from_utf8(written).unwrap();
    assert!(text.contains("model = \"gpt-5\""));
    assert!(text.contains("[mcp_servers.other]"));
    assert!(
        text.contains("args = [\"mcp\", \"stdio\", \"--caller\", \"codex\"]")
            || (text.contains("\"mcp\"")
                && text.contains("\"stdio\"")
                && text.contains("\"codex\""))
    );
    let parsed_toml: toml::Table = toml::from_str(&text).unwrap();
    let entry = codex_entry(&parsed_toml).expect("codex server entry");
    assert_eq!(
        entry.get("enabled").and_then(toml::Value::as_bool),
        Some(true)
    );
    let args: Vec<&str> = entry["args"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(toml::Value::as_str)
        .collect();
    assert_eq!(args, ["mcp", "stdio", "--caller", "codex"]);

    let mut mutable = reparsed;
    assert!(remove_owned_entry(&mut mutable).unwrap());
    write_config_doc(&config_path, &mutable).unwrap();
    let after_remove = fs::read_to_string(&config_path).unwrap();
    assert!(after_remove.contains("model = \"gpt-5\""));
    assert!(!after_remove.contains(SERVER_ID));

    let foreign = parse_config_for(
        ProviderConfigKind::Codex,
        Some(b"[mcp_servers.\"land.lico.desktop.subagents\"]\ncommand = \"foreign\"\n"),
    )
    .unwrap();
    assert_eq!(
        ensure_owned_entry_unambiguous_doc(&foreign, ProviderConfigKind::Codex, &connector),
        Err(RegistrationError::OwnedEntryAmbiguous)
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn managed_connector_root_is_a_final_argument_bound_to_readiness_and_approval() {
    let root = std::env::temp_dir().join(format!("licoup-managed-{}", uuid::Uuid::new_v4()));
    file_security::ensure_private_dir(&root).unwrap();
    let connector = root.join("lico");
    fs::write(&connector, b"synthetic connector").unwrap();
    let connector = fs::canonicalize(connector).unwrap();
    let home = root.join("portable root");
    for kind in [
        ProviderConfigKind::Antigravity,
        ProviderConfigKind::ClaudeCode,
        ProviderConfigKind::Codex,
    ] {
        let managed = connector_args(kind, &connector, Some(&home)).unwrap();
        let normal = connector_args(kind, &connector, None).unwrap();
        assert_eq!(normal, ["mcp", "stdio", "--caller", kind.provider_id()]);
        assert_eq!(
            managed,
            [
                "mcp",
                "stdio",
                "--caller",
                kind.provider_id(),
                "--data-home",
                home.to_str().unwrap()
            ]
        );
        let digest = |args: &[String]| {
            plan_digest(
                kind,
                &connector,
                &root.join("config"),
                &root.join("shared"),
                "config",
                "skill",
                args,
            )
            .unwrap()
        };
        assert_ne!(digest(&managed), digest(&normal));
        let mut config = parse_config_for(kind, None).unwrap();
        insert_owned_entry(&mut config, kind, &connector, &managed).unwrap();
        ensure_owned_entry_unambiguous_doc(&config, kind, &connector).unwrap();
        assert!(config_entry_is_exact(&config, kind, &connector, &managed));
        assert!(!config_entry_is_exact(&config, kind, &connector, &normal));
    }
    fs::remove_dir_all(root).unwrap();
}
