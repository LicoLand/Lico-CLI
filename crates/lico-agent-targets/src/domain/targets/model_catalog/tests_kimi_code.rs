use super::*;

#[test]
fn qualified_history_names_fold_into_official_native_ids() {
    let catalog = model_catalog_for_target(
        &fixture(),
        "kimi-code",
        None,
        &json!({
            "includeHistoryModelCatalog": false,
            "modelCatalogFixture": {
                "kimi-code": {
                    "defaultModel": "kimi-code/k3",
                    "models": [
                        "k3",
                        "kimi-code/k3",
                        "k3-256k",
                        "kimi-code/k3-256k",
                        "kimi-for-coding",
                        "kimi-code/kimi-for-coding"
                    ]
                }
            }
        }),
    );

    let names = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, vec!["k3", "k3-256k", "kimi-for-coding"]);
    assert_eq!(catalog["defaultModel"], json!("k3"));
}
