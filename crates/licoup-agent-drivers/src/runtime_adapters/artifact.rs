use super::registry::runtime_driver_profile;
use super::{RuntimeAdapter, RuntimeAdapterError};
#[cfg(any(test, feature = "test-support"))]
use sha2::{Digest, Sha256};
use std::fs;
#[cfg(any(test, feature = "test-support"))]
use std::fs::{File, Metadata};
#[cfg(any(test, feature = "test-support"))]
use std::io::Read;
use std::path::Path;

#[cfg(any(test, feature = "test-support"))]
pub fn runtime_artifact_digest(executable: &Path) -> Option<String> {
    let mut file = File::open(executable).ok()?;
    let opened_before = file.metadata().ok()?;
    if !opened_before.is_file() {
        return None;
    }
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = loop {
            match file.read(&mut buffer) {
                Ok(read) => break read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        };
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let opened_after = file.metadata().ok()?;
    let current = File::open(executable).ok()?;
    let current_metadata = current.metadata().ok()?;
    if !same_runtime_artifact(&opened_before, &opened_after)
        || !same_runtime_artifact(&opened_after, &current_metadata)
    {
        return None;
    }
    Some(format!("sha256:{:x}", hasher.finalize()))
}

pub fn runtime_executable(
    port: &licoup_agent_targets::port::AgentTargetPort,
    adapter: RuntimeAdapter,
    requested: &str,
) -> Result<String, RuntimeAdapterError> {
    runtime_executable_for_source(port, adapter, requested, None)
}

/// The launcher's executable resolution, honoring a per-binding runtime
/// source. A binding naming a declared source (`desktop-app`, `cli`, …)
/// launches that source's executable; a missing, stale or unresolvable
/// binding falls back to the default — the highest-priority healthy source
/// the plain chain already prefers.
pub fn runtime_executable_for_source(
    port: &licoup_agent_targets::port::AgentTargetPort,
    adapter: RuntimeAdapter,
    requested: &str,
    source_id: Option<&str>,
) -> Result<String, RuntimeAdapterError> {
    // `agent run` belongs to this host. It has no external discovery profile
    // and must not resolve through a caller's binary hint or a cached install.
    if adapter == RuntimeAdapter::LicoAgent {
        return std::env::current_exe()
            .ok()
            .and_then(|path| path.into_os_string().into_string().ok())
            .ok_or(RuntimeAdapterError::ExecutableUnavailable);
    }
    if let Some(source_id) = source_id.map(str::trim).filter(|id| !id.is_empty())
        && let Some(executable) =
            licoup_agent_targets::domain::targets::available_runtime_executable_for_source(
                port,
                adapter.id(),
                source_id,
            )
        && let Some(resolved) = executable.into_os_string().into_string().ok()
    {
        return Ok(resolved);
    }
    let resolved = runtime_executable_with_discovery(
        adapter,
        requested,
        |target| {
            licoup_agent_targets::domain::targets::manual_runtime_executable(target)
                .map_err(|_| RuntimeAdapterError::ExecutableUnavailable)
        },
        licoup_agent_targets::domain::targets::agent_cli_executable,
        |target| licoup_agent_targets::domain::targets::available_runtime_executable(port, target),
    )?;
    #[cfg(target_os = "macos")]
    if adapter == RuntimeAdapter::Codex
        && let Some(native) =
            licoup_agent_targets::domain::targets::native_codex_executable(Path::new(&resolved))
    {
        return native
            .into_os_string()
            .into_string()
            .map_err(|_| RuntimeAdapterError::ExecutableUnavailable);
    }
    Ok(resolved)
}

pub(super) fn runtime_executable_with_discovery(
    adapter: RuntimeAdapter,
    requested: &str,
    discover_manual: impl FnOnce(&str) -> Result<Option<std::path::PathBuf>, RuntimeAdapterError>,
    discover_current: impl FnOnce(&str) -> Option<std::path::PathBuf>,
    discover_cached: impl FnOnce(&str) -> Option<std::path::PathBuf>,
) -> Result<String, RuntimeAdapterError> {
    if runtime_driver_profile(adapter.id()).is_none() {
        return Err(RuntimeAdapterError::RuntimeProfileUnavailable);
    }
    let requested_path = Path::new(requested);
    if !requested_path.is_absolute() {
        // Group Conversation turns intentionally persist only the Agent id,
        // never an executable path. When such a turn carries the adapter's
        // default command, recover the exact executable from the same native
        // discovery authority used by one-to-one chat. This is especially
        // important for product-bundled runtimes such as Codex and Kilo Code,
        // whose official CLIs may live inside desktop or editor packages.
        if requested == adapter.default_binary()
            && let Some(discovered) = default_runtime_discovery(
                adapter,
                adapter.id(),
                discover_manual,
                discover_current,
                discover_cached,
            )?
        {
            return discovered
                .to_str()
                .map(str::to_string)
                .ok_or(RuntimeAdapterError::ExecutableUnavailable);
        }
        return Ok(requested.to_string());
    }
    let canonical =
        fs::canonicalize(requested_path).map_err(|_| RuntimeAdapterError::ExecutableUnavailable)?;
    if !canonical.is_file() {
        return Err(RuntimeAdapterError::ExecutableUnavailable);
    }
    canonical
        .to_str()
        .map(str::to_string)
        .ok_or(RuntimeAdapterError::ExecutableUnavailable)
}

fn default_runtime_discovery(
    adapter: RuntimeAdapter,
    target: &str,
    discover_manual: impl FnOnce(&str) -> Result<Option<std::path::PathBuf>, RuntimeAdapterError>,
    discover_current: impl FnOnce(&str) -> Option<std::path::PathBuf>,
    discover_cached: impl FnOnce(&str) -> Option<std::path::PathBuf>,
) -> Result<Option<std::path::PathBuf>, RuntimeAdapterError> {
    if adapter == RuntimeAdapter::Codex {
        let manual = discover_manual(target)?
            .filter(|path| path.is_absolute())
            .or_else(|| discover_current(target));
        Ok(manual.or_else(|| discover_cached(target)))
    } else {
        Ok(discover_cached(target).or_else(|| discover_current(target)))
    }
}

#[cfg(unix)]
#[cfg(any(test, feature = "test-support"))]
pub fn same_runtime_artifact(left: &Metadata, right: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    left.dev() == right.dev()
        && left.ino() == right.ino()
        && left.len() == right.len()
        && left.mtime() == right.mtime()
        && left.mtime_nsec() == right.mtime_nsec()
}

#[cfg(not(unix))]
#[cfg(any(test, feature = "test-support"))]
pub fn same_runtime_artifact(left: &Metadata, right: &Metadata) -> bool {
    left.len() == right.len()
        && left.modified().ok() == right.modified().ok()
        && left.permissions().readonly() == right.permissions().readonly()
}
