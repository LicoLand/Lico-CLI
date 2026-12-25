use super::*;

#[test]
fn collect_releases_every_recorded_registration_through_its_owner_before_the_bytes_move() {
    let home = DataHome::new("release");
    installed_with_registration(&home, VERSION);
    let owners = RecordingOwners {
        released: std::cell::RefCell::new(Vec::new()),
        refuse: None,
    };
    let store = home.store();
    let outcome = drained_for(&home, VERSION)
        .collect(&store, &InstanceRegistry::new(), &owners)
        .expect("collect");

    assert_eq!(
        owners.released.borrow().as_slice(),
        ["antigravity-mcp:land.lico.fixture"],
        "the owner that wrote the entry is the owner asked to remove it"
    );
    assert_eq!(outcome.released_registrations.len(), 1);
    assert!(outcome.released_registrations[0].removed);
    assert!(outcome.reclaimed_bytes > 0);
    assert!(outcome.preserved.history && outcome.preserved.credentials);
    assert!(
        !store.installed_path(PACKAGE_ID, VERSION).exists(),
        "the bytes are reclaimed after the registrations are released"
    );
}

#[test]
fn a_refused_registration_release_stops_the_uninstall_with_the_bytes_still_in_place() {
    let home = DataHome::new("release-refused");
    installed_with_registration(&home, VERSION);
    let owners = RecordingOwners {
        released: std::cell::RefCell::new(Vec::new()),
        refuse: Some("package_registration_release_inputs_missing"),
    };
    let store = home.store();
    let failure = drained_for(&home, VERSION)
        .collect(&store, &InstanceRegistry::new(), &owners)
        .expect_err("the owner refused");
    assert_eq!(failure.code, "package_registration_release_inputs_missing");
    assert!(owners.released.borrow().is_empty());
    assert!(
        store
            .installed_path(PACKAGE_ID, VERSION)
            .join("agent.py")
            .exists(),
        "a refused release leaves the package installed rather than half removed"
    );
    assert!(
        store
            .installed_version(PACKAGE_ID, VERSION)
            .expect("read")
            .is_some(),
        "the record survives with the bytes"
    );
}

#[test]
fn a_running_instance_blocks_collect_and_the_owner_is_never_asked() {
    let home = DataHome::new("release-running");
    installed_with_registration(&home, VERSION);
    let owners = RecordingOwners {
        released: std::cell::RefCell::new(Vec::new()),
        refuse: None,
    };
    let store = home.store();
    let admission = store
        .admit_activation(PACKAGE_ID, VERSION)
        .expect("the version covers this client");
    let identity = InstanceIdentity::new(
        "instance-live",
        PACKAGE_ID,
        VERSION,
        1,
        7,
        Vec::<String>::new(),
    )
    .expect("identity");
    let mut machine = InstanceMachine::prepare(admission, identity).expect("preparing");
    machine.activate().expect("active");
    let mut registry = InstanceRegistry::new();
    registry.insert(machine);

    let failure = drained_for(&home, VERSION)
        .collect(&store, &registry, &owners)
        .expect_err("an active instance blocks the reclaim");
    assert_eq!(failure.code, "package_instance_still_active");
    assert!(
        owners.released.borrow().is_empty(),
        "nothing is released while the package is still serving"
    );
    assert!(
        store.installed_path(PACKAGE_ID, VERSION).exists(),
        "nothing is reclaimed either"
    );
}

/// A caller may report instances it observes, and that report can only make a
/// drain refuse — never let it past its own check.
#[test]
fn a_reported_running_instance_blocks_the_drain_route() {
    let home = DataHome::new("reported-instance");
    let bytes = fixture_bytes(PACKAGE_ID, VERSION, &covering_client_versions());
    let archive = archive_file(&home, "echo.zip", &bytes);
    let archive_text = archive.display().to_string();
    let planned = run(
        &home,
        "package install-plan",
        &[("archive", archive_text.clone())],
    );
    let plan_digest = planned["planDigest"]
        .as_str()
        .expect("plan digest")
        .to_owned();
    let confirmed = run(
        &home,
        "package install-confirm",
        &[("archive", archive_text.clone()), ("plan", plan_digest)],
    );
    let confirmation = confirmed["confirmation"]
        .as_str()
        .expect("confirmation")
        .to_owned();
    is_ok(
        &run(
            &home,
            "package install-apply",
            &[("archive", archive_text), ("confirmation", confirmation)],
        ),
        "install-apply",
    );

    let observed = json!([{
        "instanceId": "instance-observed",
        "packageId": PACKAGE_ID,
        "packageVersion": VERSION,
        "generation": 1,
        "registryEpoch": 3,
        "lifecycle": "active",
        "inFlight": 1,
    }])
    .to_string();
    let refused = run(
        &home,
        "package uninstall-drain",
        &[
            ("instances", observed.clone()),
            ("remaining", "wait".to_owned()),
        ],
    );
    assert_eq!(refused["isError"], true);
    assert_eq!(refused["reasonCode"], "package_uninstall_in_flight");
    assert!(
        !home
            .store_root()
            .join("uninstall")
            .join(format!("{PACKAGE_ID}@{VERSION}.json"))
            .exists(),
        "a refused drain writes no handoff"
    );

    // Cancelling the reported work is the user's own decision, and then the drain
    // proceeds and records that the outcome is Unknown rather than completed.
    let drained = run(
        &home,
        "package uninstall-drain",
        &[("instances", observed), ("remaining", "cancel".to_owned())],
    );
    is_ok(&drained, "uninstall-drain");
    assert_eq!(
        drained["withdrawnInstances"]
            .as_array()
            .expect("withdrawn")
            .len(),
        1
    );
    assert_eq!(drained["drainedInstances"], json!(["instance-observed"]));
    assert_eq!(drained["canceledWork"], 1);
    assert_eq!(drained["unknownWork"], 1);

    let collected = run(&home, "package uninstall-collect", &[]);
    is_ok(&collected, "uninstall-collect");
    assert_eq!(collected["canceledWork"], 1);
    assert_eq!(collected["unknownWork"], 1);
}

#[test]
fn the_package_bridge_family_names_every_route_and_every_refusal() {
    let manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(repository_file("schemas/client_bridge/manifest.json"))
            .expect("manifest"),
    )
    .expect("manifest JSON");
    let families = manifest["families"].as_array().expect("families");
    assert_eq!(families.len(), 7, "the bridge has seven ordered families");
    let package = families
        .iter()
        .find(|family| family["id"] == "package")
        .expect("the package family is registered");
    assert_eq!(package["status"], "active");
    assert_eq!(package["schema"], "schemas/client_bridge/package.json");

    let schema: Value = serde_json::from_str(
        &std::fs::read_to_string(repository_file("schemas/client_bridge/package.json"))
            .expect("schema"),
    )
    .expect("schema JSON");
    assert_eq!(schema["title"], "PackageBridge");

    // The schema's operations and the native routes are one set, both ways.
    let mut operations = schema["operations"]
        .as_array()
        .expect("operations")
        .iter()
        .map(|operation| operation.as_str().expect("operation").to_owned())
        .collect::<Vec<_>>();
    let mut routes = lico::ffi::commands::cli_command_schemas()
        .iter()
        .filter(|command| command.path().first() == Some(&"package"))
        .map(|command| {
            format!(
                "package.{}",
                command.path()[1..].join(".").replace('-', ".")
            )
        })
        .collect::<Vec<_>>();
    operations.sort();
    routes.sort();
    assert_eq!(
        operations, routes,
        "the bridge family and the native routes are exactly one set"
    );

    // Every refusal the family publishes is one this surface can actually report.
    let codes = schema["failureCodes"].as_array().expect("failure codes");
    for code in [
        "package_maintenance_decision_unreadable",
        "package_maintenance_work_in_flight",
        "package_maintenance_admission_closed",
        "package_client_incompatible",
        "package_version_already_installed",
        "package_uninstall_not_drained",
        "package_registration_release_inputs_missing",
    ] {
        assert!(
            codes.iter().any(|candidate| candidate == code),
            "the family publishes {code}"
        );
    }

    // The generated Rust output carries the family's constants and operations.
    let path = "crates/lico/src/ffi/generated/package.rs";
    let source = std::fs::read_to_string(repository_file(path)).expect(path);
    assert!(
        source.contains("PACKAGE_BRIDGE_SCHEMA_VERSION"),
        "{path} carries PACKAGE_BRIDGE_SCHEMA_VERSION"
    );
    assert!(
        source.contains("package.uninstall.collect"),
        "{path} names the collect operation"
    );

    // The generated Rust constants agree with the platform's own bounds.
    assert_eq!(
        lico::ffi::generated::package::PACKAGE_BRIDGE_MAX_REGISTRATIONS,
        32
    );
    assert_eq!(
        lico::ffi::generated::package::PACKAGE_BRIDGE_MAX_INSTANCES,
        64
    );
}
