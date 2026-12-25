use anyhow::{Result, anyhow, ensure};
use core_foundation::base::TCFType;
use core_foundation::string::CFString;
use core_foundation_sys::array::{CFArrayGetCount, CFArrayGetTypeID, CFArrayGetValueAtIndex};
use core_foundation_sys::base::{CFGetTypeID, CFRelease, CFTypeID, CFTypeRef, kCFAllocatorDefault};
use core_foundation_sys::error::CFErrorRef;
use core_foundation_sys::string::CFStringRef;
use credential_lease_keychain::{
    AddItemOutcome, Keychain, KeychainAuthContext, KeychainError, KeychainErrorKind,
    KeychainItemProvenance, KeychainItemQuery,
};
use security_framework_sys::access_control::kSecAttrAccessibleWhenUnlockedThisDeviceOnly;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ptr;

use super::ledger::{LedgerEntry, locator_digest};
use crate::core::authorized_secure_record::SecureRecordLocator;
use crate::platform::user_presence::UserPresenceSession;

const SERVICE_PREFIX: &str = "land.lico.desktop.authorized-ledger.v1";
const LEGACY_SERVICE_PREFIX: &str = "land.lico.licoup.authorized-ledger.v1";
const EXPECTED_BUNDLE_IDENTIFIER: &str = "land.lico.desktop";
const EXPECTED_CUSTODY_BUNDLE_IDENTIFIER: &str = "land.lico.desktop.custody";
const PROOF_SCHEMA: &str = "licoup.authorized-secure-ledger-proof.v1";

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecTaskCreateFromSelf(allocator: *const core::ffi::c_void) -> CFTypeRef;
    fn SecTaskCopyValueForEntitlement(
        task: CFTypeRef,
        entitlement: CFStringRef,
        error: *mut CFErrorRef,
    ) -> CFTypeRef;
}

#[derive(Clone, Debug)]
pub(super) struct LoadedGeneration {
    pub(super) entry: LedgerEntry,
    pub(super) proof_complete: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct PersistentReferenceProof {
    schema_version: String,
    generation: u64,
    entry_digest_sha256: String,
    record_account: String,
    persistent_reference_digest_sha256: String,
}

#[derive(Clone, Debug)]
struct ProtectedItem {
    data: Vec<u8>,
    persistent_reference: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AddDisposition {
    Added,
    Duplicate,
}

pub(super) struct MacosKeychainLedger {
    access_group: String,
}

impl MacosKeychainLedger {
    pub(super) fn new() -> Result<Self> {
        Ok(Self {
            access_group: expected_access_group()?,
        })
    }

    pub(super) fn available() -> bool {
        crate::platform::user_presence::available() && expected_access_group().is_ok()
    }

    pub(super) fn load_generation(
        &self,
        session: &UserPresenceSession,
        locator: &SecureRecordLocator,
        generation: u64,
        repair_incomplete: bool,
    ) -> Result<Option<LoadedGeneration>> {
        let service = service(locator);
        let record_account = record_account(generation);
        let mut active_service = service.clone();
        let record_item = match self.copy_protected_item(session, &service, &record_account)? {
            Some(item) => item,
            None => {
                // One-time migration read from legacy Keychain service namespace.
                let legacy_svc = legacy_service(locator);
                let Some(legacy_item) =
                    self.copy_protected_item(session, &legacy_svc, &record_account)?
                else {
                    ensure!(
                        self.copy_protected_item(session, &service, &proof_account(generation))?
                            .is_none(),
                        "authorized_secure_record_ledger_orphan_proof"
                    );
                    return Ok(None);
                };
                if self
                    .add_or_verify_protected_item(
                        session,
                        &service,
                        &record_account,
                        &legacy_item.data,
                    )
                    .is_ok()
                {
                    if let Ok(Some(copied)) =
                        self.copy_protected_item(session, &service, &record_account)
                    {
                        copied
                    } else {
                        active_service = legacy_svc;
                        legacy_item
                    }
                } else {
                    active_service = legacy_svc;
                    legacy_item
                }
            }
        };
        let record_json = String::from_utf8(record_item.data.clone())
            .map_err(|_| anyhow!("authorized_secure_record_ledger_entry_invalid"))?;
        let entry = LedgerEntry::from_json(locator, &record_json)?;
        ensure!(
            entry.generation() == generation,
            "authorized_secure_record_ledger_generation_mismatch"
        );
        let proof = PersistentReferenceProof::new(
            &entry,
            &record_account,
            &record_item.persistent_reference,
        );
        let proof_json = serde_json::to_vec(&proof)?;
        let proof_name = proof_account(generation);
        let stored_proof = self.copy_protected_item(session, &active_service, &proof_name)?;
        let proof_complete = match stored_proof {
            Some(item) => {
                ensure!(
                    item.data == proof_json,
                    "authorized_secure_record_ledger_provenance_mismatch"
                );
                true
            }
            None if repair_incomplete => {
                self.add_or_verify_protected_item(
                    session,
                    &active_service,
                    &proof_name,
                    &proof_json,
                )?;
                true
            }
            None => false,
        };
        Ok(Some(LoadedGeneration {
            entry,
            proof_complete,
        }))
    }

    pub(super) fn append(
        &self,
        session: &UserPresenceSession,
        locator: &SecureRecordLocator,
        entry: &LedgerEntry,
    ) -> Result<()> {
        entry.validate(locator)?;
        let service = service(locator);
        let account = record_account(entry.generation());
        let entry_json = entry.to_json()?.into_bytes();
        self.add_or_verify_protected_item(session, &service, &account, &entry_json)?;
        let record_item = self
            .copy_protected_item(session, &service, &account)?
            .ok_or_else(|| anyhow!("authorized_secure_record_ledger_append_incomplete"))?;
        let proof =
            PersistentReferenceProof::new(entry, &account, &record_item.persistent_reference);
        self.add_or_verify_protected_item(
            session,
            &service,
            &proof_account(entry.generation()),
            &serde_json::to_vec(&proof)?,
        )
    }

    fn add_or_verify_protected_item(
        &self,
        session: &UserPresenceSession,
        service: &str,
        account: &str,
        data: &[u8],
    ) -> Result<()> {
        match self.add_protected_item(session, service, account, data)? {
            AddDisposition::Added => Ok(()),
            AddDisposition::Duplicate => {
                let existing = self
                    .copy_protected_item(session, service, account)?
                    .ok_or_else(|| anyhow!("authorized_secure_record_ledger_append_race"))?;
                ensure!(
                    existing.data == data,
                    "authorized_secure_record_compare_and_swap_failed"
                );
                Ok(())
            }
        }
    }

    fn add_protected_item(
        &self,
        session: &UserPresenceSession,
        service: &str,
        account: &str,
        data: &[u8],
    ) -> Result<AddDisposition> {
        ensure!(
            !data.is_empty() && data.len() <= 384 * 1024,
            "authorized_secure_record_ledger_item_invalid"
        );
        let effect_lock = session.effect_lock();
        let _effect = effect_lock
            .lock()
            .map_err(|_| anyhow!("authorized_secure_record_user_presence_unavailable"))?;
        // The Credential-Lease keychain backend owns every SecItem call —
        // access group, synchronizable flag, data-protection routing, the
        // user-presence SecAccessControl, and the error classification. The
        // ledger keeps its append-only contract and attribute provenance.
        let keychain = Keychain::selected()
            .ok_or_else(|| anyhow!("authorized_secure_record_keychain_add_failed"))?;
        let secret = credential_lease::SecretBytes::try_from_bytes(data.to_vec())
            .map_err(|_| anyhow!("authorized_secure_record_ledger_item_invalid"))?;
        let query = self
            .item_query(service, account)
            .map_err(|_| anyhow!("authorized_secure_record_ledger_item_invalid"))?;
        let context = KeychainAuthContext::from_cf_type(session.as_cf_type());
        match keychain
            .add_item(&context, &query, &secret)
            .map_err(|error| keychain_effect_error(error, "add"))?
        {
            AddItemOutcome::Added => Ok(AddDisposition::Added),
            AddItemOutcome::Duplicate => Ok(AddDisposition::Duplicate),
        }
    }

    fn copy_protected_item(
        &self,
        session: &UserPresenceSession,
        service: &str,
        account: &str,
    ) -> Result<Option<ProtectedItem>> {
        let effect_lock = session.effect_lock();
        let _effect = effect_lock
            .lock()
            .map_err(|_| anyhow!("authorized_secure_record_user_presence_unavailable"))?;
        let keychain = Keychain::selected()
            .ok_or_else(|| anyhow!("authorized_secure_record_keychain_read_failed"))?;
        let query = self
            .item_query(service, account)
            .map_err(|_| anyhow!("authorized_secure_record_ledger_item_invalid"))?;
        let context = KeychainAuthContext::from_cf_type(session.as_cf_type());
        let Some(item) = keychain
            .copy_item(&context, &query)
            .map_err(|error| keychain_effect_error(error, "read"))?
        else {
            return Ok(None);
        };
        self.validate_attributes(item.provenance(), service, account)?;
        let persistent_reference = item
            .persistent_reference()
            .map(<[u8]>::to_vec)
            .filter(|reference| !reference.is_empty())
            .ok_or_else(|| {
                anyhow!("authorized_secure_record_keychain_persistent_reference_missing")
            })?;
        Ok(Some(ProtectedItem {
            data: item.secret().expose_bytes().to_vec(),
            persistent_reference,
        }))
    }

    /// The ledger pins every item to the Data Protection Keychain under the
    /// process's own access group with an explicit non-synchronizable flag —
    /// the same attributes [`Self::validate_attributes`] then demands back.
    fn item_query<'a>(
        &'a self,
        service: &'a str,
        account: &'a str,
    ) -> Result<KeychainItemQuery<'a>> {
        Ok(KeychainItemQuery::new(service, account)?
            .with_access_group(self.access_group.as_str())
            .with_synchronizable(false)
            .with_data_protection(true))
    }

    /// The crate reports the item's raw `kSecAttrAccessible` encoding and a
    /// flag for the access control its own writes always set (user presence,
    /// accessible when unlocked, this device only); the ledger demands the
    /// same values it declared at write time.
    fn validate_attributes(
        &self,
        provenance: &KeychainItemProvenance,
        service: &str,
        account: &str,
    ) -> Result<()> {
        // SAFETY: reading an SDK-exported immutable static is valid for the
        // process lifetime.
        let expected_accessible =
            unsafe { CFString::wrap_under_get_rule(kSecAttrAccessibleWhenUnlockedThisDeviceOnly) };
        ensure!(
            provenance.service() == Some(service)
                && provenance.account() == Some(account)
                && provenance.access_group() == Some(self.access_group.as_str())
                && provenance.accessible() == Some(expected_accessible.to_string().as_str())
                && provenance.synchronizable() == Some(false)
                && provenance.has_backend_access_control(),
            "authorized_secure_record_keychain_provenance_invalid"
        );
        Ok(())
    }
}

/// Map a backend refusal to the ledger's stable codes. An
/// `AuthorizationRequired` kind additionally revokes the process-scoped
/// presence session — a lock, logout, or credential change means the next
/// explicit operation authenticates again — while the OS status travels on
/// the error exactly as the direct SecItem path reported it.
fn keychain_effect_error(error: KeychainError, operation: &'static str) -> anyhow::Error {
    if error.kind() == KeychainErrorKind::AuthorizationRequired {
        crate::platform::user_presence::invalidate();
    }
    let status = error
        .os_status()
        .map(|status| format!(":{status}"))
        .unwrap_or_default();
    let code = match error.code() {
        "credential_lease_keychain_access_control_unavailable" => {
            "authorized_secure_record_keychain_access_control_unavailable"
        }
        "credential_lease_keychain_data_invalid" => {
            "authorized_secure_record_keychain_result_invalid"
        }
        _ => match operation {
            "add" => "authorized_secure_record_keychain_add_failed",
            _ => "authorized_secure_record_keychain_read_failed",
        },
    };
    anyhow!("{code}{status}")
}

impl PersistentReferenceProof {
    fn new(entry: &LedgerEntry, record_account: &str, persistent_reference: &[u8]) -> Self {
        Self {
            schema_version: PROOF_SCHEMA.to_owned(),
            generation: entry.generation(),
            entry_digest_sha256: entry.entry_digest_sha256().to_owned(),
            record_account: record_account.to_owned(),
            persistent_reference_digest_sha256: format!(
                "{:x}",
                Sha256::digest(persistent_reference)
            ),
        }
    }
}

fn expected_access_group() -> Result<String> {
    let application_identifier = entitlement_string("com.apple.application-identifier")?;
    let groups = entitlement_string_array("keychain-access-groups")?;
    resolve_expected_access_group(&application_identifier, &groups)
}

fn resolve_expected_access_group(
    application_identifier: &str,
    groups: &[String],
) -> Result<String> {
    let prefix = application_identifier
        .strip_suffix(EXPECTED_CUSTODY_BUNDLE_IDENTIFIER)
        .or_else(|| application_identifier.strip_suffix(EXPECTED_BUNDLE_IDENTIFIER))
        .filter(|prefix| !prefix.is_empty() && prefix.ends_with('.'))
        .ok_or_else(|| anyhow!("authorized_secure_record_application_identity_invalid"))?;
    let expected_group = format!("{prefix}{EXPECTED_BUNDLE_IDENTIFIER}");
    ensure!(
        groups.iter().any(|value| value == &expected_group),
        "authorized_secure_record_keychain_access_group_unavailable"
    );
    Ok(expected_group)
}

fn entitlement_value(name: &str) -> Result<CFTypeRef> {
    let entitlement = CFString::from(name);
    // SAFETY: both functions return +1 Core Foundation objects. Error detail is
    // intentionally not exposed because it may contain local signing metadata.
    let task = unsafe { SecTaskCreateFromSelf(kCFAllocatorDefault) };
    ensure!(
        !task.is_null(),
        "authorized_secure_record_application_identity_unavailable"
    );
    let mut error: CFErrorRef = ptr::null_mut();
    let value = unsafe {
        SecTaskCopyValueForEntitlement(task, entitlement.as_concrete_TypeRef(), &mut error)
    };
    unsafe { CFRelease(task) };
    if !error.is_null() {
        unsafe { CFRelease(error.cast()) };
    }
    ensure!(
        !value.is_null(),
        "authorized_secure_record_application_entitlement_missing"
    );
    Ok(value)
}

fn entitlement_string(name: &str) -> Result<String> {
    let value = entitlement_value(name)?;
    ensure!(
        unsafe { CFGetTypeID(value) } == CFString::type_id(),
        "authorized_secure_record_application_entitlement_invalid"
    );
    let value = unsafe { CFString::wrap_under_create_rule(value.cast()) };
    Ok(value.to_string())
}

fn entitlement_string_array(name: &str) -> Result<Vec<String>> {
    let value = entitlement_value(name)?;
    ensure!(
        unsafe { CFGetTypeID(value) } == unsafe { CFArrayGetTypeID() },
        "authorized_secure_record_application_entitlement_invalid"
    );
    let count = unsafe { CFArrayGetCount(value.cast()) };
    let mut result = Vec::with_capacity(count as usize);
    for index in 0..count {
        let item = unsafe { CFArrayGetValueAtIndex(value.cast(), index) } as CFTypeRef;
        ensure!(
            !item.is_null() && unsafe { CFGetTypeID(item) } == CFString::type_id(),
            "authorized_secure_record_application_entitlement_invalid"
        );
        let item = unsafe { CFString::wrap_under_get_rule(item.cast()) };
        result.push(item.to_string());
    }
    unsafe { CFRelease(value) };
    Ok(result)
}

fn service(locator: &SecureRecordLocator) -> String {
    format!("{SERVICE_PREFIX}.{}", locator_digest(locator))
}

fn legacy_service(locator: &SecureRecordLocator) -> String {
    format!("{LEGACY_SERVICE_PREFIX}.{}", locator_digest(locator))
}

fn record_account(generation: u64) -> String {
    format!("generation-{generation:020}.record")
}

fn proof_account(generation: u64) -> String {
    format!("generation-{generation:020}.proof")
}

#[allow(dead_code)]
fn _assert_cf_type_id(_: CFTypeID) {}

#[cfg(test)]
mod tests {
    use super::resolve_expected_access_group;

    #[test]
    fn resolve_expected_access_group_accepts_outer_app_and_custody_helper() {
        let groups = vec!["TEAMID1234.land.lico.desktop".to_string()];
        assert_eq!(
            resolve_expected_access_group("TEAMID1234.land.lico.desktop", &groups).unwrap(),
            "TEAMID1234.land.lico.desktop"
        );
        assert_eq!(
            resolve_expected_access_group("TEAMID1234.land.lico.desktop.custody", &groups).unwrap(),
            "TEAMID1234.land.lico.desktop"
        );
        assert!(resolve_expected_access_group("TEAMID1234.other.bundle", &groups).is_err());
        assert!(resolve_expected_access_group("land.lico.desktop", &groups).is_err());
        assert!(resolve_expected_access_group("TEAMID1234.land.lico.desktop", &[]).is_err());
    }
}
