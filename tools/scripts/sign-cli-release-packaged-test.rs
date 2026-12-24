use super::*;
#[path = "interop-fixture.rs"]
mod fixture;
use std::process::Command;

#[test]
#[ignore = "builds a disposable CLI and signer with generated embedded public keys"]
fn packaged_cli_accepts_produced_manifest_and_rejects_tampering() -> Result<()> {
    let repo = fixture::repo()?;
    let build = repo.join("build");
    fs::create_dir_all(&build)?;
    let tmp = tempfile::tempdir_in(build)?;
    let output = tmp.path().join("export");
    let debug = fixture::build(&repo, tmp.path(), &output, true)?;
    let verifier = output.join(fixture::verifier_name());
    let signers: Value = serde_json::from_slice(&fs::read(output.join(fixture::KEY_FILE))?)?;
    let mut seeds = Vec::new();
    for role in ["offlineRootKeyId", "onlineSigningKeyId"] {
        let id = signers[role].as_str().unwrap();
        let path = tmp.path().join(role);
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(&path)?
            .write_all(&STANDARD.decode(signers["keys"][id]["seedBase64"].as_str().unwrap())?)?;
        seeds.push(path);
    }
    let cli = format!("lico{}", std::env::consts::EXE_SUFFIX);
    let packed = Command::new("node")
        .current_dir(&repo)
        .args(["tools/scripts/package-cli-release.mjs", "--binary"])
        .arg(&verifier)
        .arg("--out-dir")
        .arg(tmp.path().join("assets"))
        .output()?;
    ensure!(packed.status.success(), "fixture packaging failed");
    let package: Value = serde_json::from_slice(&packed.stdout)?;
    let archive = Path::new(package["archivePath"].as_str().unwrap());
    let assets = archive.parent().unwrap();
    let signed = Command::new(
        debug
            .join("examples")
            .join(format!("sign-cli-release{}", std::env::consts::EXE_SUFFIX)),
    )
    .arg(package["cliVersion"].as_str().unwrap())
    .args(["15", "2099-01-01T00:00:00Z"])
    .arg(assets)
    .args(seeds)
    .arg(archive)
    .status()?;
    ensure!(signed.success(), "fixture signing failed");
    let install = tmp.path().join("install");
    fs::create_dir(&install)?;
    tar::Archive::new(flate2::read::GzDecoder::new(fs::File::open(archive)?)).unpack(&install)?;
    let path = assets.join(FILE_NAME);
    let run = || -> Result<(bool, Value)> {
        let home = tempfile::tempdir_in(tmp.path())?;
        let data = tempfile::tempdir_in(home.path())?;
        let out = Command::new(install.join(&cli))
            .current_dir(&install)
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("LICOUP_HOME", data.path())
            .args(["self-update", "--check", "--manifest-path"])
            .arg(&path)
            .arg("--json")
            .output()?;
        Ok((out.status.success(), serde_json::from_slice(&out.stdout)?))
    };
    let (ok, result) = run()?;
    assert!(ok);
    assert_eq!(result["phase"], "upToDate");
    assert_eq!(result["verifiedKeyIds"].as_array().unwrap().len(), 2);
    let mut doc: Value = serde_json::from_slice(&fs::read(&path)?)?;
    doc["sequence"] = 16.into();
    fs::write(path.clone(), serde_json::to_vec(&doc)?)?;
    let (ok, result) = run()?;
    assert!(!ok);
    assert_eq!(result["ok"], false);
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    for track in ["stable", "nightly"] {
        check_desktop_fixture(tmp.path(), &verifier, &signers, track)?;
    }
    Ok(())
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn check_desktop_fixture(root: &Path, verifier: &Path, signers: &Value, track: &str) -> Result<()> {
    let run_root = root.join(track);
    let contents = run_root.join("Fixture.app/Contents");
    fs::create_dir_all(contents.join("MacOS"))?;
    let cli = contents.join("MacOS/lico");
    fs::copy(verifier, &cli)?;
    fs::write(
        contents.join("Info.plist"),
        format!(
            "<plist><dict><key>CFBundleShortVersionString</key><string>1.0.0</string><key>LicoReleaseTrack</key><string>{track}</string></dict></plist>"
        ),
    )?;
    let path = run_root.join("manifest.json");
    let digest = |c: char| format!("sha256:{}", c.to_string().repeat(64));
    let mut doc = json!({
        "schemaVersion": licoup::domain::client_update::CLIENT_UPDATE_MANIFEST_SCHEMA,
        "releaseTrack":track,"releaseTrackPolicy":{"offlineRootKeyId":signers["offlineRootKeyId"],"onlineSigningKeyId":signers["onlineSigningKeyId"]},
        "releases":[{"version":if track=="stable" {"1.1.0"} else {"1.1.0-rc.1"},"minimumSupportedVersion":"1.0.0",
            "classification":"optional","releaseNotesUrl":"https://updates.invalid/notes","migrationNotes":[],"migrationFrontier":{"domains":[]},
            "artifacts":[{"targetId":"macos-arm64","platform":"macos","osFamily":"macos","arch":"arm64",
                "installerStrategy":"app-bundle-replacement","applicationName":"Fixture.app","bundleId":"example.fixture",
                "url":"https://updates.invalid/fixture.zip","fileName":"fixture.zip","size":1,"sha256":digest('a')}]}]});
    let payload = manifest::canonical_unsigned_bytes(&doc);
    let mut signatures = Vec::new();
    for role in ["offlineRootKeyId", "onlineSigningKeyId"] {
        let id = signers[role].as_str().unwrap();
        let bytes = STANDARD.decode(signers["keys"][id]["seedBase64"].as_str().unwrap())?;
        let key = SigningKey::from_bytes(bytes.as_slice().try_into()?);
        assert_eq!(
            STANDARD.encode(key.verifying_key().as_bytes()),
            signers["keys"][id]["publicKey"]
        );
        signatures.push(json!({"algorithm":"Ed25519","keyId":id,"signature":STANDARD.encode(key.sign(&payload).to_bytes())}));
    }
    doc["signatures"] = signatures.into();
    for valid in [true, false] {
        if !valid {
            doc["releases"][0]["artifacts"][0]["sha256"] = digest('b').into();
        }
        fs::write(&path, serde_json::to_vec(&doc)?)?;
        let home = tempfile::tempdir_in(&run_root)?;
        let data = tempfile::tempdir_in(home.path())?;
        let state = tempfile::tempdir_in(home.path())?;
        let out = Command::new(&cli)
            .env("HOME", home.path())
            .env("LICOUP_HOME", data.path())
            .args(["update", "check", "--source", "local", "--manifest-path"])
            .arg(&path)
            .arg("--state-root")
            .arg(state.path())
            .args(["--target-release-track", track, "--json"])
            .output()?;
        assert_eq!(out.status.success(), valid);
        let result: Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(result["ok"], valid);
        if valid {
            assert_eq!(result["updateAvailable"], true);
            assert_eq!(result["runningReleaseTrack"], track);
            assert!(state.path().join("active-artifact-receipt.json").is_file());
        }
    }
    Ok(())
}
