use super::*;

#[test]
fn provider_projection_uses_canonical_labels_without_inventing_identity() {
    assert_eq!(
        provider_label_from_provider_id("openai").as_deref(),
        Some("OpenAI")
    );
    assert_eq!(
        provider_label_from_provider_id("custom-provider").as_deref(),
        Some("Custom Provider")
    );
    assert!(provider_label_from_provider_id("  ").is_none());
}
