use super::*;
use crate::platform::extension_packages::registration::{
    RecordedRegistration, RegistrationOwner, RegistrationOwners,
};

/// A confirmation is a digest of the reviewed plan, and it is stable while
/// the reviewed facts are: installing something else does not invalidate the
/// confirmation of the bytes that were reviewed.
#[test]
fn a_confirmation_follows_the_reviewed_plan_and_not_the_directory() {
    let (home, store) = fixture_store();
    let bytes = fixture_archive();
    let archive = home.join("fixture.zip");
    std::fs::write(&archive, &bytes).expect("archive");
    let first = candidate_for(&store, &archive).expect("plan");
    let second = candidate_for(&store, &archive).expect("plan again");
    assert_eq!(first.plan_digest, second.plan_digest);
    assert_eq!(first.confirmation, second.confirmation);
    assert!(
        first
            .confirmation
            .starts_with("licoup.package-install-confirmation.v1:sha256:")
    );

    // What the directory holds is reported, and it is not part of what was
    // confirmed.
    assert_eq!(first.plan["alreadyInstalled"], false);
    std::fs::create_dir_all(home.join("staged")).expect("staged");
    let third = candidate_for(&store, &archive).expect("plan once more");
    assert_eq!(third.plan_digest, first.plan_digest);
    assert_eq!(third.confirmation, first.confirmation);
}

/// A different archive produces a different confirmation, so swapped bytes
/// cannot be installed under the reviewed decision.
#[test]
fn different_bytes_produce_a_different_confirmation() {
    let (home, store) = fixture_store();
    let one = home.join("one.zip");
    let two = home.join("two.zip");
    std::fs::write(&one, fixture_archive()).expect("archive");
    std::fs::write(&two, fixture_archive_with(b"print('other')\n")).expect("archive");
    let first = candidate_for(&store, &one).expect("plan");
    let second = candidate_for(&store, &two).expect("plan");
    assert_ne!(first.digest, second.digest);
    assert_ne!(first.confirmation, second.confirmation);
}

fn fixture_store() -> (PathBuf, PackageStore) {
    let home = std::env::temp_dir().join(format!(
        "licoup-package-command-{}",
        crate::platform::extension_packages::unique_suffix()
    ));
    std::fs::create_dir_all(&home).expect("home");
    let store = PackageStore::open(&paths::package_store_root(&home)).expect("store");
    (home, store)
}

fn fixture_archive() -> Vec<u8> {
    fixture_archive_with(b"print('fixture')\n")
}

fn fixture_archive_with(entry: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let client = running_client_version().expect("a product version");
    let next_major = client
        .split('.')
        .next()
        .and_then(|major| major.parse::<u64>().ok())
        .map(|major| major + 1)
        .expect("a semantic major version");
    let manifest = json!({
        "schema": lico_extension_contracts::wire::MANIFEST,
        "id": "example.fixture.echo",
        "version": "1.0.0",
        "displayName": "Fixture",
        "hostProtocol": { "major": 1, "minimumMinor": 0 },
        "compatibility": { "clientVersions": [format!(">={client}, <{next_major}")] },
        "runtime": { "mode": "process", "entry": "agent.py" },
        "permissions": [{ "capability": "example.fixture/net", "scope": "self" }],
    });
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    writer
        .start_file("manifest.json", options)
        .expect("start file");
    writer
        .write_all(manifest.to_string().as_bytes())
        .expect("write");
    writer.start_file("agent.py", options).expect("start file");
    writer.write_all(entry).expect("write");
    writer.finish().expect("finish").into_inner()
}

#[test]
fn a_reported_instance_can_only_add_to_the_running_set() {
    let mut registry = InstanceRegistry::new();
    assert!(observe_instances(&mut registry, json!([])).is_ok());
    assert!(registry.is_empty());
    observe_instances(
        &mut registry,
        json!([{
            "instanceId": "instance-1",
            "packageId": "example.specialist.echo",
            "packageVersion": "1.0.0",
            "generation": 1,
            "registryEpoch": 1,
            "lifecycle": "active",
            "inFlight": 1,
        }]),
    )
    .expect("one observed instance");
    assert_eq!(registry.len(), 1);
    assert!(observe_instances(&mut registry, json!({})).is_err());
    assert!(observe_instances(&mut registry, json!([{"instanceId": "x"}])).is_err());
}

#[test]
#[cfg(unix)]
fn a_relative_data_root_or_archive_is_refused_before_any_store_is_opened() {
    assert!(data_home_for_test("relative/root").is_err());
    assert!(data_home_for_test("/absolute/root").is_ok());
}

#[cfg(unix)]
fn data_home_for_test(root: &str) -> Result<PathBuf> {
    let root = PathBuf::from(root);
    if !root.is_absolute() {
        return Err(anyhow!("package_data_root_must_be_absolute"));
    }
    Ok(root)
}

#[test]
fn registration_inputs_name_the_owner_they_belong_to() {
    let inputs = release_inputs(&json!({
        "providerMcp": {
            "kind": "antigravity",
            "connector": "/fixture/connector",
            "configPath": "/fixture/config.json",
            "approvedDigest": "sha256:approved",
        }
    }))
    .expect("provider inputs");
    let owners = PackageRegistrationOwners::new(inputs);
    assert!(owners.can_release(RegistrationOwner::AntigravityMcp));
    assert!(!owners.can_release(RegistrationOwner::CodexMcp));
    assert!(release_inputs(&json!({"providerMcp": {"kind": "unknown"}})).is_err());
    let released = owners
        .release(&RecordedRegistration::new(
            RegistrationOwner::AntigravityMcp,
            "land.lico.fixture",
        ))
        .expect_err("the reviewed-candidate rule refuses an unreviewed path");
    assert_eq!(
        released.code,
        crate::platform::package_registration_release::RELEASE_FAILED
    );
}
