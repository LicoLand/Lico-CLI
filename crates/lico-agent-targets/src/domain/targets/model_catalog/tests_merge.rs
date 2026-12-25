use super::*;

#[test]
fn model_merge_deduplicates_sources_and_preserves_explicit_provider() {
    let mut entries = BTreeMap::<String, ModelCatalogEntry>::new();
    add_model_catalog_entry_with_provider(
        &mut entries,
        "gpt-5.5",
        Some("GPT-5.5"),
        Some("openai"),
        Some("OpenAI"),
        "config",
        ["high".to_string()].into_iter().collect(),
    );
    add_model_catalog_entry_with_provider(
        &mut entries,
        "gpt-5.5",
        None,
        Some("openai"),
        None,
        "history",
        ["low".to_string()].into_iter().collect(),
    );

    let catalog = build_model_catalog(
        &fixture(),
        "codex",
        entries,
        ["config".to_string(), "history".to_string()]
            .into_iter()
            .collect(),
        Vec::new(),
        None,
    );
    assert_eq!(catalog["models"].as_array().unwrap().len(), 1);
    assert_eq!(catalog["models"][0]["provider"], "OpenAI");
    assert_eq!(
        catalog["models"][0]["sources"],
        json!(["config", "history"])
    );
    assert_eq!(
        catalog["models"][0]["reasoningEfforts"],
        json!(["low", "high"])
    );
}
