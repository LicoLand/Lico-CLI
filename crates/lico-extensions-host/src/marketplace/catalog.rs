//! Marketplace catalog configuration, fetching, Ed25519 verification, and caching.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use lico_application::ApplicationFailure;
use lico_extension_contracts::marketplace::{
    MAX_MARKETPLACE_CATALOG_BYTES, MarketplaceCatalog, validate_artifact_or_info_url,
};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::extension_packages::{
    ensure_private_directory, read_bounded_text, replace_file_atomically,
};

use super::{MarketplaceLayout, refusal};

const MAX_CONFIG_BYTES: usize = 128 * 1024;
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);

/// One configured Marketplace catalog source.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogSource {
    pub id: String,
    pub url: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub require_signature: bool,
}

fn default_enabled() -> bool {
    true
}

/// A trusted Ed25519 public key used to verify signed Marketplace catalogs.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustedCatalogKey {
    pub key_id: String,
    pub public_key_base64: String,
}

/// Persisted Marketplace source & trust configuration (`extensions/marketplace/sources.json`).
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MarketplaceConfig {
    #[serde(default)]
    pub sources: Vec<CatalogSource>,
    #[serde(default)]
    pub trusted_keys: Vec<TrustedCatalogKey>,
}

/// Cached catalog snapshot persisted at `extensions/marketplace/catalog-cache.json`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogCacheDocument {
    pub fetched_at_unix_ms: i64,
    pub catalogs: Vec<MarketplaceCatalog>,
}

pub fn load_config(layout: &MarketplaceLayout) -> Result<MarketplaceConfig, ApplicationFailure> {
    let Some(text) = read_bounded_text(&layout.config_path(), MAX_CONFIG_BYTES)? else {
        return Ok(MarketplaceConfig::default());
    };
    serde_json::from_str(&text)
        .map_err(|_| refusal("marketplace_config_invalid", Some("sources.json")))
}

pub fn save_config(
    layout: &MarketplaceLayout,
    config: &MarketplaceConfig,
) -> Result<(), ApplicationFailure> {
    ensure_private_directory(&layout.marketplace_dir())?;
    let text = serde_json::to_string_pretty(config)
        .map_err(|_| refusal("marketplace_config_invalid", Some("sources.json")))?;
    replace_file_atomically(&layout.config_path(), &text)
}

pub fn load_catalog_cache(
    layout: &MarketplaceLayout,
) -> Result<CatalogCacheDocument, ApplicationFailure> {
    let Some(text) =
        read_bounded_text(&layout.catalog_cache_path(), MAX_MARKETPLACE_CATALOG_BYTES)?
    else {
        return Ok(CatalogCacheDocument {
            fetched_at_unix_ms: 0,
            catalogs: Vec::new(),
        });
    };
    serde_json::from_str(&text)
        .map_err(|_| refusal("marketplace_cache_invalid", Some("catalog-cache.json")))
}

pub fn save_catalog_cache(
    layout: &MarketplaceLayout,
    cache: &CatalogCacheDocument,
) -> Result<(), ApplicationFailure> {
    ensure_private_directory(&layout.marketplace_dir())?;
    let text = serde_json::to_string_pretty(cache)
        .map_err(|_| refusal("marketplace_cache_invalid", Some("catalog-cache.json")))?;
    if text.len() > MAX_MARKETPLACE_CATALOG_BYTES {
        return Err(refusal("marketplace_catalog_too_large", Some("catalog")));
    }
    replace_file_atomically(&layout.catalog_cache_path(), &text)
}

/// Fetch raw bounded bytes from `https://`, loopback `http://`, or `file://`.
pub fn fetch_bounded_bytes(
    raw_url: &str,
    max_bytes: u64,
    allow_file: bool,
) -> Result<Vec<u8>, ApplicationFailure> {
    validate_artifact_or_info_url(raw_url, allow_file)?;
    let parsed =
        Url::parse(raw_url).map_err(|_| refusal("marketplace_url_invalid", Some("url")))?;
    if parsed.scheme() == "file" {
        let path = parsed
            .to_file_path()
            .map_err(|()| refusal("marketplace_url_invalid", Some("url")))?;
        return read_local_bounded(&path, max_bytes);
    }

    let agent = ureq::AgentBuilder::new()
        .timeout(HTTP_TIMEOUT)
        .redirects(3)
        .build();
    let response = agent
        .get(raw_url)
        .call()
        .map_err(|_| refusal("marketplace_fetch_failed", Some("url")))?;
    let mut out = Vec::new();
    response
        .into_reader()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|_| refusal("marketplace_fetch_failed", Some("url")))?;
    if out.len() as u64 > max_bytes {
        return Err(refusal("marketplace_payload_too_large", Some("url")));
    }
    Ok(out)
}

pub fn fetch_catalog_bytes(raw_url: &str) -> Result<Vec<u8>, ApplicationFailure> {
    fetch_bounded_bytes(raw_url, MAX_MARKETPLACE_CATALOG_BYTES as u64, true)
}

fn read_local_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, ApplicationFailure> {
    let meta = fs::symlink_metadata(path)
        .map_err(|_| refusal("marketplace_local_file_unavailable", Some("url")))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(refusal("marketplace_local_file_unsafe", Some("url")));
    }
    if meta.len() > max_bytes {
        return Err(refusal("marketplace_payload_too_large", Some("url")));
    }
    let bytes =
        fs::read(path).map_err(|_| refusal("marketplace_local_file_unavailable", Some("url")))?;
    if bytes.len() as u64 > max_bytes {
        return Err(refusal("marketplace_payload_too_large", Some("url")));
    }
    Ok(bytes)
}

/// Parse, structurally validate, and optionally verify Ed25519 signature on a catalog.
pub fn parse_and_verify_catalog(
    bytes: &[u8],
    trusted_keys: &[TrustedCatalogKey],
    require_signature: bool,
) -> Result<MarketplaceCatalog, ApplicationFailure> {
    if bytes.len() > MAX_MARKETPLACE_CATALOG_BYTES {
        return Err(refusal("marketplace_catalog_too_large", Some("catalog")));
    }
    let catalog: MarketplaceCatalog = serde_json::from_slice(bytes)
        .map_err(|_| refusal("marketplace_catalog_invalid", Some("catalog")))?;
    catalog.validate()?;

    let key_map: BTreeMap<&str, &TrustedCatalogKey> = trusted_keys
        .iter()
        .map(|k| (k.key_id.as_str(), k))
        .collect();

    match &catalog.signature {
        None => {
            if require_signature {
                return Err(refusal(
                    "marketplace_catalog_signature_required",
                    Some("signature"),
                ));
            }
        }
        Some(sig) => {
            let Some(trusted) = key_map.get(sig.key_id.as_str()) else {
                return Err(refusal("marketplace_signature_key_unknown", Some("keyId")));
            };
            let pk_bytes = decode_b64(&trusted.public_key_base64).map_err(|_| {
                refusal("marketplace_signature_key_invalid", Some("publicKeyBase64"))
            })?;
            let pk_arr: [u8; 32] = pk_bytes.try_into().map_err(|_| {
                refusal("marketplace_signature_key_invalid", Some("publicKeyBase64"))
            })?;
            let verifying_key = VerifyingKey::from_bytes(&pk_arr).map_err(|_| {
                refusal("marketplace_signature_key_invalid", Some("publicKeyBase64"))
            })?;

            let sig_bytes = decode_b64(&sig.signature_base64)
                .map_err(|_| refusal("marketplace_signature_invalid", Some("signatureBase64")))?;
            let sig_arr: [u8; 64] = sig_bytes
                .try_into()
                .map_err(|_| refusal("marketplace_signature_invalid", Some("signatureBase64")))?;
            let signature = Signature::from_bytes(&sig_arr);
            let unsigned = catalog.canonical_unsigned_bytes()?;
            verifying_key.verify(&unsigned, &signature).map_err(|_| {
                refusal(
                    "marketplace_signature_verification_failed",
                    Some("signature"),
                )
            })?;
        }
    }

    Ok(catalog)
}

fn decode_b64(raw: &str) -> Result<Vec<u8>, ()> {
    STANDARD
        .decode(raw.trim().as_bytes())
        .or_else(|_| URL_SAFE_NO_PAD.decode(raw.trim().trim_end_matches('=').as_bytes()))
        .map_err(|_| ())
}
