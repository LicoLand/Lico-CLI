//! Canonical loopback port and origin defaults for the local Gateway Runtime,
//! generated at build time from `resources/gateway-runtime.json`.

include!(concat!(env!("OUT_DIR"), "/gateway_runtime_defaults.rs"));

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_defaults_match_resource_document() {
        let parsed: serde_json::Value =
            serde_json::from_str(include_str!("../../resources/gateway-runtime.json"))
                .expect("valid gateway-runtime.json");
        assert_eq!(parsed["schema"], "licoup.gateway-runtime.v1");
        assert_eq!(
            parsed["gateway_runtime"]["default_port"],
            u64::from(DEFAULT_PORT)
        );
        assert_eq!(
            DEFAULT_LOOPBACK_ORIGIN,
            format!("http://127.0.0.1:{DEFAULT_PORT}")
        );
    }
}
