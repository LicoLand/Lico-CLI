use super::*;

#[test]
fn default_model_projection_reads_explicit_nested_native_state_only() {
    let document = json!({
        "env": {
            "ANTHROPIC_MODEL": "deepseek-v4-pro[1m]"
        },
        "profiles": {
            "review": {
                "selectedModel": "profile-only-model"
            }
        }
    });

    assert_eq!(
        default_model_name_from_config_document(&document).as_deref(),
        Some("deepseek-v4-pro[1m]")
    );
    assert_eq!(
        default_model_name_from_config_document(&json!({
            "profiles": {
                "review": {
                    "selectedModel": "profile-only-model"
                }
            }
        })),
        None
    );
}

#[test]
fn default_model_projection_reads_flagged_catalog_entry() {
    let document = json!({
        "themes": [
            {"name": "dark", "default": true}
        ],
        "models": [
            {"name": "model-a"},
            {"name": "model-b", "isDefault": true}
        ]
    });

    assert_eq!(
        default_model_name_from_config_document(&document).as_deref(),
        Some("model-b")
    );
}

#[test]
fn model_normalization_rejects_untrusted_names_and_canonicalizes_known_families() {
    assert_eq!(canonical_model_display_name("gpt-5.5-mini"), "GPT-5.5 Mini");
    assert_eq!(
        canonical_model_display_name("deepseek-v4-pro"),
        "DeepSeek V4 Pro"
    );
    assert!(sanitize_model_name("https://example.invalid/model").is_none());
    assert!(sanitize_model_name("$MODEL_FROM_ENV").is_none());
    assert!(sanitize_model_name("model-with-api_key").is_none());
}

#[test]
fn timestamp_metadata_still_rejects_but_uppercase_t_model_ids_survive() {
    // A real ISO timestamp keeps its cache-metadata rejection.
    assert!(sanitize_model_name("2026-08-05T13:00:00.334386Z").is_none());
    assert!(sanitize_model_name("20261205T13:00:00Z").is_none());
    // Uppercase-`T` model ids are not timestamps, with or without the
    // `custom:` selector colon.
    assert_eq!(
        sanitize_model_name("custom:ChatGPT-5").as_deref(),
        Some("custom:ChatGPT-5")
    );
    assert_eq!(
        sanitize_model_name("custom:TeamModel").as_deref(),
        Some("custom:TeamModel")
    );
    assert_eq!(
        sanitize_model_name("GPT-Turbo").as_deref(),
        Some("GPT-Turbo")
    );
    // Factory's user custom selectors stay intact end to end.
    assert_eq!(
        sanitize_model_name("custom:opencode-go-deepseek-v4-1-flash-fast").as_deref(),
        Some("custom:opencode-go-deepseek-v4-1-flash-fast")
    );
}

#[test]
fn provider_labels_keep_factory_groups_native() {
    assert_eq!(
        provider_label_from_provider_id("factory").as_deref(),
        Some("Factory")
    );
    assert_eq!(
        provider_label_from_provider_id("generic-chat-completion-api").as_deref(),
        Some("Custom")
    );
    assert_eq!(
        provider_label_from_provider_id("openai").as_deref(),
        Some("OpenAI")
    );
}
