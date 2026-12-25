//! Governed client-state collection contract descriptors and appearance DTOs.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const APPEARANCE_PREFERENCES_COLLECTION: &str = "appearance-preferences";
pub const APPEARANCE_PREFERENCES_SCHEMA: &str = "lico.appearance-preferences.v1";

pub const APPEARANCE_VARIABLES_COLLECTION: &str = "appearance-variables";
pub const APPEARANCE_VARIABLES_SCHEMA: &str = "lico.appearance-variables.v1";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectionMutability {
    UserEditable,
    SystemManaged,
    Cache,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionContract {
    pub name: &'static str,
    pub mutability: CollectionMutability,
    pub summary: &'static str,
}

/// Canonical allowlist of governed client-state collections.
pub const CLIENT_STATE_COLLECTIONS: &[CollectionContract] = &[
    CollectionContract {
        name: "settings",
        mutability: CollectionMutability::UserEditable,
        summary: "Core client settings.",
    },
    CollectionContract {
        name: APPEARANCE_PREFERENCES_COLLECTION,
        mutability: CollectionMutability::UserEditable,
        summary: "Governed appearance preferences (theme mode, preset, font, density, wallpaper ref).",
    },
    CollectionContract {
        name: APPEARANCE_VARIABLES_COLLECTION,
        mutability: CollectionMutability::UserEditable,
        summary: "Governed appearance design-token variable overrides synced between Desktop and CLI/MCP.",
    },
    CollectionContract {
        name: "targets",
        mutability: CollectionMutability::UserEditable,
        summary: "Registered and customized target agent entries.",
    },
    CollectionContract {
        name: "target-discovery-cache",
        mutability: CollectionMutability::Cache,
        summary: "Cached target executable and config discovery routes.",
    },
    CollectionContract {
        name: "pairings",
        mutability: CollectionMutability::SystemManaged,
        summary: "Authorized agent pairing records.",
    },
    CollectionContract {
        name: "skills",
        mutability: CollectionMutability::UserEditable,
        summary: "Skill metadata and visibility overrides.",
    },
    CollectionContract {
        name: "pins",
        mutability: CollectionMutability::UserEditable,
        summary: "User pinned conversations and entries.",
    },
    CollectionContract {
        name: "identities",
        mutability: CollectionMutability::SystemManaged,
        summary: "Client identity metadata.",
    },
    CollectionContract {
        name: "conversation-archive-profiles",
        mutability: CollectionMutability::UserEditable,
        summary: "Conversation archive profile definitions.",
    },
    CollectionContract {
        name: "agent-usage-reports",
        mutability: CollectionMutability::Cache,
        summary: "Aggregated token usage reports.",
    },
    CollectionContract {
        name: "provider-quota-snapshots",
        mutability: CollectionMutability::Cache,
        summary: "Provider quota snapshots.",
    },
    CollectionContract {
        name: "skill-usage",
        mutability: CollectionMutability::Cache,
        summary: "Aggregated skill usage metrics.",
    },
    CollectionContract {
        name: "collaboration-plugins",
        mutability: CollectionMutability::SystemManaged,
        summary: "Optional collaboration plugin registrations.",
    },
    CollectionContract {
        name: "local-server-assemblies",
        mutability: CollectionMutability::SystemManaged,
        summary: "Local server assembly definitions.",
    },
    CollectionContract {
        name: "local-server-assembly-cleanup",
        mutability: CollectionMutability::SystemManaged,
        summary: "Pending cleanup records for local server assemblies.",
    },
    CollectionContract {
        name: "local-server-assembly-transaction",
        mutability: CollectionMutability::SystemManaged,
        summary: "Transaction journal for local server assemblies.",
    },
    CollectionContract {
        name: "mcp-install-transactions",
        mutability: CollectionMutability::SystemManaged,
        summary: "Transaction journal for MCP installation.",
    },
    CollectionContract {
        name: "agent-hub-catalog",
        mutability: CollectionMutability::Cache,
        summary: "Cached Agent Hub catalog.",
    },
];

pub fn find_collection_contract(name: &str) -> Option<&'static CollectionContract> {
    CLIENT_STATE_COLLECTIONS
        .iter()
        .find(|entry| entry.name == name)
}

/// Typed contract document for `appearance-preferences`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppearancePreferencesDocument {
    #[serde(default = "default_appearance_preferences_schema")]
    pub schema_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent_color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub density: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wallpaper_ref: Option<String>,
    #[serde(flatten)]
    pub extension: Map<String, Value>,
}

fn default_appearance_preferences_schema() -> String {
    APPEARANCE_PREFERENCES_SCHEMA.to_owned()
}

/// Typed contract document for `appearance-variables`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppearanceVariablesDocument {
    #[serde(default = "default_appearance_variables_schema")]
    pub schema_version: String,
    #[serde(default)]
    pub variables: Map<String, Value>,
    #[serde(flatten)]
    pub extension: Map<String, Value>,
}

fn default_appearance_variables_schema() -> String {
    APPEARANCE_VARIABLES_SCHEMA.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appearance_collections_are_registered_and_user_editable() {
        let prefs = find_collection_contract(APPEARANCE_PREFERENCES_COLLECTION)
            .expect("appearance-preferences must be registered");
        assert_eq!(prefs.mutability, CollectionMutability::UserEditable);
        let vars = find_collection_contract(APPEARANCE_VARIABLES_COLLECTION)
            .expect("appearance-variables must be registered");
        assert_eq!(vars.mutability, CollectionMutability::UserEditable);
    }
}
