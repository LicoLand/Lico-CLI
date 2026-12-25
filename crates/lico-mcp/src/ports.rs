//! Host-provided ports for `lico-mcp`.
//!
//! `lico-mcp` stays strictly at L2a with zero dependencies on `lico` or
//! `lico-runtime-adapters`. Concrete package-store lookup and admitted-caller
//! enumeration are installed once at process startup by the `lico` host.

use lico_application::ApplicationFailure;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// The component every refusal from `lico-mcp`'s package lifecycle names.
pub const PACKAGE_COMPONENT: &str = "extension_packages";

/// One installed package generation admitted as executable by the host package store.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct McpInstalledGeneration {
    pub package_id: String,
    pub version: String,
    pub generation_id: String,
    pub entry: String,
    pub entry_path: PathBuf,
    pub approved_digest: String,
    pub payload_digest: String,
}

impl McpInstalledGeneration {
    pub fn package_id(&self) -> &str {
        &self.package_id
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn generation_id(&self) -> &str {
        &self.generation_id
    }

    pub fn entry(&self) -> &str {
        &self.entry
    }

    pub fn entry_path(&self) -> &Path {
        &self.entry_path
    }

    pub fn approved_digest(&self) -> &str {
        &self.approved_digest
    }

    pub fn payload_digest(&self) -> &str {
        &self.payload_digest
    }
}

/// Host package-store selection result for an optional MCP package.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum McpGenerationSelection {
    Absent,
    Disabled { installed_versions: Vec<String> },
    Selected(McpInstalledGeneration),
}

impl McpGenerationSelection {
    pub fn generation(&self) -> Option<&McpInstalledGeneration> {
        match self {
            Self::Selected(generation) => Some(generation),
            Self::Absent | Self::Disabled { .. } => None,
        }
    }

    pub fn state(&self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Disabled { .. } => "disabled",
            Self::Selected(_) => "selected",
        }
    }
}

/// Host package-store lookup contract consumed by `mcp_service_process`.
pub trait McpPackageStorePort: Send + Sync {
    fn select_generation(
        &self,
        store_root: &Path,
        package_id: &str,
    ) -> Result<McpGenerationSelection, ApplicationFailure>;
}

static PACKAGE_STORE_PORT: OnceLock<Arc<dyn McpPackageStorePort>> = OnceLock::new();
static ADMITTED_CALLERS_FN: OnceLock<fn() -> Vec<String>> = OnceLock::new();
static ENSURE_HOST_PORTS_FN: OnceLock<fn()> = OnceLock::new();

/// Optional lazy initializer installed by the host so direct callers in tests
/// or subcommands compose ports before the first MCP service query.
pub fn install_lazy_initializer(init: fn()) {
    let _ = ENSURE_HOST_PORTS_FN.set(init);
}

fn ensure_initialized() {
    if let Some(init) = ENSURE_HOST_PORTS_FN.get() {
        init();
    }
}

/// Install the host's concrete package-store locator. First call wins.
pub fn install_package_store_port(port: Arc<dyn McpPackageStorePort>) -> Result<(), &'static str> {
    PACKAGE_STORE_PORT
        .set(port)
        .map_err(|_| "mcp_package_store_port_already_installed")
}

/// Install the host's admitted-caller provider. First call wins.
pub fn install_admitted_callers(provider: fn() -> Vec<String>) -> Result<(), &'static str> {
    ADMITTED_CALLERS_FN
        .set(provider)
        .map_err(|_| "mcp_admitted_callers_port_already_installed")
}

/// Query the host package store for the selected generation of `package_id`.
/// Fails closed if the host never installed a package-store port.
pub fn select_generation(
    store_root: &Path,
    package_id: &str,
) -> Result<McpGenerationSelection, ApplicationFailure> {
    ensure_initialized();
    let Some(port) = PACKAGE_STORE_PORT.get() else {
        return Err(refusal(
            "mcp_package_store_unavailable",
            "extension/package-selection",
        ));
    };
    port.select_generation(store_root, package_id)
}

/// Return the sorted, deduplicated callers admitted by the host runtime registry.
/// Fails closed to an empty list when no provider is installed.
pub fn admitted_callers() -> Vec<String> {
    ensure_initialized();
    let Some(provider) = ADMITTED_CALLERS_FN.get() else {
        return Vec::new();
    };
    let mut callers = provider();
    callers.sort();
    callers.dedup();
    callers
}

/// Build a permanent package-lifecycle refusal using the canonical component.
pub fn refusal(code: &str, stage: &str) -> ApplicationFailure {
    ApplicationFailure::permanent(code, stage).with_component(PACKAGE_COMPONENT)
}

fn storage_failure(code: &str) -> ApplicationFailure {
    refusal(code, "extension/package-storage")
}

/// Create a private (`0700` on Unix) directory below a managed root.
pub fn ensure_private_directory(path: &Path) -> Result<(), ApplicationFailure> {
    fs::create_dir_all(path).map_err(|_| storage_failure("package_directory_unavailable"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|_| storage_failure("package_directory_unavailable"))?;
    }
    Ok(())
}

/// Replace a managed file atomically via a sibling temporary file and rename.
pub fn replace_file_atomically(path: &Path, content: &str) -> Result<(), ApplicationFailure> {
    let directory = path
        .parent()
        .ok_or_else(|| storage_failure("package_directory_unavailable"))?;
    ensure_private_directory(directory)?;
    let suffix = format!("{}-{}", std::process::id(), uuid::Uuid::new_v4().simple());
    let temporary = directory.join(format!(".{suffix}.tmp"));
    fs::write(&temporary, content).map_err(|_| storage_failure("package_write_failed"))?;
    fs::rename(&temporary, path).map_err(|_| storage_failure("package_write_failed"))
}

/// Read a bounded UTF-8 text file, returning `Ok(None)` when absent.
pub fn read_bounded_text(
    path: &Path,
    max_bytes: usize,
) -> Result<Option<String>, ApplicationFailure> {
    match fs::read(path) {
        Ok(bytes) => {
            if bytes.len() > max_bytes {
                return Err(
                    refusal("package_record_too_large", "extension/package-storage")
                        .with_field("record"),
                );
            }
            String::from_utf8(bytes)
                .map(Some)
                .map_err(|_| refusal("package_record_invalid", "extension/package-storage"))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(storage_failure("package_record_unavailable")),
    }
}

/// Current Unix timestamp in milliseconds.
pub fn now_unix_ms() -> i64 {
    (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}
