//! Immutable process options shared by CLI dispatch and service worker threads.

use anyhow::{Result, anyhow, ensure};
use std::{path::PathBuf, sync::OnceLock};

#[derive(Default)]
pub struct LaunchOptions {
    pub data_home: Option<PathBuf>,
    pub owner_pid: Option<u32>,
    pub approved_digest: Option<String>,
    pub cli_path: Option<PathBuf>,
}

static LAUNCH: OnceLock<LaunchOptions> = OnceLock::new();

pub const SYSTEM_KEYS: &[&str] = &[
    "HOME",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "PATH",
    "PATHEXT",
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "TMPDIR",
    "TMP",
    "TEMP",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "SHELL",
    "USER",
    "LOGNAME",
];

/// Keep the same locator and lease directory without forwarding launch overrides.
pub fn configure_child(command: &mut std::process::Command) {
    command.env_clear();
    for key in SYSTEM_KEYS {
        if let Some(value) = std::env::var_os(key).filter(|s| !s.is_empty()) {
            command.env(key, value);
        }
    }
}

pub fn options() -> &'static LaunchOptions {
    static DEFAULTS: OnceLock<LaunchOptions> = OnceLock::new();
    LAUNCH
        .get()
        .unwrap_or_else(|| DEFAULTS.get_or_init(Default::default))
}

pub fn initialize(args: Vec<String>) -> Result<Vec<String>> {
    let (options, args) = parse(args)?;
    LAUNCH
        .set(options)
        .map_err(|_| anyhow!("launch options already initialized"))?;
    Ok(args)
}

fn parse(args: Vec<String>) -> Result<(LaunchOptions, Vec<String>)> {
    let mut launch = LaunchOptions::default();
    let mut command = Vec::with_capacity(args.len());
    let mut args = args.into_iter();
    while let Some(flag) = args.next() {
        if flag == "--" {
            command.push(flag);
            command.extend(args);
            break;
        }
        if !matches!(
            flag.as_str(),
            "--data-home" | "--owner-pid" | "--approved-digest" | "--cli-path"
        ) {
            command.push(flag);
            continue;
        }
        let value = args
            .next()
            .filter(|s| !s.trim().is_empty() && !s.starts_with("--"))
            .ok_or_else(|| anyhow!("missing value for {flag}"))?;
        let duplicate = match flag.as_str() {
            "--data-home" => launch
                .data_home
                .replace(super::paths::launch_data_home(value)?)
                .is_some(),
            "--cli-path" => {
                let path = std::path::absolute(value)?;
                ensure!(path.is_file(), "invalid --cli-path");
                launch.cli_path.replace(path).is_some()
            }
            "--owner-pid" => {
                let pid = value
                    .parse::<u32>()
                    .ok()
                    .filter(|n| {
                        (2..i32::MAX as u32).contains(n)
                            && value.bytes().all(|b| b.is_ascii_digit())
                    })
                    .ok_or_else(|| anyhow!("invalid --owner-pid"))?;
                launch.owner_pid.replace(pid).is_some()
            }
            "--approved-digest" => {
                let hex = value.strip_prefix("sha256:").unwrap_or(&value);
                ensure!(
                    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
                    "invalid --approved-digest"
                );
                launch
                    .approved_digest
                    .replace(format!("sha256:{}", hex.to_ascii_lowercase()))
                    .is_some()
            }
            _ => unreachable!(),
        };
        ensure!(!duplicate, "duplicate {flag}");
    }
    Ok((launch, command))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_options_are_removed_before_domain_dispatch() {
        let digest = "A1".repeat(32);
        let (launch, args) = parse(
            [
                "--data-home",
                "synthetic/../data",
                "conversation",
                "serve",
                "--stdio",
                "--owner-pid",
                "42",
                "--approved-digest",
                &digest,
            ]
            .map(String::from)
            .into(),
        )
        .unwrap();
        assert_eq!(args, ["conversation", "serve", "--stdio"]);
        assert_eq!(launch.owner_pid, Some(42));
        assert_eq!(
            launch.data_home.unwrap(),
            std::env::current_dir().unwrap().join("data")
        );
        assert_eq!(
            launch.approved_digest.unwrap(),
            format!("sha256:{}", digest.to_ascii_lowercase())
        );
    }

    #[test]
    fn malformed_or_ambiguous_launch_fails_before_dispatch() {
        for args in [
            vec!["--owner-pid", "1"],
            vec!["--owner-pid", "+23"],
            vec!["--owner-pid", "4294967295"],
            vec!["--data-home", "a", "--data-home", "b"],
            vec!["--data-home", " "],
            vec!["--data-home", "--json"],
            vec!["--approved-digest", "abc"],
            vec!["--cli-path"],
        ] {
            assert!(parse(args.into_iter().map(String::from).collect()).is_err());
        }
        let (_, args) = parse(
            ["agent", "run", "--", "--owner-pid", "1"]
                .map(String::from)
                .into(),
        )
        .unwrap();
        assert_eq!(args, ["agent", "run", "--", "--owner-pid", "1"]);
    }
}
