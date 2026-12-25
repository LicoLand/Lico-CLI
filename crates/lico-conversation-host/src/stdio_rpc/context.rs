use super::*;
use crate::ports::HostCliOutcome;

pub fn execute_rpc_cli(
    args: Vec<String>,
    portable_data_dir: Option<PathBuf>,
) -> Result<HostCliOutcome> {
    let _portable_data_dir = PortableDataDirOverrideGuard::set(portable_data_dir);
    let args = resolve_canonical_rpc_args(args)?;
    let bridge = crate::ports::cli_bridge()?;
    let args = bridge.normalize_args(args)?;
    bridge.execute_cli(args)
}

fn resolve_canonical_rpc_args(args: Vec<String>) -> Result<Vec<String>> {
    let Some(domain) = args.first().and_then(|arg| DomainId::from_prefix(arg)) else {
        return Ok(args);
    };
    if domain == DomainId::Migrate {
        return Ok(args);
    }
    let resolution = match domain {
        DomainId::Targets => lico_contracts::routes::targets::resolve_canonical(&args[1..]),
        DomainId::Statistics => lico_contracts::routes::statistics::resolve_canonical(&args[1..]),
        DomainId::Gateway => lico_contracts::routes::gateway::resolve_canonical(&args[1..]),
        DomainId::Network => lico_contracts::routes::network::resolve_canonical(&args[1..]),
        DomainId::Extensions => lico_contracts::routes::extensions::resolve_canonical(&args[1..]),
        DomainId::Conversation => {
            lico_contracts::routes::conversation::resolve_canonical(&args[1..])
        }
        DomainId::System => lico_contracts::routes::system::resolve_canonical(&args[1..]),
        DomainId::Migrate => unreachable!(),
    };
    match resolution {
        Ok(res) if !res.legacy_args.is_empty() => Ok(res.legacy_args),
        _ => Ok(args),
    }
}

pub struct PortableDataDirOverrideGuard {
    previous: Option<PathBuf>,
    active: bool,
}

impl PortableDataDirOverrideGuard {
    pub fn set(path: Option<PathBuf>) -> Self {
        if let Some(path) = path {
            let previous =
                lico_foundation::platform::paths::set_portable_data_dir_override(Some(path));
            Self {
                previous,
                active: true,
            }
        } else {
            Self {
                previous: None,
                active: false,
            }
        }
    }
}

impl Drop for PortableDataDirOverrideGuard {
    fn drop(&mut self) {
        if self.active {
            lico_foundation::platform::paths::set_portable_data_dir_override(self.previous.take());
        }
    }
}
