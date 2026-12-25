//! The client's answer for the Lico Agent adapter package's sandbox port.
//!
//! The package owns what a Lico Agent Plan turn *is*: which paths the profile
//! binds, that writes reach exactly one literal plan file, and that a turn
//! without a reliable sandbox fails. This module owns the platform half — that
//! this machine has a trustworthy sandbox runner, how one absolute path becomes
//! a profile literal, and how a runner is invoked under a sealed profile — and
//! states it in the package's vocabulary.
//!
//! Both answers are delivered through the host-installed [`crate::ports::sandbox_port`],
//! so the Plan profile cannot drift from the isolation every other sandboxed LicoUp
//! child runs under, and a host that installs nothing leaves Plan mode failing
//! closed rather than unsandboxed.

use lico_agent_lico_agent::port::sandbox::SandboxPort;

/// This client's answer for the package's sandbox port.
pub fn sandbox_port() -> SandboxPort {
    crate::ports::sandbox_port()
}
