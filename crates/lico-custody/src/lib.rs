//! L1 endpoint custody, secret store, authorized secure records, user presence,
//! and LLM API key vault for Lico.

pub mod core {
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub mod authorized_secure_record;
    pub mod secret_store;
    pub mod security_capability;
}

pub mod domain {
    pub mod protocol_input_admission;
    pub mod release_receipts;
}

pub mod platform {
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub mod authorized_secure_record;
    pub mod llm_api_key_vault;
    pub mod secret_store;
    pub mod user_presence;
    #[cfg(windows)]
    pub mod windows_update_security;
}
