use super::*;

/// The mount plan the client renders from has a producer on a real action.
///
/// The document is produced by the route the client addresses, over the real
/// store, from the release this host installed, and read back through the
/// publication's own reader at the path the client resolves. Nothing here writes
/// the document first: the plan is the action's output, not the test's input.
#[test]
fn serving_an_installed_release_publishes_the_mount_plan_the_client_reads() {
    let home = DataHome::new("mount-plan-publication");
    // A data package: the release carries typed resources, which is what a
    // published plan is decided from.
    let bytes = data_package_bytes(PACKAGE_ID, VERSION, &covering_client_versions());
    let archive = archive_file(&home, "appearance.zip", &bytes);
    let archive_text = archive.display().to_string();

    // Nothing is published before a package action produces one.
    assert!(
        read_published_mount_plan(&home.path)
            .expect("readable")
            .is_none(),
        "no plan exists before an action publishes one"
    );

    // Install the release through the real routes.
    let planned = run(
        &home,
        "package install-plan",
        &[("archive", archive_text.clone())],
    );
    is_ok(&planned, "install-plan");
    let plan_digest = planned["planDigest"]
        .as_str()
        .expect("plan digest")
        .to_owned();
    let confirmed = run(
        &home,
        "package install-confirm",
        &[("archive", archive_text.clone()), ("plan", plan_digest)],
    );
    is_ok(&confirmed, "install-confirm");
    let confirmation = confirmed["confirmation"]
        .as_str()
        .expect("confirmation")
        .to_owned();
    let applied = run(
        &home,
        "package install-apply",
        &[("archive", archive_text), ("confirmation", confirmation)],
    );
    is_ok(&applied, "install-apply");
    assert!(
        read_published_mount_plan(&home.path)
            .expect("readable")
            .is_none(),
        "installing decides availability, not what this host serves"
    );

    // The real action: serve the installed release.
    let declared = home
        .store()
        .installed_resources(PACKAGE_ID, VERSION)
        .expect("the installed release declares typed resources");
    assert!(
        !declared.is_empty(),
        "the fixture release is a data package with resources"
    );
    let activated = run(&home, "package activate", &[]);
    is_ok(&activated, "activate");
    assert_eq!(activated["packageId"], PACKAGE_ID);
    assert_eq!(
        activated["servedGeneration"], 1,
        "the first committed release of this version is what serves"
    );
    assert_eq!(activated["replacedGeneration"], Value::Null);
    assert_eq!(activated["planPublished"], true);
    assert_eq!(
        activated["publishedResources"],
        json!(declared.len()),
        "the plan is decided from the release's own typed resources"
    );

    // The client's reader: the document at the path the client resolves, in the
    // format the client owns.
    assert_eq!(
        mount_plan_path(&home.path),
        home.path.join("client-state/presentation/mount-plan.json")
    );
    let document = read_published_mount_plan(&home.path)
        .expect("readable")
        .expect("the action published it");
    assert_eq!(document["format"], MOUNT_PLAN_FORMAT);
    assert_eq!(document["version"], 1);
    assert_eq!(document["revision"], activated["planRevision"]);
    assert_eq!(document["hostActions"], json!([]));

    // ...carrying the real facts. Every kind resolves, and with no resource of
    // the release requested yet each one resolves to the client's own declared
    // system fact rather than to a resource nobody asked for.
    let bindings = document["bindings"].as_array().expect("bindings");
    assert_eq!(bindings.len(), ResourceKind::ALL.len());
    for kind in ResourceKind::ALL {
        let binding = bindings
            .iter()
            .find(|binding| binding["kind"] == kind.as_str())
            .unwrap_or_else(|| panic!("{kind:?} is published"));
        assert_eq!(
            binding["system"],
            system_default_name(declared_default(kind)),
            "{kind:?} serves the declared default"
        );
        assert!(binding.get("resourceId").is_none());
    }
    assert_eq!(document["fallbacks"], json!([]));
    assert_eq!(
        document["contributions"],
        json!([]),
        "nothing is contributed while the user has requested no resource"
    );

    // The publication replaces the document in one step, so no temporary file
    // is left where a reader could find it.
    let presentation = home.path.join("client-state/presentation");
    let mut entries: Vec<String> = std::fs::read_dir(&presentation)
        .expect("the client's presentation directory")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec!["mount-plan.json".to_owned()],
        "a publication leaves exactly the document"
    );

    // A document that is not one whole plan is refused rather than half-read: a
    // renderer never acts on a truncated or foreign plan.
    let path = mount_plan_path(&home.path);
    let published = std::fs::read_to_string(&path).expect("the published document");
    std::fs::write(&path, &published[..published.len() / 2]).expect("truncated document");
    let truncated = read_published_mount_plan(&home.path).expect_err("half a plan is refused");
    assert_eq!(truncated.code, "mount_plan_invalid");
    assert_eq!(truncated.stage, "extension/mount-plan");
    std::fs::write(
        &path,
        json!({ "format": "licoup.client.mount-plan.v2", "version": 2 }).to_string(),
    )
    .expect("foreign document");
    assert_eq!(
        read_published_mount_plan(&home.path)
            .expect_err("another format is refused")
            .code,
        "mount_plan_invalid"
    );

    // Serving the release again republishes a whole document, so the host that
    // owns the plan is also the one that repairs it.
    let again = run(&home, "package activate", &[]);
    is_ok(&again, "activate");
    assert_eq!(again["planPublished"], true);
    assert_eq!(
        read_published_mount_plan(&home.path)
            .expect("readable")
            .expect("republished")["format"],
        MOUNT_PLAN_FORMAT
    );
}

/// A request that crosses the bridge decides the plan.
///
/// The client asks for one kind and one namespaced identity; the native package
/// owner serves exactly that resource and publishes a document whose binding is
/// the requested resource and whose contributions are the components of the
/// generation that declares it. Without the request the same document serves the
/// declared default, so the request is what the assertions are about.
#[test]
fn a_requested_resource_becomes_the_binding_the_published_plan_serves() {
    let home = DataHome::new("resource-select");
    let bytes = data_package_bytes(PACKAGE_ID, VERSION, &covering_client_versions());
    let archive = archive_file(&home, "appearance-select.zip", &bytes);
    let archive_text = archive.display().to_string();

    let planned = run(
        &home,
        "package install-plan",
        &[("archive", archive_text.clone())],
    );
    is_ok(&planned, "install-plan");
    let plan_digest = planned["planDigest"]
        .as_str()
        .expect("plan digest")
        .to_owned();
    let confirmed = run(
        &home,
        "package install-confirm",
        &[("archive", archive_text.clone()), ("plan", plan_digest)],
    );
    is_ok(&confirmed, "install-confirm");
    let confirmation = confirmed["confirmation"]
        .as_str()
        .expect("confirmation")
        .to_owned();
    let applied = run(
        &home,
        "package install-apply",
        &[("archive", archive_text), ("confirmation", confirmation)],
    );
    is_ok(&applied, "install-apply");

    let declared = home
        .store()
        .installed_resources(PACKAGE_ID, VERSION)
        .expect("the installed release declares typed resources");
    let theme = declared
        .iter()
        .find(|resource| resource.kind() == ResourceKind::Theme)
        .expect("the release declares a theme")
        .id()
        .to_owned();
    let composition = declared
        .iter()
        .find(|resource| resource.kind() == ResourceKind::Composition)
        .expect("the release declares a composition");
    let mounted_by_id = |document: &Value, id: &str| {
        document["contributions"]
            .as_array()
            .expect("contributions")
            .iter()
            .any(|contribution| contribution["id"] == id)
    };

    // Serving the release without a request: the kind resolves to the client's
    // own declared fact, and the generation contributes nothing.
    let activated = run(&home, "package activate", &[]);
    is_ok(&activated, "activate");
    let unrequested = read_published_mount_plan(&home.path)
        .expect("readable")
        .expect("published");
    let theme_binding = unrequested["bindings"]
        .as_array()
        .expect("bindings")
        .iter()
        .find(|binding| binding["kind"] == "theme")
        .expect("the theme kind is published")
        .clone();
    assert_eq!(theme_binding["system"], "appearance");
    assert!(theme_binding.get("resourceId").is_none());
    assert_eq!(unrequested["contributions"], json!([]));

    // The request crosses the bridge as a kind and a namespaced identity.
    let selected = run(
        &home,
        "package resource-select",
        &[("kind", "theme".to_owned()), ("resource", theme.clone())],
    );
    is_ok(&selected, "resource-select");
    assert_eq!(selected["kind"], "theme");
    assert_eq!(selected["resourceId"], theme.as_str());
    assert_eq!(selected["servedGeneration"], 1);
    assert_eq!(selected["planPublished"], true);

    // The client's reader now sees the requested resource serving, and the
    // generation that declares it contributing.
    let document = read_published_mount_plan(&home.path)
        .expect("readable")
        .expect("republished by the selection");
    let theme_binding = document["bindings"]
        .as_array()
        .expect("bindings")
        .iter()
        .find(|binding| binding["kind"] == "theme")
        .expect("the theme kind is published")
        .clone();
    assert_eq!(theme_binding["resourceId"], theme.as_str());
    assert_eq!(theme_binding["packageId"], PACKAGE_ID);
    assert_eq!(theme_binding["packageGeneration"], 1);
    assert!(theme_binding.get("system").is_none());
    let contributions = document["contributions"].as_array().expect("contributions");
    assert!(
        !contributions.is_empty(),
        "the served generation contributes the components it declares: {document}"
    );
    for component in composition.components() {
        let published = mounted_by_id(&document, &component.component);
        // A component that binds an action no shell registered is refused by
        // the host, and a refused component has no member in the document.
        assert_eq!(
            published,
            component.action_ref.is_none(),
            "{} is published exactly when the host may mount it",
            component.component
        );
    }

    // A kind this client does not serve, an identity that is not namespaced, and
    // a resource the release does not declare are refused with their own codes:
    // none of them is answered with the declared default as though it had served.
    let unknown_kind = run(
        &home,
        "package resource-select",
        &[("kind", "colour".to_owned()), ("resource", theme.clone())],
    );
    assert_eq!(unknown_kind["isError"], true);
    assert_eq!(unknown_kind["reasonCode"], "package_resource_kind_unknown");
    let loose_identity = run(
        &home,
        "package resource-select",
        &[
            ("kind", "theme".to_owned()),
            ("resource", "theme".to_owned()),
        ],
    );
    assert_eq!(
        loose_identity["reasonCode"],
        "package_resource_identity_invalid"
    );
    let undeclared = run(
        &home,
        "package resource-select",
        &[
            ("kind", "theme".to_owned()),
            ("resource", "org.licoland.theme.absent".to_owned()),
        ],
    );
    assert_eq!(undeclared["reasonCode"], "package_resource_not_installed");

    // A refused request changed nothing: the document still serves exactly the
    // resource the accepted request asked for.
    let intact = read_published_mount_plan(&home.path)
        .expect("readable")
        .expect("published");
    assert_eq!(
        intact["bindings"]
            .as_array()
            .expect("bindings")
            .iter()
            .find(|binding| binding["kind"] == "theme")
            .expect("the theme kind is published")["resourceId"],
        theme.as_str()
    );
}

/// A barrier another switch already holds: the guard refuses through the seam,
/// with its own stable code and without opening anything.
#[test]
fn a_closed_barrier_refuses_the_mutating_routes_through_the_guard() {
    let home = DataHome::new("maintenance-closed");
    let bytes = fixture_bytes(PACKAGE_ID, VERSION, &covering_client_versions());
    let archive = archive_file(&home, "echo-closed.zip", &bytes);
    let archive_text = archive.display().to_string();
    lico::domain::work_admission::hold_package_activation_admission(&home.path)
        .expect("the idle host takes the barrier");

    let previewed = run(
        &home,
        "package update-preview",
        &[("archive", archive_text.clone())],
    );
    is_ok(&previewed, "update-preview");
    assert_eq!(previewed["apply"]["available"], false);
    assert_eq!(
        previewed["apply"]["reasonCode"],
        "package_maintenance_admission_closed"
    );
    assert_eq!(previewed["apply"]["guardPresent"], true);

    let updated = run(
        &home,
        "package update-apply",
        &[
            ("archive", archive_text),
            (
                "confirmation",
                "licoup.package-install-confirmation.v1:sha256:any".to_owned(),
            ),
        ],
    );
    assert_eq!(updated["isError"], true);
    assert_eq!(
        updated["reasonCode"],
        "package_maintenance_admission_closed"
    );
    assert_eq!(updated["stage"], "extension/package-maintenance");
    assert_eq!(updated["component"], "extension_packages_maintenance");
    assert_eq!(updated["retryable"], true);
    // The CLI vocabulary has one retry value; the MCP one distinguishes them.
    assert_eq!(updated["recovery"], "retry_or_review_request");

    let activated = run(&home, "package activate", &[]);
    assert_eq!(activated["isError"], true);
    assert_eq!(
        activated["reasonCode"],
        "package_maintenance_admission_closed"
    );

    // A refusal closed nothing: the holding switch still holds the barrier.
    assert!(barrier_record(&home).exists());
    assert_eq!(installed_count(&home), 0);
    lico::domain::work_admission::release_maintenance_admission(&home.path).expect("released");
}
