use super::*;

#[test]
fn model_collection_cache_reads_root_model_array() {
    let dir = temp_test_dir("model-catalog-cache");
    let cache_path = dir.join("models.json");
    fs::write(
        &cache_path,
        json!([
            {
                "id": "gpt-5.5",
                "name": "GPT-5.5",
                "vendor": "OpenAI"
            },
            {
                "id": "claude-sonnet-4.6",
                "name": "Claude Sonnet 4.6",
                "vendor": "Anthropic"
            }
        ])
        .to_string(),
    )
    .unwrap();

    let mut entries = BTreeMap::<String, ModelCatalogEntry>::new();
    let mut diagnostics = Vec::<Value>::new();
    collect_model_catalog_from_model_collection_path(
        &cache_path,
        "model-cache",
        &mut entries,
        &mut diagnostics,
    );

    assert!(diagnostics.is_empty());
    assert!(
        entries.values().any(|entry| {
            entry.name == "GPT-5.5" && entry.provider.as_deref() == Some("OpenAI")
        })
    );
    assert!(entries.values().any(|entry| {
        entry.name == "Claude Sonnet 4.6" && entry.provider.as_deref() == Some("Anthropic")
    }));
}
