use anyhow::{Context, Result, anyhow, bail};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::OnceLock,
};

fn embedded_track() -> &'static str {
    option_env!("LICO_CLIENT_RELEASE_TRACK").unwrap_or("stable")
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ReleaseTrack {
    Nightly,
    Stable,
}

type Identity = (String, ReleaseTrack);

impl ReleaseTrack {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nightly => "nightly",
            Self::Stable => "stable",
        }
    }

    pub fn running() -> Result<Self> {
        Ok(running_identity()?.1)
    }
}

pub fn running_product_version() -> Result<&'static str> {
    Ok(&running_identity()?.0)
}

fn running_identity() -> Result<&'static Identity> {
    static IDENTITY: OnceLock<Result<Identity>> = OnceLock::new();
    IDENTITY
        .get_or_init(|| {
            if let Some(identity) = packaged_identity(&std::env::current_exe()?)? {
                return Ok(identity);
            }
            identity(
                option_env!("LICO_CLIENT_PRODUCT_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
                option_env!("LICO_CLIENT_RELEASE_TRACK"),
            )
        })
        .as_ref()
        .map_err(|error| anyhow!("{error}"))
}

fn identity(version: &str, track: Option<&str>) -> Result<Identity> {
    let version = Version::parse(version).context("invalid client product version")?;
    let track = match track.unwrap_or(if version.pre.is_empty() {
        embedded_track()
    } else {
        "nightly"
    }) {
        "nightly" => ReleaseTrack::Nightly,
        "stable" => ReleaseTrack::Stable,
        _ => bail!("invalid client release track"),
    };
    Ok((version.to_string(), track))
}

fn read_if_present(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => bail!("client package metadata is unreadable"),
    }
}

fn portable_package_manifests(exe: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    exe.ancestors()
        .skip(1)
        .take(2)
        .map(|root| root.join("package-metadata/licoup/packaging-modules.json"))
}

pub(super) fn desktop_managed_cli(exe: &Path) -> Result<bool> {
    let exe = fs::canonicalize(exe).context("CLI installation unavailable")?;
    if exe.ancestors().any(|p| {
        p.file_name().is_some_and(|s| s == "Contents")
            && p.parent()
                .and_then(Path::extension)
                .is_some_and(|s| s.eq_ignore_ascii_case("app"))
    }) {
        return Ok(true);
    }
    for dir in exe.ancestors().skip(1).take(2) {
        let package = dir.join("package-metadata");
        match fs::symlink_metadata(&package) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            // Even a damaged or partial desktop package is not a standalone installation.
            _ => return Ok(true),
        }
    }
    Ok(false)
}

fn packaged_identity(exe: &Path) -> Result<Option<Identity>> {
    #[cfg(target_os = "macos")]
    {
        let outer = lico_foundation::platform::paths::desktop_bundle_for_cli(exe)
            .map(|bundle| bundle.join("Contents"));
        let own = exe
            .parent()
            .filter(|dir| dir.ends_with("Contents/MacOS"))
            .and_then(Path::parent);
        for contents in outer.as_deref().into_iter().chain(own) {
            let path = contents.join("Info.plist");
            let Some(mut bytes) = read_if_present(&path)? else {
                continue;
            };
            if bytes.starts_with(b"bplist00") {
                let output = std::process::Command::new("/usr/bin/plutil")
                    .args(["-convert", "xml1", "-o", "-", "--"])
                    .arg(path)
                    .output()?;
                anyhow::ensure!(output.status.success(), "invalid binary Info.plist");
                bytes = output.stdout;
            }
            return plist_identity(std::str::from_utf8(&bytes)?).map(Some);
        }
    }
    for manifest in portable_package_manifests(exe) {
        if let Some(bytes) = read_if_present(&manifest)? {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct Metadata {
                product_version: String,
                release_track: Option<String>,
            }
            let metadata: Metadata =
                serde_json::from_slice(&bytes).context("invalid portable client metadata")?;
            return identity(&metadata.product_version, metadata.release_track.as_deref())
                .map(Some);
        }
    }
    Ok(None)
}

// Read only string entries in the root dictionary, not similarly named keys
// inside nested dictionaries or comments. Neither identity field needs XML
// entities; semver and release-track validation use their literal alphabets.
#[cfg(any(target_os = "macos", test))]
fn plist_identity(mut xml: &str) -> Result<Identity> {
    let mut depth = 0usize;
    let mut version = None;
    let mut track = None;
    while let Some((_, tail)) = xml.split_once('<') {
        if let Some(comment) = tail.strip_prefix("!--") {
            xml = comment
                .split_once("-->")
                .context("invalid Info.plist comment")?
                .1;
            continue;
        }
        let (tag, rest) = tail.split_once('>').context("invalid Info.plist tag")?;
        xml = rest;
        match tag.trim() {
            "dict" => depth += 1,
            "/dict" => {
                depth = depth
                    .checked_sub(1)
                    .context("invalid Info.plist dictionary")?
            }
            "key" if depth == 1 => {
                let (key, rest) = xml.split_once("</key>").context("invalid Info.plist key")?;
                xml = rest;
                let field = match key.trim() {
                    "CFBundleShortVersionString" => &mut version,
                    "LicoReleaseTrack" => &mut track,
                    _ => continue,
                };
                let (value, rest) = xml
                    .trim_start()
                    .strip_prefix("<string>")
                    .and_then(|rest| rest.split_once("</string>"))
                    .context("invalid Info.plist identity string")?;
                anyhow::ensure!(
                    field.replace(value.trim()).is_none(),
                    "duplicate Info.plist identity field"
                );
                xml = rest;
            }
            _ => {}
        }
    }
    identity(
        version.context("missing Info.plist product version")?,
        track,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unbundled_identity_uses_package_version_and_release_track() {
        let version =
            option_env!("LICO_CLIENT_PRODUCT_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"));
        assert_eq!(running_product_version().unwrap(), version);
        assert_eq!(
            identity("0.3.4", None).unwrap().1.as_str(),
            embedded_track()
        );
        assert_eq!(
            identity("1.2.3-dev", None).unwrap().1,
            ReleaseTrack::Nightly
        );
    }

    #[test]
    fn reads_top_level_plist_identity() {
        let xml = r#"<?xml version="1.0"?><plist version="1.0"><dict>
          <!-- <key>LicoReleaseTrack</key><string>bad</string> -->
          <key>nested</key><dict><key>CFBundleShortVersionString</key><string>8</string></dict>
          <key>CFBundleShortVersionString</key><string>1.2.3</string>
          <key>LicoReleaseTrack</key><string>stable</string></dict></plist>"#;
        assert_eq!(
            plist_identity(xml).unwrap(),
            ("1.2.3".into(), ReleaseTrack::Stable)
        );
        assert!(plist_identity(&xml.replace("1.2.3", "invalid")).is_err());
        assert!(plist_identity(&xml.replace("stable", "unknown")).is_err());
        assert_eq!(
            plist_identity(
                "<dict><key>CFBundleShortVersionString</key><string>1.2.3-dev</string></dict>"
            )
            .unwrap()
            .1,
            ReleaseTrack::Nightly
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn nested_custody_uses_outer_binary_plist_instead_of_helper_version() {
        for (app_dir, helper_dir, bin_name) in [
            (
                "Lico.app/Contents",
                "Helpers/LicoCustody.app/Contents",
                "lico",
            ),
            (
                "LicoUp.app/Contents",
                "Helpers/LicoUpCustody.app/Contents",
                "licoup",
            ),
        ] {
            let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
            let bundle = root.join(app_dir);
            let helper = bundle.join(helper_dir);
            let exe = helper.join("MacOS").join(bin_name);
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            let xml = r#"<?xml version="1.0"?><plist version="1.0"><dict><key>CFBundleShortVersionString</key><string>2.1.0</string><key>LicoReleaseTrack</key><string>stable</string></dict></plist>"#;
            fs::write(helper.join("Info.plist"), xml.replace("2.1.0", "1.0.0")).unwrap();
            let outer = bundle.join("Info.plist");
            fs::write(&outer, xml).unwrap();
            assert!(
                std::process::Command::new("/usr/bin/plutil")
                    .args(["-convert", "binary1"])
                    .arg(&outer)
                    .status()
                    .unwrap()
                    .success()
            );
            assert_eq!(
                packaged_identity(&exe).unwrap(),
                Some(("2.1.0".into(), ReleaseTrack::Stable))
            );
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn reads_portable_identity_beside_or_above_binary() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let dir = root.join("package-metadata/licoup");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("packaging-modules.json"),
            r#"{"productVersion":"2.3.4","releaseTrack":"stable"}"#,
        )
        .unwrap();
        for exe in ["bin/lico", "lico"] {
            assert_eq!(
                packaged_identity(&root.join(exe)).unwrap(),
                Some(("2.3.4".into(), ReleaseTrack::Stable))
            );
        }
        fs::remove_dir_all(root).unwrap();
    }
}
