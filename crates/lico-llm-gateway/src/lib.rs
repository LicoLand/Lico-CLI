//! L2 managed LLM gateway service lifecycle, autostart registration, and
//! daemon process runner for Lico.

pub mod autostart;
pub mod runner;
pub mod service;

pub use service::{
    DEFAULT_PORT, reconcile_gateway_session_credentials, reload_conversation_inventory,
    service_initialize, service_start, service_status, service_stop, service_stop_managed,
};

/// Install the credential-reconciliation hook into `lico-custody` so key
/// vault writes reconcile running gateway session credentials without an
/// upward dependency from L1 `lico-custody` to L2 `lico-llm-gateway`.
pub fn install_custody_reconcile_hook() -> Result<(), &'static str> {
    #[cfg(unix)]
    {
        lico_custody::platform::llm_api_key_vault::install_credential_reconcile_hook(
            service::reconcile_gateway_session_credentials,
        )?;
    }
    Ok(())
}
