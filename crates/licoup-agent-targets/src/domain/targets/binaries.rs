use super::catalog::TargetDef;
use super::scan_paths::{self, HostRoots, probe_is_file};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The bounded budget for one `--version` probe of a discovered runtime.
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_millis(4000);
const VERSION_PROBE_MAX_OUTPUT: usize = 64 * 1024;

pub(super) const BINARY_SOURCE_APPLICATION_STORE: &str = "application-store";
pub(super) const BINARY_SOURCE_PACKAGE_MANAGER: &str = "package-manager";
pub(super) const BINARY_SOURCE_EXECUTABLE_PATH: &str = "executable-path";

pub fn find_binary(names: &[&str]) -> Option<PathBuf> {
    find_binary_with_path_dirs(
        names,
        &crate::platform::user_shell_environment::search_path_dirs(),
    )
}

/// The user shell PATH (with the process PATH fallback) is the default
/// command authority (ADR 0007): a CLI the user can run from their terminal
/// is found even when the LicoUp process PATH lacks it. The scan manifest
/// dirs stay supplementary and are searched after the PATH dirs.
fn find_binary_with_path_dirs(names: &[&str], path_dirs: &[PathBuf]) -> Option<PathBuf> {
    if let Some(found) = find_binary_in_dirs(names, path_dirs) {
        return Some(found);
    }
    find_binary_in_dirs(names, &binary_search_dirs())
}

pub(super) fn find_target_binary(def: &TargetDef, params: &Value) -> Option<PathBuf> {
    let _ = params;
    if def.id == "command-code" {
        return find_command_code_binary();
    }
    if def.id == "codex" {
        return find_codex_binary_with_source().map(|(path, _)| path);
    }
    if def.id == "factory" {
        return find_factory_binary_with_source().map(|(path, _)| path);
    }
    find_binary(def.binary_names)
}

fn find_command_code_binary() -> Option<PathBuf> {
    let path_dirs = crate::platform::user_shell_environment::search_path_dirs();
    find_command_code_binary_in_dirs(&path_dirs)
        .or_else(|| find_command_code_binary_in_dirs(&binary_search_dirs()))
}

fn find_command_code_binary_in_dirs(dirs: &[PathBuf]) -> Option<PathBuf> {
    find_binary_in_dirs(&["command-code", "cmdc"], dirs).or_else(|| {
        find_binary_in_dirs(&["cmd"], dirs).filter(|path| !is_system_command_shell(path))
    })
}

fn is_system_command_shell(path: &Path) -> bool {
    let display = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    let file_name = display.rsplit('/').next().unwrap_or(display.as_str());
    if file_name != "cmd" && file_name != "cmd.exe" {
        return false;
    }
    display.contains("/system32/")
        || display.contains("/syswow64/")
        || display.contains("/windows/")
        || display.contains("/sbin/")
        || matches!(display.as_str(), "/bin/cmd" | "/usr/bin/cmd" | "/sbin/cmd")
}

pub(super) fn find_target_binary_with_source(
    def: &TargetDef,
    params: &Value,
) -> Option<(PathBuf, &'static str)> {
    if def.id == "codex" {
        return find_codex_binary_with_source();
    }
    if def.id == "factory" {
        return find_factory_binary_with_source();
    }
    if let Some(path) = find_target_binary(def, params) {
        let source = classify_binary_source(&path);
        return Some((path, source));
    }
    find_extension_bundled_binary(def).map(|path| {
        let source = classify_binary_source(&path);
        (path, source)
    })
}

/// The target's declared runtime install sources in priority order, with
/// each launchable's version probed when `probe_versions` asks for it (a
/// bounded, tool-free `--version` invocation per source — the caller's
/// explicit opt-in; the read-only readiness projection passes `false`).
/// Agents without declared channels return an empty vector and keep their
/// single-runtime resolution.
pub(super) fn find_target_sources(
    def: &TargetDef,
    probe_versions: bool,
) -> Vec<super::catalog::RuntimeSourceEntry> {
    scan_paths::agent_runtime_sources(def.id)
        .into_iter()
        .map(|source| {
            let executable = source
                .executables
                .first()
                .map(|path| super::support::display_path(path.clone()));
            let version = if probe_versions {
                executable.as_deref().and_then(|path| {
                    probe_runtime_version(Path::new(path)).or_else(|| {
                        // A wrapper launcher reports its target's version;
                        // try the next attributed path before giving up.
                        source
                            .executables
                            .get(1)
                            .and_then(|alternate| probe_runtime_version(alternate))
                    })
                })
            } else {
                None
            };
            super::catalog::RuntimeSourceEntry {
                source_id: source.source_id,
                kind: source.kind,
                label: source.label,
                version,
                executable,
            }
        })
        .collect()
}

/// One bounded `--version` probe of a discovered runtime. The scan admitted
/// the path already; the probe stays tool-free and never resumes a session.
fn probe_runtime_version(executable: &Path) -> Option<String> {
    let mut command = std::process::Command::new(executable);
    command.arg("--version");
    let output =
        licoup_foundation::platform::process_supervisor::run_bounded_untrusted_agent_output(
            &mut command,
            VERSION_PROBE_TIMEOUT,
            VERSION_PROBE_MAX_OUTPUT,
        )
        .ok()?;
    if output.timed_out || !output.status.is_some_and(|status| status.success()) {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).to_string();
    let first_line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    // CLIs spell their banner differently (`1.36.1`, `codex-cli 0.179.0`):
    // the version-like trailing token is the stable display form.
    let version = first_line
        .rsplit(char::is_whitespace)
        .next()
        .unwrap_or(first_line);
    (!version.is_empty() && version.len() <= 64).then(|| version.to_string())
}

/// The manual entry's own version probe: the user picked the executable, so
/// the scan states what it runs.
pub(super) fn probe_manual_source_version(executable: &Path) -> Option<String> {
    probe_runtime_version(executable)
}

/// Prefer the Factory desktop bundle's `droid`; a standalone install (for
/// example `~/.local/bin/droid`) can lag releases behind the packaged binary.
/// The standalone search stays the fallback so Factory.app is never required.
fn find_factory_binary_with_source() -> Option<(PathBuf, &'static str)> {
    let roots = HostRoots::from_environment();
    let os = std::env::consts::OS;
    let bundled_dirs = scan_paths::agent_binary_dirs("factory", os, &roots);
    find_factory_binary_with_source_from_dirs(&bundled_dirs, || find_binary(&["droid", "factory"]))
}

fn find_factory_binary_with_source_from_dirs(
    bundled_dirs: &[PathBuf],
    standalone: impl FnOnce() -> Option<PathBuf>,
) -> Option<(PathBuf, &'static str)> {
    let candidate = bundled_dirs
        .iter()
        .find_map(|dir| find_binary_in_dirs(&["droid"], std::slice::from_ref(dir)))
        .or_else(standalone)?;
    let source = classify_binary_source(&candidate);
    Some((candidate, source))
}

/// Prefer the official desktop package entrypoint; standalone Codex CLIs stay
/// available when no packaged runtime is installed.
fn find_codex_binary_with_source() -> Option<(PathBuf, &'static str)> {
    let roots = HostRoots::from_environment();
    let os = std::env::consts::OS;
    let bundled_dirs = scan_paths::agent_binary_dirs("codex", os, &roots);
    find_codex_binary_with_source_from_dirs(
        &bundled_dirs,
        crate::platform::user_shell_environment::search_path_dirs,
        || scan_paths::binary_dirs(os, &roots),
    )
}

fn find_codex_binary_with_source_from_dirs(
    bundled_dirs: &[PathBuf],
    path_dirs: impl FnOnce() -> Vec<PathBuf>,
    fallback_dirs: impl FnOnce() -> Vec<PathBuf>,
) -> Option<(PathBuf, &'static str)> {
    let candidate = bundled_dirs
        .iter()
        .find_map(|dir| {
            let path = find_binary_in_dirs(&["codex"], std::slice::from_ref(dir))?;
            (!dir.ends_with("CodexCLI.app/Contents/MacOS") || executable_file(&path))
                .then_some(path)
        })
        .or_else(|| find_binary_in_dirs(&["codex"], &path_dirs()))
        .or_else(|| find_binary_in_dirs(&["codex"], &fallback_dirs()))?;
    let source = classify_binary_source(&candidate);
    Some((candidate, source))
}

fn executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    path.is_file()
}

/// Keep explicit standalone installations intact. Only the official bundle
/// launcher or an entrypoint delegating to it is interchangeable with its native child.
#[cfg(target_os = "macos")]
pub fn native_codex_executable(path: &Path) -> Option<PathBuf> {
    let dirs = scan_paths::agent_binary_dirs("codex", "macos", &HostRoots::from_environment());
    native_codex_from_dirs(path, &dirs)
}

#[cfg(any(target_os = "macos", all(test, unix)))]
fn native_codex_from_dirs(path: &Path, dirs: &[PathBuf]) -> Option<PathBuf> {
    let resolved = path.canonicalize().ok()?;
    let script = if resolved.metadata().ok()?.len() <= 16 * 1024 {
        fs::read_to_string(&resolved)
            .ok()
            .filter(|s| s.starts_with("#!"))
    } else {
        None
    };
    for dir in dirs.iter().filter(|dir| dir.ends_with("codex-cli/bin")) {
        let entry = dir.join("codex");
        if resolved != entry
            && !script
                .as_deref()
                .is_some_and(|s| s.contains(entry.to_string_lossy().as_ref()))
        {
            continue;
        }
        let native = dir.parent()?.join("CodexCLI.app/Contents/MacOS/codex");
        if executable_file(&native) && native.canonicalize().ok()? == native {
            return Some(native);
        }
    }
    None
}

/// Some targets ship their official executable inside a product package
/// instead of a PATH-visible install. Kilo Code bundles `bin/kilo` (or
/// `bin/kilo.exe` on Windows) inside the VS Code extension directory, and
/// that binary speaks the same `kilo serve` contract as the standalone CLI,
/// so an extension-only install is a full runtime source.
pub(super) fn find_extension_bundled_binary(def: &TargetDef) -> Option<PathBuf> {
    match def.id {
        "kilo-code" => find_kilo_code_extension_cli(&scan_paths::extension_roots(
            "kilo-code",
            std::env::consts::OS,
            &HostRoots::from_environment(),
        )),
        _ => None,
    }
}

/// Desktop application presence for agents whose desktop product is a
/// verified macOS bundle. Agents without a mapped desktop product never
/// report detection.
pub(super) fn desktop_app_executable(agent_id: &str) -> Option<PathBuf> {
    scan_paths::app_executables(
        agent_id,
        std::env::consts::OS,
        &HostRoots::from_environment(),
    )
    .into_iter()
    .find(|path| probe_is_file(path))
}

pub(super) fn find_kilo_code_extension_cli(roots: &[PathBuf]) -> Option<PathBuf> {
    let mut best: Option<(Vec<u64>, usize, PathBuf)> = None;
    for (root_index, root) in roots.iter().enumerate() {
        if !automatic_path_is_dir(root) {
            continue;
        }
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.filter_map(|entry| entry.ok()) {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name != "kilocode.kilo-code" && !name.starts_with("kilocode.kilo-code-") {
                continue;
            }
            let Some(binary) = kilo_code_bundled_binary(&entry.path()) else {
                continue;
            };
            let rank = kilo_extension_version_rank(&name);
            let replace = match &best {
                None => true,
                Some((best_rank, best_root, _)) => {
                    rank > *best_rank || (rank == *best_rank && root_index < *best_root)
                }
            };
            if replace {
                best = Some((rank, root_index, binary));
            }
        }
    }
    best.map(|(_, _, path)| path)
}

fn kilo_code_bundled_binary(extension_dir: &Path) -> Option<PathBuf> {
    kilo_bundled_binary_names()
        .into_iter()
        .map(|name| extension_dir.join("bin").join(name))
        .find(|candidate| automatic_path_is_file(candidate))
}

#[cfg(not(target_os = "windows"))]
fn kilo_bundled_binary_names() -> [&'static str; 1] {
    ["kilo"]
}

#[cfg(target_os = "windows")]
fn kilo_bundled_binary_names() -> [&'static str; 2] {
    ["kilo.exe", "kilo"]
}

fn kilo_extension_version_rank(extension_dir_name: &str) -> Vec<u64> {
    extension_dir_name
        .strip_prefix("kilocode.kilo-code-")
        .unwrap_or("")
        .split('-')
        .next()
        .unwrap_or("")
        .split('.')
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect()
}

/// Executable resolution inside caller-supplied dirs runs the shared
/// allowlisted engine: denied locations are skipped and a symlink chain
/// escaping into one is never stated.
pub(super) fn find_binary_in_dirs(names: &[&str], dirs: &[PathBuf]) -> Option<PathBuf> {
    scan_paths::scan_manifest().find_binary_in_dirs(names, dirs)
}

fn automatic_path_is_file(path: &Path) -> bool {
    scan_paths::scan_manifest().automatic_path_is_file(path)
}

fn automatic_path_is_dir(path: &Path) -> bool {
    scan_paths::scan_manifest().automatic_path_is_dir(path)
}

fn binary_search_dirs() -> Vec<PathBuf> {
    scan_paths::binary_dirs(std::env::consts::OS, &HostRoots::from_environment())
}

fn classify_binary_source(path: &Path) -> &'static str {
    let normalized = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    if normalized.contains("/applications/") || normalized.contains("/windowsapps/") {
        return BINARY_SOURCE_APPLICATION_STORE;
    }
    // Editor extension directories are installed from the editor's extension
    // marketplace, which is an application store for discovery purposes.
    if [
        "/.vscode/extensions/",
        "/.vscode-insiders/extensions/",
        "/.vscodium/extensions/",
    ]
    .iter()
    .any(|marker| normalized.contains(marker))
    {
        return BINARY_SOURCE_APPLICATION_STORE;
    }
    if [
        "/homebrew/",
        "/winget/",
        "/chocolatey/",
        "/scoop/",
        "/npm/",
        "/pnpm/",
        "/.cargo/",
        "/.bun/",
        "/snap/",
        "/flatpak/",
    ]
    .iter()
    .any(|marker| normalized.contains(marker))
    {
        return BINARY_SOURCE_PACKAGE_MANAGER;
    }
    BINARY_SOURCE_EXECUTABLE_PATH
}

#[cfg(test)]
pub(super) fn find_macos_app_executable(
    app_bundle: &str,
    executable: &str,
    roots: &[PathBuf],
) -> Option<PathBuf> {
    let home = licoup_foundation::platform::paths::user_home_from_env();
    roots
        .iter()
        .map(|root| {
            root.join(app_bundle)
                .join("Contents")
                .join("MacOS")
                .join(executable)
        })
        .find(|candidate| !scan_paths::denied(candidate, home.as_deref()) && candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn posix_path(components: &[&str]) -> PathBuf {
        components.iter().fold(
            PathBuf::from(char::from(47).to_string()),
            |path, component| path.join(component),
        )
    }

    #[test]
    fn command_code_never_binds_the_system_command_shell() {
        let windows_cmd = ["C:", "Windows", "System32", "cmd.exe"]
            .iter()
            .collect::<PathBuf>();
        assert!(is_system_command_shell(&windows_cmd));
        assert!(is_system_command_shell(Path::new("/usr/bin/cmd")));
        assert!(!is_system_command_shell(Path::new(
            "/opt/homebrew/bin/command-code"
        )));
        assert!(!is_system_command_shell(&posix_path(&[
            "opt", "local", "bin", "cmd"
        ])));
    }

    #[test]
    fn platform_sources_cover_application_stores_and_package_managers() {
        let roots = HostRoots {
            home: Some(posix_path(&["profile"])),
            appdata: Some(posix_path(&["app-data"])),
            local_appdata: Some(posix_path(&["local-app-data"])),
            xdg_config: Some(posix_path(&["profile", ".config"])),
            xdg_data: Some(posix_path(&["profile", ".local", "share"])),
            program_data: Some(posix_path(&["program-data"])),
            program_files: Some(posix_path(&["program-files"])),
            program_files_x86: None,
            portable: None,
        };
        let windows = scan_paths::binary_dirs("windows", &roots);
        assert!(windows.contains(&posix_path(&["local-app-data", "Microsoft", "WindowsApps"])));
        assert!(windows.contains(&posix_path(&[
            "local-app-data",
            "Microsoft",
            "WinGet",
            "Links"
        ])));
        assert!(windows.contains(&posix_path(&["profile", "scoop", "shims"])));
        assert!(windows.contains(&posix_path(&["program-data", "chocolatey", "bin"])));

        let macos = scan_paths::binary_dirs("macos", &roots);
        assert!(macos.contains(&posix_path(&["opt", "homebrew", "bin"])));
        assert!(
            macos
                .iter()
                .any(|path| path.to_string_lossy().contains("Visual Studio Code.app"))
        );

        let linux = scan_paths::binary_dirs("linux", &roots);
        assert!(linux.contains(&posix_path(&["snap", "bin"])));
        assert!(linux.contains(&posix_path(&["var", "lib", "flatpak", "exports", "bin"])));
    }

    #[test]
    fn macos_automatic_search_skips_protected_and_network_locations() {
        let home = posix_path(&["profile"]);
        for protected in [
            posix_path(&["profile", "Downloads", "bin"]),
            posix_path(&["profile", "Desktop", "tools"]),
            posix_path(&["profile", "Documents", "scripts"]),
            posix_path(&["Volumes", "team-share", "bin"]),
        ] {
            assert!(scan_paths::denied(&protected, Some(&home)));
        }
    }

    #[test]
    fn macos_automatic_search_keeps_system_and_hidden_package_locations() {
        let roots = HostRoots {
            home: Some(posix_path(&["profile"])),
            appdata: None,
            local_appdata: None,
            xdg_config: Some(posix_path(&["profile", ".config"])),
            xdg_data: Some(posix_path(&["profile", ".local", "share"])),
            program_data: None,
            program_files: None,
            program_files_x86: None,
            portable: None,
        };
        let dirs = scan_paths::binary_dirs("macos", &roots);
        for allowed in [
            posix_path(&["usr", "local", "bin"]),
            posix_path(&["opt", "homebrew", "bin"]),
            posix_path(&[
                "Applications",
                "Visual Studio Code.app",
                "Contents",
                "Resources",
                "app",
                "bin",
            ]),
            posix_path(&["profile", ".local", "bin"]),
            posix_path(&["profile", ".nvm", "current", "bin"]),
            posix_path(&["profile", ".local", "share", "mise", "shims"]),
            posix_path(&["profile", "Library", "pnpm"]),
        ] {
            assert!(dirs.contains(&allowed), "missing {allowed:?}");
        }
    }

    #[test]
    fn discovered_binary_source_is_minimal_and_stable() {
        assert_eq!(
            classify_binary_source(&posix_path(&[
                "Applications",
                "Visual Studio Code.app",
                "Contents",
                "Resources",
                "app",
                "bin",
                "code",
            ])),
            BINARY_SOURCE_APPLICATION_STORE
        );
        assert_eq!(
            classify_binary_source(&posix_path(&["profile", "scoop", "shims", "codex.exe"])),
            BINARY_SOURCE_PACKAGE_MANAGER
        );
        assert_eq!(
            classify_binary_source(&posix_path(&["custom", "bin", "codex"])),
            BINARY_SOURCE_EXECUTABLE_PATH
        );
    }

    #[cfg(unix)]
    #[test]
    fn codex_symlink_and_shell_entry_resolve_to_executable_native_bundle_only() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = unique_temp_dir("codex-native").canonicalize().unwrap();
        let launcher = root.join("codex-cli/bin");
        let native = root.join("codex-cli/CodexCLI.app/Contents/MacOS/codex");
        fs::create_dir_all(native.parent().unwrap()).unwrap();
        fs::create_dir_all(&launcher).unwrap();
        fs::write(launcher.join("codex"), []).unwrap();
        fs::write(&native, []).unwrap();
        let link = root.join("codex");
        symlink(launcher.join("codex"), &link).unwrap();
        let dirs = std::slice::from_ref(&launcher);
        assert!(native_codex_from_dirs(&link, dirs).is_none());
        fs::set_permissions(&native, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(native_codex_from_dirs(&link, dirs), Some(native.clone()));
        let script = root.join("wrapper");
        fs::write(
            &script,
            format!("#!/bin/sh\nexec \"{}/codex\" \"$@\"", launcher.display()),
        )
        .unwrap();
        assert_eq!(native_codex_from_dirs(&script, dirs), Some(native));
        fs::write(&script, "#!/bin/sh\nexec other").unwrap();
        assert!(native_codex_from_dirs(&script, dirs).is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn codex_bundle_precedes_shell_path_and_cli_path_remains_a_fallback() {
        let dir = unique_temp_dir("codex-bundle-precedence");
        let path_dir = dir.join("shell-bin");
        let bundled_dir = dir.join("Applications/ChatGPT.app/Contents/Resources/codex-cli/bin");
        fs::create_dir_all(&path_dir).unwrap();
        fs::create_dir_all(&bundled_dir).unwrap();

        let independent_cli = path_dir.join("codex");
        fs::write(&independent_cli, []).unwrap();
        let bundled_cli = bundled_dir.join("codex");
        fs::write(&bundled_cli, []).unwrap();

        let found = find_codex_binary_with_source_from_dirs(
            std::slice::from_ref(&bundled_dir),
            || panic!("bundle hit must not read shell PATH"),
            || panic!("bundle hit must not enumerate fallback paths"),
        )
        .unwrap();
        assert_eq!(found.0, bundled_cli);
        assert_eq!(found.1, BINARY_SOURCE_APPLICATION_STORE);

        fs::remove_file(&bundled_cli).unwrap();
        let found = find_codex_binary_with_source_from_dirs(
            &[],
            || vec![path_dir.clone()],
            || panic!("PATH hit must not enumerate fallback paths"),
        )
        .unwrap();
        assert_eq!(found.0, independent_cli);
        assert_eq!(found.1, BINARY_SOURCE_EXECUTABLE_PATH);

        let manifest_dir = dir.join("manifest-bin");
        fs::create_dir_all(&manifest_dir).unwrap();
        let manifest_cli = manifest_dir.join("codex");
        fs::write(&manifest_cli, []).unwrap();
        let found =
            find_codex_binary_with_source_from_dirs(&[], Vec::new, || vec![manifest_dir.clone()])
                .unwrap();
        assert_eq!(found.0, manifest_cli);
        assert_eq!(found.1, BINARY_SOURCE_EXECUTABLE_PATH);

        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn factory_bundle_precedes_standalone_droid_on_path() {
        let dir = unique_temp_dir("factory-bundle-precedence");
        let path_dir = dir.join("shell-bin");
        let bundled_dir = dir.join("Applications/Factory.app/Contents/Resources/bin");
        fs::create_dir_all(&path_dir).unwrap();
        fs::create_dir_all(&bundled_dir).unwrap();

        let standalone = path_dir.join("droid");
        fs::write(&standalone, []).unwrap();
        let bundled = bundled_dir.join("droid");
        fs::write(&bundled, []).unwrap();

        let found =
            find_factory_binary_with_source_from_dirs(std::slice::from_ref(&bundled_dir), || {
                panic!("bundle hit must not read the standalone search")
            })
            .unwrap();
        assert_eq!(found.0, bundled);
        assert_eq!(found.1, BINARY_SOURCE_APPLICATION_STORE);

        fs::remove_file(&bundled).unwrap();
        let found =
            find_factory_binary_with_source_from_dirs(&[], || Some(standalone.clone())).unwrap();
        assert_eq!(found.0, standalone);
        assert_eq!(found.1, BINARY_SOURCE_EXECUTABLE_PATH);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn editor_extension_bundled_binary_is_an_application_store_source() {
        for root in [".vscode", ".vscode-insiders", ".vscodium"] {
            let bundled = posix_path(&[
                "profile",
                root,
                "extensions",
                "kilocode.kilo-code-7.4.15",
                "bin",
                "kilo",
            ]);
            assert_eq!(
                classify_binary_source(&bundled),
                BINARY_SOURCE_APPLICATION_STORE
            );
        }
    }

    #[test]
    fn kilo_extension_version_rank_orders_semver_like_names() {
        let newer = kilo_extension_version_rank("kilocode.kilo-code-7.4.15-darwin-arm64");
        let older = kilo_extension_version_rank("kilocode.kilo-code-7.4.2-darwin-arm64");
        let unversioned = kilo_extension_version_rank("kilocode.kilo-code");
        assert!(newer > older);
        assert!(older > unversioned);
        assert_eq!(
            kilo_extension_version_rank("kilocode.kilo-code-7.10.0"),
            kilo_extension_version_rank("kilocode.kilo-code-7.10.0-darwin-arm64")
        );
    }

    #[test]
    fn kilo_code_extension_cli_prefers_newest_version_with_bundled_binary() {
        let dir = unique_temp_dir("kilo-extension-cli");
        let stable_root = dir.join(".vscode").join("extensions");
        let insiders_root = dir.join(".vscode-insiders").join("extensions");
        // Newest install lacks the bundled binary and must be skipped.
        fs::create_dir_all(stable_root.join("kilocode.kilo-code-9.0.0")).unwrap();
        let bundled = stable_root
            .join("kilocode.kilo-code-7.4.15-darwin-arm64")
            .join("bin")
            .join(kilo_bundled_binary_names()[0]);
        fs::create_dir_all(bundled.parent().unwrap()).unwrap();
        fs::write(&bundled, "kilo").unwrap();
        let older = insiders_root
            .join("kilocode.kilo-code-6.0.0")
            .join("bin")
            .join(kilo_bundled_binary_names()[0]);
        fs::create_dir_all(older.parent().unwrap()).unwrap();
        fs::write(&older, "kilo").unwrap();
        // Unrelated extensions must be ignored.
        fs::create_dir_all(stable_root.join("kilocode.other-1.0.0").join("bin")).unwrap();

        let found = find_kilo_code_extension_cli(&[stable_root, insiders_root]).unwrap();

        assert_eq!(found, bundled);
    }

    #[test]
    fn kilo_code_extension_cli_prefers_earlier_root_on_version_tie() {
        let dir = unique_temp_dir("kilo-extension-cli-tie");
        let stable_root = dir.join(".vscode").join("extensions");
        let insiders_root = dir.join(".vscode-insiders").join("extensions");
        for root in [&stable_root, &insiders_root] {
            let binary = root
                .join("kilocode.kilo-code-7.4.15")
                .join("bin")
                .join(kilo_bundled_binary_names()[0]);
            fs::create_dir_all(binary.parent().unwrap()).unwrap();
            fs::write(binary, "kilo").unwrap();
        }

        let found = find_kilo_code_extension_cli(&[stable_root.clone(), insiders_root]).unwrap();

        assert!(found.starts_with(&stable_root));
    }

    #[test]
    fn kilo_code_extension_cli_returns_none_without_bundled_binary() {
        let dir = unique_temp_dir("kilo-extension-cli-empty");
        let root = dir.join(".vscode").join("extensions");
        fs::create_dir_all(root.join("kilocode.kilo-code-7.4.15")).unwrap();
        fs::create_dir_all(dir.join("empty-root")).unwrap();

        assert!(find_kilo_code_extension_cli(&[root, dir.join("empty-root")]).is_none());
        assert!(find_kilo_code_extension_cli(&[dir.join("missing-root")]).is_none());
    }

    #[test]
    fn macos_app_executable_resolves_any_verified_bundle() {
        let dir = unique_temp_dir("macos-app-executable");
        let root = dir.join("Applications");
        let executable = root
            .join("ChatGPT.app")
            .join("Contents")
            .join("MacOS")
            .join("ChatGPT");
        fs::create_dir_all(executable.parent().unwrap()).unwrap();
        fs::write(&executable, "chatgpt").unwrap();

        assert_eq!(
            find_macos_app_executable("ChatGPT.app", "ChatGPT", std::slice::from_ref(&root)),
            Some(executable)
        );
        assert!(
            find_macos_app_executable(
                "Antigravity.app",
                "Antigravity",
                std::slice::from_ref(&root),
            )
            .is_none()
        );
        assert!(find_macos_app_executable("ChatGPT.app", "Other", &[root]).is_none());
    }

    #[test]
    fn desktop_app_executable_maps_only_verified_agent_products() {
        // Unmapped agents never report desktop detection.
        for agent in ["claude-code", "opencode", "kimi-code", "pi"] {
            assert!(desktop_app_executable(agent).is_none());
        }
        // Mapped agents read only the verified macOS roots; on non-macOS
        // platforms no roots exist and detection is always empty.
        if std::env::consts::OS != "macos" {
            for agent in ["codex", "antigravity"] {
                assert!(desktop_app_executable(agent).is_none());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn shell_path_dirs_are_searched_before_manifest_dirs() {
        let shell_dir = unique_temp_dir("shell-path-first");
        let manifest_dir = unique_temp_dir("manifest-path-second");
        let shell_binary = shell_dir.join("fixture-agent-cli");
        fs::write(&shell_binary, []).unwrap();

        // A CLI present only on the user shell PATH is found, and it outranks
        // the same name in the supplementary manifest dirs.
        let found =
            find_binary_with_path_dirs(&["fixture-agent-cli"], std::slice::from_ref(&shell_dir));
        assert_eq!(found.as_deref(), Some(shell_binary.as_path()));

        let manifest_binary = manifest_dir.join("fixture-agent-cli");
        fs::write(&manifest_binary, []).unwrap();
        let found = find_binary_in_dirs(
            &["fixture-agent-cli"],
            &[shell_dir.clone(), manifest_dir.clone()],
        );
        assert_eq!(found.as_deref(), Some(shell_binary.as_path()));
        let found =
            find_binary_in_dirs(&["fixture-agent-cli"], std::slice::from_ref(&manifest_dir));
        assert_eq!(found.as_deref(), Some(manifest_binary.as_path()));
    }

    fn unique_temp_dir(name: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "lico-targets-{}-{}-{}",
            name,
            stamp.as_secs(),
            stamp.subsec_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}
