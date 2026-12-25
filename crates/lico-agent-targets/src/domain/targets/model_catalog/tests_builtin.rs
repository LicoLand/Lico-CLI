use super::*;

fn catalog_with_fixture(target: &str, fixture: Value) -> Value {
    let home = temp_test_dir("builtin-overlay-home");
    // The parameter above shadows the module's `fixture()`, so the port is
    // named where it is built.
    model_catalog_for_target(
        &crate::port::fixtures::packaged(),
        target,
        None,
        &json!({
            "homeDir": display_path(home),
            "includeHistoryModelCatalog": false,
            "modelCatalogFixture": { target: fixture }
        }),
    )
}

fn model<'a>(catalog: &'a Value, name: &str) -> Option<&'a Value> {
    catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["name"] == name)
}

#[test]
fn builtin_catalog_json_is_well_formed() {
    let parsed: Value = serde_json::from_str(include_str!("builtin_catalog.json")).unwrap();
    let agents = parsed["agents"].as_object().unwrap();
    assert!(agents.contains_key("codex"));
    for (agent, rows) in agents {
        let mut names = BTreeSet::new();
        for row in rows["models"].as_array().unwrap() {
            let name = row["name"].as_str().unwrap();
            assert!(!name.trim().is_empty(), "empty model name in {agent}");
            assert!(
                names.insert(name.to_ascii_lowercase()),
                "duplicate {name} in {agent}"
            );
            assert!(
                row["reasoningEfforts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|effort| effort
                        .as_str()
                        .is_some_and(|value| !value.trim().is_empty())),
                "blank effort in {agent}/{name}"
            );
        }
    }
}

#[test]
fn builtin_overlay_replaces_efforts_in_table_order_and_marks_sources() {
    let catalog = catalog_with_fixture(
        "codex",
        json!({
            "models": [
                { "name": "gpt-5.6-sol", "reasoningEfforts": ["max"] },
                { "name": "deepseek-v4-pro", "reasoningEfforts": ["high"] }
            ]
        }),
    );

    assert_eq!(
        model(&catalog, "gpt-5.6-sol").unwrap()["reasoningEfforts"],
        json!(["low", "medium", "high", "xhigh", "max", "ultra"])
    );
    assert!(
        model(&catalog, "gpt-5.6-sol").unwrap()["sources"]
            .as_array()
            .unwrap()
            .contains(&json!("builtin"))
    );
    assert_eq!(
        model(&catalog, "deepseek-v4-pro").unwrap()["reasoningEfforts"],
        json!(["high"])
    );
    assert!(
        catalog["sources"]
            .as_array()
            .unwrap()
            .contains(&json!("builtin"))
    );
}

#[test]
fn builtin_overlay_never_injects_unscanned_models() {
    let catalog = catalog_with_fixture(
        "codex",
        json!({ "models": [{ "name": "gpt-5.2", "reasoningEfforts": ["high"] }] }),
    );

    assert!(model(&catalog, "gpt-5.6-terra").is_none());
    assert!(model(&catalog, "gpt-5.6-luna").is_none());
}

#[test]
fn antigravity_never_exposes_a_separate_reasoning_effort() {
    let catalog = catalog_with_fixture(
        "antigravity",
        json!({
            "models": [
                { "name": "gemini-3.5-flash", "reasoningEfforts": ["low", "high"] },
                { "name": "Claude Opus 4.6 (Thinking)", "reasoningEfforts": ["high"] }
            ]
        }),
    );

    assert!(
        catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .all(|model| model["reasoningEfforts"].as_array().unwrap().is_empty())
    );
}

#[test]
fn builtin_overlay_matches_provider_prefixed_names() {
    let catalog = catalog_with_fixture(
        "openclaw",
        json!({
            "models": [
                { "name": "moonshot/kimi-k3", "reasoningEfforts": ["low", "high"] }
            ]
        }),
    );

    assert_eq!(
        model(&catalog, "moonshot/kimi-k3").unwrap()["reasoningEfforts"],
        json!(["max"])
    );
}

#[test]
fn builtin_overlay_leaves_unlisted_agents_untouched() {
    let catalog = catalog_with_fixture(
        "hermes",
        json!({
            "models": [{ "name": "z-ai/glm-5.2", "reasoningEfforts": ["medium"] }]
        }),
    );

    assert_eq!(
        model(&catalog, "z-ai/glm-5.2").unwrap()["reasoningEfforts"],
        json!(["medium"])
    );
    assert!(
        !catalog["sources"]
            .as_array()
            .unwrap()
            .contains(&json!("builtin"))
    );
}
