//! Host-mediated, per-plugin namespaced custody broker for C14 `host.custody.*`.
//!
//! Confined `.licopkg` plugins run with `HOME = write_root` and zero direct OS
//! Keychain or outside-directory access. Secret material crosses stdio only
//! after an explicit high-risk user grant scoped to `(pluginId, version, digest,
//! licoup.host/custody.access)`, and is authenticated-encrypted at rest inside
//! the host's private `0700` custody directory (`extension-custody/`).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use fs2::FileExt;
use lico_application::ApplicationFailure;
use lico_extension_contracts::host_bridge::{
    MAX_CUSTODY_SECRET_BYTES, is_safe_storage_id, is_valid_custody_ref,
};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::platform::extension_packages::{
    ensure_private_directory, read_bounded_text, refusal, replace_file_atomically,
};

const STAGE: &str = "extension/host-custody";
const CUSTODY_DIR: &str = "extension-custody";
const WRAP_KEY_FILE: &str = ".host-wrap.key";
const LOCK_FILE: &str = ".custody.lock";
const RECORD_SCHEMA: &str = "licoup.extension-custody.v1";
const MAX_RECORD_BYTES: usize = 64 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct SealedCustodyRecord {
    schema: String,
    plugin_id: String,
    #[serde(rename = "ref")]
    ref_name: String,
    nonce_b64: String,
    ciphertext_b64: String,
}

/// Decode a bounded base64url string (padding tolerated) into zeroizing bytes.
pub(crate) fn decode_secret_b64(encoded: &str) -> Result<Zeroizing<Vec<u8>>, ApplicationFailure> {
    let stripped = encoded.trim_end_matches('=');
    let raw = URL_SAFE_NO_PAD
        .decode(stripped.as_bytes())
        .map_err(|_| refusal("host_custody_payload_invalid", STAGE).with_field("secretBase64"))?;
    let bytes = Zeroizing::new(raw);
    if bytes.len() > MAX_CUSTODY_SECRET_BYTES {
        return Err(refusal("plugin_bridge_payload_too_large", STAGE).with_field("secretBase64"));
    }
    Ok(bytes)
}

/// Encode secret bytes as unpadded base64url inside a zeroizing string.
pub(crate) fn encode_secret_b64(bytes: &[u8]) -> Zeroizing<String> {
    Zeroizing::new(URL_SAFE_NO_PAD.encode(bytes))
}

pub(crate) struct HostCustodyBroker {
    root: PathBuf,
}

impl HostCustodyBroker {
    pub(crate) fn open(data_home: &Path) -> Self {
        Self {
            root: data_home.join(CUSTODY_DIR),
        }
    }

    fn validate_namespace(plugin_id: &str, ref_name: &str) -> Result<(), ApplicationFailure> {
        if !is_safe_storage_id(plugin_id) {
            return Err(refusal("host_custody_namespace_invalid", STAGE).with_field("pluginId"));
        }
        if !is_valid_custody_ref(ref_name) {
            return Err(refusal("host_custody_ref_invalid", STAGE).with_field("ref"));
        }
        Ok(())
    }

    fn with_lock<T>(
        &self,
        f: impl FnOnce() -> Result<T, ApplicationFailure>,
    ) -> Result<T, ApplicationFailure> {
        ensure_private_directory(&self.root)?;
        let lock_path = self.root.join(LOCK_FILE);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|_| refusal("host_custody_storage_unavailable", STAGE))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600));
        }
        file.lock_exclusive()
            .map_err(|_| refusal("host_custody_storage_unavailable", STAGE))?;
        let res = f();
        let _ = file.unlock();
        res
    }

    fn load_or_create_wrap_key(&self) -> Result<Zeroizing<[u8; 32]>, ApplicationFailure> {
        let path = self.root.join(WRAP_KEY_FILE);
        if path.exists() {
            let bytes = Zeroizing::new(
                fs::read(&path).map_err(|_| refusal("host_custody_storage_unavailable", STAGE))?,
            );
            if bytes.len() != 32 {
                return Err(refusal("host_custody_key_corrupt", STAGE));
            }
            let mut key = Zeroizing::new([0u8; 32]);
            key.copy_from_slice(&bytes);
            return Ok(key);
        }
        let mut key = Zeroizing::new([0u8; 32]);
        OsRng.fill_bytes(&mut *key);
        let tmp = self.root.join(format!(
            ".host-wrap.key.tmp.{}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)
            .map_err(|_| refusal("host_custody_storage_unavailable", STAGE))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        file.write_all(&*key)
            .and_then(|()| file.sync_all())
            .map_err(|_| refusal("host_custody_storage_unavailable", STAGE))?;
        drop(file);
        fs::rename(&tmp, &path).map_err(|_| refusal("host_custody_storage_unavailable", STAGE))?;
        Ok(key)
    }

    fn record_path(&self, plugin_id: &str, ref_name: &str) -> PathBuf {
        self.root.join(plugin_id).join(format!("{ref_name}.json"))
    }

    fn aad(plugin_id: &str, ref_name: &str) -> Vec<u8> {
        format!("{RECORD_SCHEMA}\0{plugin_id}\0{ref_name}").into_bytes()
    }

    fn seal(
        key: &[u8; 32],
        plugin_id: &str,
        ref_name: &str,
        plaintext: &[u8],
    ) -> Result<SealedCustodyRecord, ApplicationFailure> {
        let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
        let mut nonce_bytes = [0u8; 12];
        OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let aad = Self::aad(plugin_id, ref_name);
        let ciphertext = cipher
            .encrypt(
                nonce,
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| refusal("host_custody_crypto_failed", STAGE))?;
        Ok(SealedCustodyRecord {
            schema: RECORD_SCHEMA.to_owned(),
            plugin_id: plugin_id.to_owned(),
            ref_name: ref_name.to_owned(),
            nonce_b64: URL_SAFE_NO_PAD.encode(nonce_bytes),
            ciphertext_b64: URL_SAFE_NO_PAD.encode(ciphertext),
        })
    }

    fn unseal(
        key: &[u8; 32],
        plugin_id: &str,
        ref_name: &str,
        record: &SealedCustodyRecord,
    ) -> Result<Zeroizing<Vec<u8>>, ApplicationFailure> {
        if record.schema != RECORD_SCHEMA
            || record.plugin_id != plugin_id
            || record.ref_name != ref_name
        {
            return Err(refusal("host_custody_record_corrupt", STAGE));
        }
        let nonce_raw = URL_SAFE_NO_PAD
            .decode(record.nonce_b64.as_bytes())
            .map_err(|_| refusal("host_custody_record_corrupt", STAGE))?;
        if nonce_raw.len() != 12 {
            return Err(refusal("host_custody_record_corrupt", STAGE));
        }
        let ciphertext = URL_SAFE_NO_PAD
            .decode(record.ciphertext_b64.as_bytes())
            .map_err(|_| refusal("host_custody_record_corrupt", STAGE))?;
        let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
        let aad = Self::aad(plugin_id, ref_name);
        let plaintext = cipher
            .decrypt(
                Nonce::from_slice(&nonce_raw),
                Payload {
                    msg: &ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| refusal("host_custody_record_corrupt", STAGE))?;
        Ok(Zeroizing::new(plaintext))
    }

    pub(crate) fn get(
        &self,
        plugin_id: &str,
        ref_name: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, ApplicationFailure> {
        Self::validate_namespace(plugin_id, ref_name)?;
        self.with_lock(|| {
            let path = self.record_path(plugin_id, ref_name);
            let Some(text) = read_bounded_text(&path, MAX_RECORD_BYTES)? else {
                return Ok(None);
            };
            let record: SealedCustodyRecord = serde_json::from_str(&text)
                .map_err(|_| refusal("host_custody_record_corrupt", STAGE))?;
            let key = self.load_or_create_wrap_key()?;
            Self::unseal(&key, plugin_id, ref_name, &record).map(Some)
        })
    }

    pub(crate) fn set(
        &self,
        plugin_id: &str,
        ref_name: &str,
        secret: &[u8],
    ) -> Result<(), ApplicationFailure> {
        Self::validate_namespace(plugin_id, ref_name)?;
        if secret.len() > MAX_CUSTODY_SECRET_BYTES {
            return Err(
                refusal("plugin_bridge_payload_too_large", STAGE).with_field("secretBase64")
            );
        }
        self.with_lock(|| {
            let key = self.load_or_create_wrap_key()?;
            let sealed = Self::seal(&key, plugin_id, ref_name, secret)?;
            let text = serde_json::to_string(&sealed)
                .map_err(|_| refusal("host_custody_crypto_failed", STAGE))?;
            let ns_dir = self.root.join(plugin_id);
            ensure_private_directory(&ns_dir)?;
            replace_file_atomically(&self.record_path(plugin_id, ref_name), &text)
        })
    }

    pub(crate) fn set_if_absent(
        &self,
        plugin_id: &str,
        ref_name: &str,
        secret: &[u8],
    ) -> Result<bool, ApplicationFailure> {
        Self::validate_namespace(plugin_id, ref_name)?;
        if secret.len() > MAX_CUSTODY_SECRET_BYTES {
            return Err(
                refusal("plugin_bridge_payload_too_large", STAGE).with_field("secretBase64")
            );
        }
        self.with_lock(|| {
            let path = self.record_path(plugin_id, ref_name);
            if path.exists() {
                return Ok(false);
            }
            let key = self.load_or_create_wrap_key()?;
            let sealed = Self::seal(&key, plugin_id, ref_name, secret)?;
            let text = serde_json::to_string(&sealed)
                .map_err(|_| refusal("host_custody_crypto_failed", STAGE))?;
            let ns_dir = self.root.join(plugin_id);
            ensure_private_directory(&ns_dir)?;
            replace_file_atomically(&path, &text)?;
            Ok(true)
        })
    }

    pub(crate) fn delete(&self, plugin_id: &str, ref_name: &str) -> Result<(), ApplicationFailure> {
        Self::validate_namespace(plugin_id, ref_name)?;
        self.with_lock(|| {
            let path = self.record_path(plugin_id, ref_name);
            match fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(_) => Err(refusal("host_custody_storage_unavailable", STAGE)),
            }
        })
    }

    pub(crate) fn delete_if_matches(
        &self,
        plugin_id: &str,
        ref_name: &str,
        expected: &[u8],
    ) -> Result<bool, ApplicationFailure> {
        Self::validate_namespace(plugin_id, ref_name)?;
        self.with_lock(|| {
            let path = self.record_path(plugin_id, ref_name);
            let Some(text) = read_bounded_text(&path, MAX_RECORD_BYTES)? else {
                return Ok(false);
            };
            let record: SealedCustodyRecord = serde_json::from_str(&text)
                .map_err(|_| refusal("host_custody_record_corrupt", STAGE))?;
            let key = self.load_or_create_wrap_key()?;
            let existing = Self::unseal(&key, plugin_id, ref_name, &record)?;
            if existing.as_slice().ct_eq(expected).unwrap_u8() != 1 {
                return Ok(false);
            }
            match fs::remove_file(&path) {
                Ok(()) => Ok(true),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(_) => Err(refusal("host_custody_storage_unavailable", STAGE)),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custody_broker_isolates_namespaces_and_supports_atomic_cas() {
        let dir = tempfile::tempdir().expect("tempdir");
        let broker = HostCustodyBroker::open(dir.path());

        assert!(
            broker
                .get("io.example.entry", "device.key")
                .unwrap()
                .is_none()
        );
        assert!(
            broker
                .set_if_absent("io.example.entry", "device.key", b"alpha")
                .unwrap()
        );
        assert!(
            !broker
                .set_if_absent("io.example.entry", "device.key", b"beta")
                .unwrap()
        );
        assert_eq!(
            broker
                .get("io.example.entry", "device.key")
                .unwrap()
                .unwrap()
                .as_slice(),
            b"alpha"
        );
        // Namespace isolation across plugins.
        assert!(
            broker
                .get("com.other.plugin", "device.key")
                .unwrap()
                .is_none()
        );

        // Constant-time CAS delete.
        assert!(
            !broker
                .delete_if_matches("io.example.entry", "device.key", b"wrong")
                .unwrap()
        );
        assert!(
            broker
                .delete_if_matches("io.example.entry", "device.key", b"alpha")
                .unwrap()
        );
        assert!(
            broker
                .get("io.example.entry", "device.key")
                .unwrap()
                .is_none()
        );

        // Invalid refs refused.
        assert!(broker.set("io.example.entry", "../escape", b"x").is_err());
        assert!(broker.set("../escape", "valid", b"x").is_err());
    }
}
