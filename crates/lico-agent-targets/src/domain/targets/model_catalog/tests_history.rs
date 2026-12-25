use super::super::history::history_model_catalog_params;
use super::*;

#[test]
fn history_projection_forwards_only_bounded_discovery_parameters() {
    let ignored_secret = ["must", "not", "forward"].join("-");
    let projected = history_model_catalog_params(
        "codex",
        &json!({
            "homeDir": "/bounded-home",
            "historyRoot": "/bounded-history",
            "historyModelCatalogLimit": 12,
            "historyModelCatalogFileLimit": 7,
            "secret": ignored_secret
        }),
    );

    assert_eq!(projected["agent"], "codex");
    assert_eq!(projected["limit"], 12);
    assert_eq!(projected["historyModelCatalogFileLimit"], 7);
    assert_eq!(projected["historyRoot"], "/bounded-history");
    assert!(projected.get("secret").is_none());
}
