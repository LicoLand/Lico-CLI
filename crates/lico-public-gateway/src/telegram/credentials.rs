//! Bot token custody under the portable private data root.
//!
//! Inventory and status never return the token.

use anyhow::{Result, ensure};
use lico_foundation::platform::file_security::{
    atomic_write_private_text, ensure_private_dir, read_private_text_bounded,
    remove_private_state_marker,
};
use lico_foundation::platform::paths;
use serde_json::{Value, json};
use std::path::PathBuf;

const STATE_DIRECTORY: &str = "telegram-gateway";
const TOKEN_FILE: &str = "bot.token";
const MAX_TOKEN_BYTES: usize = 512;
pub const CREDENTIALS_SCHEMA: &str = "licoup.telegram-gateway-credentials.v1";

fn root_dir() -> Result<PathBuf> {
    let root = paths::portable_data_dir()?.join(STATE_DIRECTORY);
    ensure_private_dir(&root)?;
    Ok(root)
}

fn token_path() -> Result<PathBuf> {
    Ok(root_dir()?.join(TOKEN_FILE))
}

fn validate_token(token: &str) -> Result<()> {
    let trimmed = token.trim();
    ensure!(!trimmed.is_empty(), "telegram_gateway_token_invalid");
    ensure!(
        trimmed.len() <= MAX_TOKEN_BYTES,
        "telegram_gateway_token_invalid"
    );
    ensure!(
        !trimmed.chars().any(|ch| ch.is_whitespace()),
        "telegram_gateway_token_invalid"
    );
    ensure!(
        trimmed.contains(':') && trimmed.is_ascii(),
        "telegram_gateway_token_invalid"
    );
    Ok(())
}

/// Persist a BotFather token into the private data root.
pub fn set_bot_token(token: &str) -> Result<Value> {
    validate_token(token)?;
    let path = token_path()?;
    atomic_write_private_text(&path, token.trim())?;
    credentials_status()
}

/// Remove the stored token.
pub fn clear_bot_token() -> Result<Value> {
    let path = token_path()?;
    let _ = remove_private_state_marker(&path)?;
    credentials_status()
}

/// Whether a stored token is available (never returns the secret).
pub fn token_configured() -> Result<bool> {
    Ok(load_bot_token()?.is_some())
}

/// Load the bot token from the private store for gateway runtime use.
pub fn load_bot_token() -> Result<Option<String>> {
    if let Some(stored) = read_private_text_bounded(&token_path()?, MAX_TOKEN_BYTES)? {
        let trimmed = stored.trim().to_owned();
        if !trimmed.is_empty() {
            validate_token(&trimmed)?;
            return Ok(Some(trimmed));
        }
    }
    Ok(None)
}

pub fn credentials_status() -> Result<Value> {
    let stored = token_configured()?;
    Ok(json!({
        "ok": true,
        "schemaVersion": CREDENTIALS_SCHEMA,
        "configured": stored,
        "tokenSource": if stored { "store" } else { "none" },
        "token": if stored { "configured" } else { "missing" },
    }))
}

/// The custody port the channel adapter asks for its bot token: this host's
/// private store, never the adapter's own read. Secret material is
/// handed over as `SecretToken` — zeroizing, redacted, never serialized.
struct ProductTokenCustody;

impl a4mc::CustodyPort for ProductTokenCustody {
    fn channel_token(
        &self,
        channel: &a4mc::ChannelId,
    ) -> Result<Option<a4mc::SecretToken>, a4mc::ChannelError> {
        if channel.as_str() != a4mc_telegram::CHANNEL {
            return Ok(None);
        }
        load_bot_token()
            .map_err(|_| {
                a4mc::ChannelError::new(
                    "licoup_telegram_custody_failed",
                    "bot token custody read failed",
                )
            })?
            .map(|token| {
                a4mc::SecretToken::try_from_string(token).map_err(|_| {
                    a4mc::ChannelError::new(
                        "licoup_telegram_token_invalid",
                        "stored bot token failed validation",
                    )
                })
            })
            .transpose()
    }
}

/// Install this host's token custody on the a4mc contract. One composition
/// owns the port per process; the channel process calls this once at startup.
pub fn install_custody() -> Result<(), &'static str> {
    a4mc::custody::install(std::sync::Arc::new(ProductTokenCustody))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::process::Command;

    #[test]
    fn set_status_and_clear_never_echo_token() {
        if let Some(parent) = env::var_os("LICOUP_CREDENTIAL_TEST_CHILD") {
            let root = PathBuf::from(parent).join(uuid::Uuid::new_v4().to_string());
            ensure_private_dir(&root).unwrap();
            lico_foundation::platform::launch::initialize(vec![
                "--data-home".into(),
                root.to_str().unwrap().to_owned(),
            ])
            .unwrap();
            assert!(load_bot_token().unwrap().is_none());
            assert_eq!(credentials_status().unwrap()["tokenSource"], "none");
            let status = set_bot_token("123456:ABC-DEF_test_token").unwrap();
            assert_eq!(status["configured"], true);
            assert_eq!(status["token"], "configured");
            assert_eq!(status["tokenSource"], "store");
            let serialized = status.to_string();
            assert!(!serialized.contains("ABC-DEF_test_token"));
            assert_eq!(
                load_bot_token().unwrap().as_deref(),
                Some("123456:ABC-DEF_test_token")
            );
            let cleared = clear_bot_token().unwrap();
            assert_eq!(cleared["configured"], false);
            assert_eq!(cleared["token"], "missing");
            assert_eq!(cleared["tokenSource"], "none");
            assert!(!token_configured().unwrap());
            return;
        }
        let root = env::temp_dir().join(format!("licoup-tg-cred-{}", uuid::Uuid::new_v4()));
        ensure_private_dir(&root).unwrap();
        let status = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "telegram::credentials::tests::set_status_and_clear_never_echo_token",
            ])
            .env_clear()
            .env("TELEGRAM_BOT_TOKEN", "fixture:ignored")
            .env("LICOUP_CREDENTIAL_TEST_CHILD", &root)
            .status();
        let exercised_store = std::fs::read_dir(&root)
            .unwrap()
            .any(|entry| entry.unwrap().path().join(STATE_DIRECTORY).is_dir());
        std::fs::remove_dir_all(root).unwrap();
        assert!(status.unwrap().success());
        assert!(exercised_store);
    }

    #[test]
    fn rejects_invalid_token_shapes() {
        assert!(validate_token("").is_err());
        assert!(validate_token("no-colon").is_err());
        assert!(validate_token("123:has space").is_err());
    }
}
