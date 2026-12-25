//! Fixed native script templates executed by the OS-bundled interpreter.
//!
//! Values are passed strictly as positional argv (`$1..$n` in /bin/sh,
//! `$args[n]` in PowerShell) and are never interpolated into script text.
//! Every value is validated against a conservative printable-ASCII charset
//! that excludes shell metacharacters, and paths must be absolute with a
//! guarded replacement target.

use anyhow::{Result, ensure};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::domain::client_update) enum ScriptAction {
    Apply,
}

#[cfg(not(target_os = "macos"))]
pub(super) fn script_extension() -> &'static str {
    if cfg!(windows) { "ps1" } else { "sh" }
}

#[cfg(not(target_os = "macos"))]
pub(super) fn apply_script(_action: ScriptAction) -> &'static str {
    match std::env::consts::OS {
        "linux" => LINUX_APPLY_SH,
        "windows" => WINDOWS_APPLY_PS1,
        _ => unreachable!("platform gating happens in the apply plan"),
    }
}

/// Validates every positional argv value that will reach a script.
#[cfg(not(target_os = "macos"))]
pub(in crate::domain::client_update) fn validate_script_args(args: &[&str]) -> Result<()> {
    for (index, value) in args.iter().enumerate() {
        validate_arg(value, index)?;
    }
    Ok(())
}

/// Validates path argv values: printable safe charset plus absolute paths
/// (`/...`, `\\...` or a drive-letter prefix).
pub(in crate::domain::client_update) fn validate_script_paths(paths: &[&str]) -> Result<()> {
    for (index, value) in paths.iter().enumerate() {
        validate_arg(value, index)?;
        let absolute = value.starts_with('/')
            || value.starts_with("\\\\")
            || value.as_bytes().get(1) == Some(&b':');
        ensure!(
            absolute,
            "client update script path argument {index} must be absolute"
        );
    }
    Ok(())
}

fn validate_arg(value: &str, index: usize) -> Result<()> {
    #[cfg(windows)]
    let value = value
        .strip_prefix(r"\\?\")
        .filter(|rest| {
            let b = rest.as_bytes();
            b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1..3] == *b":\\"
        })
        .unwrap_or(value);
    ensure!(
        !value.is_empty() && value.len() <= 512,
        "client update script argument {index} is invalid"
    );
    ensure!(
        value.chars().all(|ch| !ch.is_control()),
        "client update script argument {index} contains unsupported characters"
    );
    for forbidden in [
        '"', '\'', '$', '`', ';', '&', '|', '>', '<', '(', ')', '*', '?', '[', ']', '{', '}', '#',
        '~', '!',
    ] {
        ensure!(
            !value.contains(forbidden),
            "client update script argument {index} contains forbidden characters"
        );
    }
    Ok(())
}

pub(super) fn validate_bundle_id_arg(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= 255
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')),
        "client update bundleId is invalid"
    );
    Ok(())
}

/// Linux apply: wait for the GUI to exit, atomically replace the
/// bundle directory and relaunch detached. Only coreutils and /bin/sh
/// builtins are used; no tar/unzip/pkill/pgrep.
#[cfg(any(test, not(target_os = "macos")))]
const LINUX_APPLY_SH: &str = r#"#!/bin/sh
set -eu
INSTALL_ROOT="$1"
EXPANDED="$2"
GUI_PID="$3"
BACKUP="$4"
HANDOFF="$5"
TICKET="$6"
REJECTED="$HANDOFF.rejected"
APP_NAME="lico"
trap '/bin/rm -f -- "$TICKET"; /bin/mv -f -- "$HANDOFF" "$REJECTED"' EXIT
while /bin/kill -0 "$GUI_PID" 2>/dev/null; do
  /bin/sleep 1
done
/bin/rmdir -- "$BACKUP"
/bin/mv -- "$INSTALL_ROOT" "$BACKUP"
trap - EXIT
restore_pre_claim() {
  /bin/rm -- "$TICKET" 2>/dev/null || exit 0
  if [ -n "${NEW_PID:-}" ]; then
    /bin/kill "$NEW_PID" 2>/dev/null || true
    wait "$NEW_PID" 2>/dev/null || true
  fi
  [ -d "$BACKUP" ] || exit 1
  /bin/rm -rf -- "$INSTALL_ROOT"
  /bin/mv -- "$BACKUP" "$INSTALL_ROOT"
  /bin/mv -f -- "$HANDOFF" "$REJECTED"
}
if ! /bin/cp -R "$EXPANDED" "$INSTALL_ROOT"; then
  restore_pre_claim
  exit 1
fi
/usr/bin/nohup "$INSTALL_ROOT/$APP_NAME" >/dev/null 2>&1 &
NEW_PID=$!
while :; do
  if [ ! -e "$TICKET" ] || [ ! -e "$HANDOFF" ]; then exit 0; fi
  if [ -e "$REJECTED" ] || ! /bin/kill -0 "$NEW_PID" 2>/dev/null; then
    restore_pre_claim
    exit 1
  fi
  /bin/sleep 1
done
"#;

/// Windows apply: PowerShell cmdlets only; the Remove-Item retry loop covers
/// the window where the CLI process is still unlinking from inside the
/// install directory.
#[cfg(any(test, not(target_os = "macos")))]
const WINDOWS_APPLY_PS1: &str = r#"$ErrorActionPreference = 'Stop'
$installRoot = $args[0]
$expanded = $args[1]
$guiPid = [int]$args[2]
$backup = $args[3]
$handoff = $args[4]
$ticket = $args[5]
$rejected = "$handoff.rejected"
$appName = 'lico.exe'
while ($null -ne (Get-Process -Id $guiPid -ErrorAction SilentlyContinue)) {
  Start-Sleep -Seconds 1
}
try {
  [IO.Directory]::Delete($backup, $false)
  Move-Item -LiteralPath $installRoot -Destination $backup -Force
} catch {
  Remove-Item -LiteralPath $ticket -Force
  Move-Item -LiteralPath $handoff -Destination $rejected -Force
  throw
}
try {
  Copy-Item -LiteralPath $expanded -Destination $installRoot -Recurse -Force
  $candidate = Start-Process -FilePath (Join-Path $installRoot $appName) -WorkingDirectory $installRoot -PassThru
  while ($true) {
    if (-not (Test-Path -LiteralPath $ticket) -or -not (Test-Path -LiteralPath $handoff)) {
      break
    }
    if ((Test-Path -LiteralPath $rejected) -or $candidate.HasExited) {
      throw 'candidate did not claim the update handoff'
    }
    Start-Sleep -Seconds 1
  }
} catch {
  try { Remove-Item -LiteralPath $ticket -Force -ErrorAction Stop }
  catch [System.Management.Automation.ItemNotFoundException] { exit 0 }
  if ($null -ne $candidate -and -not $candidate.HasExited) {
    Stop-Process -Id $candidate.Id -Force -ErrorAction SilentlyContinue
    $candidate.WaitForExit()
  }
  if (-not (Test-Path -LiteralPath $backup -PathType Container)) { throw }
  if (Test-Path -LiteralPath $installRoot) {
    Remove-Item -LiteralPath $installRoot -Recurse -Force -ErrorAction Stop
  }
  Move-Item -LiteralPath $backup -Destination $installRoot -Force
  Move-Item -LiteralPath $handoff -Destination $rejected -Force
  throw
}
"#;

/// Platform-independent template access for tests so the windows scripts can
/// be asserted from any build machine.
#[cfg(test)]
pub(in crate::domain::client_update) fn platform_script_for_test(
    platform: &str,
    _action: ScriptAction,
) -> &'static str {
    match platform {
        "linux" => LINUX_APPLY_SH,
        "windows" => WINDOWS_APPLY_PS1,
        _ => unreachable!("unknown platform in test"),
    }
}
