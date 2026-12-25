use super::*;

#[test]
fn reasoning_projection_collects_nested_unique_bounded_options() {
    let efforts = reasoning_efforts_from_value(&json!({
        "reasoning": {
            "supportedReasoningEfforts": ["low", "high", "high"]
        },
            "thinking": {"thinkingLevel": "medium"}
    }));

    assert_eq!(
        efforts.into_iter().collect::<Vec<_>>(),
        vec!["high", "low", "medium"]
    );
}
