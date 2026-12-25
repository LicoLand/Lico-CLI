use serde_json::Value;

/// Bounded token usage extracted from one recorded model response.
pub type ExtractTokenUsage = fn(value: &Value) -> Option<Value>;

/// The single host fact the core needs after a model response.
#[derive(Clone, Copy)]
pub struct AgentCorePort {
    pub extract_token_usage: ExtractTokenUsage,
}

impl AgentCorePort {
    pub const fn new(extract_token_usage: ExtractTokenUsage) -> Self {
        Self {
            extract_token_usage,
        }
    }

    pub const fn unavailable() -> Self {
        Self::new(|_| None)
    }
}

impl Default for AgentCorePort {
    fn default() -> Self {
        Self::unavailable()
    }
}
