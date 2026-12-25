//! The provider boundaries the Gateway Runtime starts with.
//!
//! The runtime owns this format: it is the program that reads the configuration
//! and routes requests through it, so the shape of a fresh one is declared here
//! rather than in the client that writes the file. The client's service manager
//! calls this to materialize the same document the runtime would materialize for
//! itself, so a Gateway started by the app and a Gateway started by the login
//! item are the same Gateway.

use std::sync::OnceLock;

use crate::model::llm_gateway::{CompiledGateway, GatewayConfig};

const DEFAULT_CONFIG_JSON: &str = include_str!("../resources/default-config.json");

/// The fixed provider boundaries of a Gateway that has never been configured.
///
/// Model inventory is fetched from each provider with the live authorized
/// credential and is never baked into this document.
pub fn default_config() -> GatewayConfig {
    static CONFIG: OnceLock<GatewayConfig> = OnceLock::new();
    CONFIG
        .get_or_init(|| load_config(DEFAULT_CONFIG_JSON).expect("invalid bundled gateway default"))
        .clone()
}

fn load_config(text: &str) -> anyhow::Result<GatewayConfig> {
    let config: GatewayConfig = serde_json::from_str(text)?;
    CompiledGateway::compile(config.clone())
        .map_err(|_| anyhow::anyhow!("invalid gateway configuration"))?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credential::LlmApiKeyProvider;
    use crate::model::llm_gateway::{CredentialStyle, UpstreamProtocol};

    #[test]
    fn the_default_provider_boundaries_compile() {
        let config = default_config();
        let text = serde_json::to_string_pretty(&config).unwrap();
        assert_eq!(load_config(&text).unwrap(), config);
        assert_eq!(config.providers.len(), LlmApiKeyProvider::ALL.len());
        for (provider, credential) in config.providers.iter().zip(LlmApiKeyProvider::ALL) {
            assert_eq!(provider.id, credential.as_str());
            assert_eq!(provider.credential_provider, credential);
            let (protocol, style) = if credential == LlmApiKeyProvider::Anthropic {
                (
                    UpstreamProtocol::AnthropicMessages,
                    CredentialStyle::XApiKey,
                )
            } else {
                (
                    UpstreamProtocol::OpenAiChatCompletions,
                    CredentialStyle::Bearer,
                )
            };
            assert_eq!(provider.protocol, protocol);
            assert_eq!(provider.credential_style, style);
        }
        assert!(config.routes.is_empty());
    }

    #[test]
    fn the_loader_rejects_invalid_gateway_configurations() {
        assert!(load_config("{}").is_err());
        let mut config = default_config();
        config.providers[0].base_url = "not a URL".to_owned();
        let text = serde_json::to_string(&config).unwrap();
        assert!(load_config(&text).is_err());
    }

    #[test]
    fn zai_replaces_zhipu_while_the_legacy_id_still_resolves() {
        assert_eq!(LlmApiKeyProvider::ALL.len(), 20);
        assert_eq!(LlmApiKeyProvider::Zai.as_str(), "zai");
        assert_eq!(LlmApiKeyProvider::Zai.display_name(), "Z.ai");
        let legacy: LlmApiKeyProvider = serde_json::from_str("\"zhipu\"").unwrap();
        assert_eq!(legacy, LlmApiKeyProvider::Zai);
        assert_eq!(legacy.display_name(), "Z.ai");
        assert_eq!(
            credential_lease::CredentialKind::from_str("zhipu"),
            Some(LlmApiKeyProvider::Zai)
        );
        assert_eq!(
            credential_lease::CredentialKind::from_str("zai"),
            Some(LlmApiKeyProvider::Zai)
        );
        assert_eq!(LlmApiKeyProvider::ALL[0], LlmApiKeyProvider::Kimi);
        assert_eq!(LlmApiKeyProvider::ALL[1], LlmApiKeyProvider::DeepSeek);
        assert_eq!(LlmApiKeyProvider::ALL[2], LlmApiKeyProvider::Kilo);
        let config = default_config();
        assert_eq!(config.providers.len(), 20);
        assert_eq!(config.providers[0].id, "kimi");
        assert_eq!(config.providers[1].id, "deepseek");
        assert_eq!(config.providers[2].id, "kilo");
        assert!(!serde_json::to_string(&config).unwrap().contains("zhipu"));
    }
}
