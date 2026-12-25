//! Select LicoUp's data home before Registrar resolves any state paths.
use anyhow::{Result, ensure};
use fairliny_registrar::private_state::{StateLayout, ensure_private_dir, set_state_layout};
use lico_foundation::platform::paths;

pub fn configure_reader() -> Result<()> {
    let home = paths::portable_data_dir_read_only()?;
    install(home.canonicalize().unwrap_or(home))
}

/// Only the digest-approved serving process prepares directories. In
/// particular, a missing volume named by the saved locator is not recreated.
pub(crate) fn configure_writer() -> Result<()> {
    let home = paths::portable_data_dir()?.canonicalize()?;
    ensure_private_dir(&home.join("client-state"))?;
    install(home)
}

fn install(mut root: std::path::PathBuf) -> Result<()> {
    // Only the selected home may be canonicalized through an alias. Reject
    // redirects in its two host-owned components before Registrar resolves
    // its root (including directory junctions on Windows).
    for part in ["client-state", "subagent-mcp"] {
        root.push(part);
        match root.symlink_metadata() {
            Ok(meta) => {
                ensure!(meta.is_dir(), "mcp_state_unsafe");
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
                    ensure!(
                        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                        "mcp_state_unsafe"
                    );
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    set_state_layout(StateLayout {
        root,
        discovery_filename: "discovery.json",
    })
}
