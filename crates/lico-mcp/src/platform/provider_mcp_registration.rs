//! Digest-bound mutation of one namespaced, LicoUp-owned user MCP entry.
//!
//! One approval also delivers the embedded usage Skill to the provider's user
//! Skill Hub root, and publishes a copy of it on the shared Skill surface.

use lico_foundation::platform::process_supervisor::launch_context::McpLaunchScope;
use lico_foundation::platform::{file_security, paths};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) const SERVER_ID: &str = "land.lico.desktop.subagents";
const ENTRY_SCHEMA: &str = "licoup.subagent-mcp-registration.v2";
const MANAGED_BY: &str = "LicoUp";
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const SKILL_SOURCE: &str = lico_contracts::ports_runtime_mcp::LICO_GUIDE_SKILL_SOURCE;

/// Gemini redacts undeclared variables. Persist placeholders, never the current caller.
fn context_environment() -> Value {
    Value::Object(
        McpLaunchScope::environment_keys()
            .map(|key| (key.to_owned(), Value::String(format!("${{{key}}}"))))
            .collect(),
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderConfigKind {
    Antigravity,
    ClaudeCode,
    Codex,
}

impl ProviderConfigKind {
    pub const fn provider_id(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RegistrationError {
    InvalidConnector,
    ConfigUnavailable,
    ConfigAmbiguous,
    ConfigPathUnsupported,
    OwnedEntryAmbiguous,
    DuplicateConnectorEntry,
    ApprovalRequired,
    ApprovalMismatch,
    ApprovalConsumed,
    ConfigChanged,
    WriteFailed,
}

#[derive(Clone, Debug)]
pub struct RegistrationPlan {
    kind: ProviderConfigKind,
    connector: PathBuf,
    config_path: PathBuf,
    shared_skill_path: PathBuf,
    config_digest: String,
    skill_path: PathBuf,
    skill_digest: String,
    skill_was_absent: bool,
    digest: String,
}

impl RegistrationPlan {
    pub fn prepare(kind: ProviderConfigKind, connector: &Path) -> Result<Self, RegistrationError> {
        let connector = canonical_connector(connector)?;
        let config_path = resolve_config_path(kind)?;
        Self::prepare_at(kind, connector, config_path)
    }

    /// Prepare against one explicitly discovered config path. The path must
    /// canonicalize to a reviewed candidate for this provider; the selected
    /// canonical path and the current config bytes are bound into the approval
    /// digest. Without this route the default both-present resolution stays
    /// fail-closed.
    pub fn prepare_with_config_path(
        kind: ProviderConfigKind,
        connector: &Path,
        config_path: &Path,
    ) -> Result<Self, RegistrationError> {
        let connector = canonical_connector(connector)?;
        let config_path = admit_explicit_config_path(kind, config_path)?;
        Self::prepare_at(kind, connector, config_path)
    }

    fn prepare_at(
        kind: ProviderConfigKind,
        connector: PathBuf,
        config_path: PathBuf,
    ) -> Result<Self, RegistrationError> {
        let skill_path = resolve_skill_path(kind)?;
        let shared_skill_path = shared_skill_path()?;
        let raw = read_optional_config(&config_path)?;
        let config = parse_config_for(kind, raw.as_deref())?;
        ensure_owned_entry_unambiguous_doc(&config, kind, &connector)?;
        let config_digest = digest_bytes(raw.as_deref().unwrap_or(b"<absent>"));
        let skill = read_optional_skill(&skill_path)?;
        if skill
            .as_deref()
            .is_some_and(|current| current != SKILL_SOURCE.as_bytes())
        {
            return Err(RegistrationError::OwnedEntryAmbiguous);
        }
        let skill_digest = digest_bytes(skill.as_deref().unwrap_or(b"<absent>"));
        let digest = plan_digest(
            kind,
            &connector,
            &config_path,
            &shared_skill_path,
            &config_digest,
            &skill_digest,
            &mcp_args(kind, &connector)?,
        )?;
        Ok(Self {
            kind,
            connector,
            config_path,
            shared_skill_path,
            config_digest,
            skill_path,
            skill_digest,
            skill_was_absent: skill.is_none(),
            digest,
        })
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    pub fn approve(
        &self,
        confirmed: bool,
        digest: &str,
    ) -> Result<RegistrationPermit, RegistrationError> {
        if !confirmed {
            return Err(RegistrationError::ApprovalRequired);
        }
        if digest != self.digest {
            return Err(RegistrationError::ApprovalMismatch);
        }
        Ok(RegistrationPermit {
            digest: digest.to_owned(),
            consumed: false,
        })
    }
}

pub struct RegistrationPermit {
    digest: String,
    consumed: bool,
}

pub fn status(kind: ProviderConfigKind, connector: &Path) -> Result<bool, RegistrationError> {
    let connector = canonical_connector(connector)?;
    let path = resolve_config_path(kind)?;
    status_at(kind, &connector, &path)
}

/// Read-only readiness probe against one explicitly discovered config path,
/// admitted through the same reviewed-candidate rule as the mutating route.
pub fn status_with_config_path(
    kind: ProviderConfigKind,
    connector: &Path,
    config_path: &Path,
) -> Result<bool, RegistrationError> {
    let connector = canonical_connector(connector)?;
    let path = admit_explicit_config_path(kind, config_path)?;
    status_at(kind, &connector, &path)
}

fn status_at(
    kind: ProviderConfigKind,
    connector: &Path,
    path: &Path,
) -> Result<bool, RegistrationError> {
    let raw = read_optional_config(path)?;
    let config = parse_config_for(kind, raw.as_deref())?;
    ensure_owned_entry_unambiguous_doc(&config, kind, connector)?;
    let skill_path = resolve_skill_path(kind)?;
    let skill_ready =
        read_optional_skill(&skill_path)?.is_some_and(|skill| skill == SKILL_SOURCE.as_bytes());
    Ok(skill_ready && config_entry_is_exact(&config, kind, connector, &mcp_args(kind, connector)?))
}

pub fn install(
    plan: &RegistrationPlan,
    permit: &mut RegistrationPermit,
) -> Result<(), RegistrationError> {
    let args = claim(plan, permit)?;
    let raw = read_optional_config(&plan.config_path)?;
    if digest_bytes(raw.as_deref().unwrap_or(b"<absent>")) != plan.config_digest {
        return Err(RegistrationError::ConfigChanged);
    }
    if digest_bytes(
        read_optional_skill(&plan.skill_path)?
            .as_deref()
            .unwrap_or(b"<absent>"),
    ) != plan.skill_digest
    {
        return Err(RegistrationError::ConfigChanged);
    }
    let mut config = parse_config_for(plan.kind, raw.as_deref())?;
    ensure_owned_entry_unambiguous_doc(&config, plan.kind, &plan.connector)?;
    insert_owned_entry(&mut config, plan.kind, &plan.connector, &args)?;
    write_skill(&plan.skill_path)?;
    let published_shared = publish_shared_skill(&plan.shared_skill_path);
    if let Err(error) = write_config_doc(&plan.config_path, &config) {
        if plan.skill_was_absent {
            let _ = fs::remove_file(&plan.skill_path);
        }
        if let Some(path) = published_shared {
            let _ = fs::remove_file(path);
        }
        return Err(error);
    }
    if !config_entry_is_exact(&config, plan.kind, &plan.connector, &args) {
        return Err(RegistrationError::WriteFailed);
    }
    Ok(())
}

pub fn remove(
    plan: &RegistrationPlan,
    permit: &mut RegistrationPermit,
) -> Result<(), RegistrationError> {
    claim(plan, permit)?;
    let raw = read_optional_config(&plan.config_path)?;
    if digest_bytes(raw.as_deref().unwrap_or(b"<absent>")) != plan.config_digest {
        return Err(RegistrationError::ConfigChanged);
    }
    if digest_bytes(
        read_optional_skill(&plan.skill_path)?
            .as_deref()
            .unwrap_or(b"<absent>"),
    ) != plan.skill_digest
    {
        return Err(RegistrationError::ConfigChanged);
    }
    let mut config = parse_config_for(plan.kind, raw.as_deref())?;
    ensure_owned_entry_unambiguous_doc(&config, plan.kind, &plan.connector)?;
    if !remove_owned_entry(&mut config)? {
        return Ok(());
    }
    write_config_doc(&plan.config_path, &config)?;
    if read_optional_skill(&plan.skill_path)?.is_some_and(|skill| skill == SKILL_SOURCE.as_bytes())
    {
        fs::remove_file(&plan.skill_path).map_err(|_| RegistrationError::WriteFailed)?;
    }
    // The shared publication stays: it has no single provider owner, and another
    // registered provider may still rely on it.
    Ok(())
}

fn claim(
    plan: &RegistrationPlan,
    permit: &mut RegistrationPermit,
) -> Result<Vec<String>, RegistrationError> {
    if permit.consumed {
        return Err(RegistrationError::ApprovalConsumed);
    }
    permit.consumed = true;
    let args = mcp_args(plan.kind, &plan.connector)?;
    if permit.digest != plan.digest
        || plan_digest(
            plan.kind,
            &plan.connector,
            &plan.config_path,
            &plan.shared_skill_path,
            &plan.config_digest,
            &plan.skill_digest,
            &args,
        )? != plan.digest
    {
        return Err(RegistrationError::ApprovalMismatch);
    }
    Ok(args)
}

/// Reviewed config candidates for one provider, in preference order. Every
/// approved mutation targets exactly one of these locations and nothing else.
fn reviewed_config_candidates(kind: ProviderConfigKind) -> Result<Vec<PathBuf>, RegistrationError> {
    let home = paths::user_home_from_env().ok_or(RegistrationError::ConfigUnavailable)?;
    Ok(match kind {
        ProviderConfigKind::Antigravity => vec![
            home.join(".gemini").join("config").join("mcp_config.json"),
            home.join(".gemini")
                .join("antigravity")
                .join("mcp_config.json"),
        ],
        ProviderConfigKind::ClaudeCode => vec![home.join(".claude.json")],
        ProviderConfigKind::Codex => vec![home.join(".codex").join("config.toml")],
    })
}

/// Admit an explicitly discovered config path only when its canonical form is
/// exactly one reviewed candidate for the provider. The path must already
/// exist as a regular file: this route selects the active vendor location the
/// target scan observed; it never creates a new vendor config location.
fn admit_explicit_config_path(
    kind: ProviderConfigKind,
    explicit: &Path,
) -> Result<PathBuf, RegistrationError> {
    if !explicit.is_absolute() {
        return Err(RegistrationError::ConfigPathUnsupported);
    }
    let canonical =
        fs::canonicalize(explicit).map_err(|_| RegistrationError::ConfigPathUnsupported)?;
    let metadata =
        fs::symlink_metadata(&canonical).map_err(|_| RegistrationError::ConfigPathUnsupported)?;
    if !metadata.file_type().is_file() {
        return Err(RegistrationError::ConfigPathUnsupported);
    }
    let candidates = reviewed_config_candidates(kind)?;
    if path_matches_reviewed_candidate(&canonical, &candidates) {
        Ok(canonical)
    } else {
        Err(RegistrationError::ConfigPathUnsupported)
    }
}

fn path_matches_reviewed_candidate(canonical: &Path, candidates: &[PathBuf]) -> bool {
    candidates.iter().any(|candidate| {
        candidate == canonical
            || fs::canonicalize(candidate)
                .ok()
                .is_some_and(|resolved| resolved == canonical)
    })
}

fn resolve_skill_path(kind: ProviderConfigKind) -> Result<PathBuf, RegistrationError> {
    let home = paths::user_home_from_env().ok_or(RegistrationError::ConfigUnavailable)?;
    let root = match kind {
        ProviderConfigKind::Antigravity => home.join(".gemini").join("config").join("skills"),
        ProviderConfigKind::ClaudeCode => home.join(".claude").join("skills"),
        ProviderConfigKind::Codex => home.join(".codex").join("skills"),
    };
    Ok(root
        .join(lico_contracts::ports_runtime_mcp::LICO_GUIDE_SKILL_ID)
        .join("SKILL.md"))
}

/// The cross-Agent shared Skill surface. Agents that subscribe to it receive
/// the usage Skill even when their own provider-local write is the only other
/// delivery route.
fn shared_skill_path() -> Result<PathBuf, RegistrationError> {
    let home = paths::user_home_from_env().ok_or(RegistrationError::ConfigUnavailable)?;
    Ok(shared_skill_path_in(&home))
}

fn shared_skill_path_in(home: &Path) -> PathBuf {
    home.join(".agents")
        .join("skills")
        .join(lico_contracts::ports_runtime_mcp::LICO_GUIDE_SKILL_ID)
        .join("SKILL.md")
}

fn resolve_config_path(kind: ProviderConfigKind) -> Result<PathBuf, RegistrationError> {
    let candidates = reviewed_config_candidates(kind)?;
    match kind {
        ProviderConfigKind::ClaudeCode | ProviderConfigKind::Codex => Ok(candidates[0].clone()),
        ProviderConfigKind::Antigravity => {
            let official = &candidates[0];
            let legacy = &candidates[1];
            if official.exists() && legacy.exists() {
                return Err(RegistrationError::ConfigAmbiguous);
            }
            if legacy.exists() {
                Ok(legacy.clone())
            } else {
                Ok(official.clone())
            }
        }
    }
}

fn canonical_connector(path: &Path) -> Result<PathBuf, RegistrationError> {
    if !path.is_absolute() {
        return Err(RegistrationError::InvalidConnector);
    }
    let path = fs::canonicalize(path).map_err(|_| RegistrationError::InvalidConnector)?;
    let metadata = fs::symlink_metadata(&path).map_err(|_| RegistrationError::InvalidConnector)?;
    if !metadata.file_type().is_file() {
        return Err(RegistrationError::InvalidConnector);
    }
    Ok(path)
}

fn read_optional_config(path: &Path) -> Result<Option<Vec<u8>>, RegistrationError> {
    if !path.exists() {
        return Ok(None);
    }
    let metadata = fs::symlink_metadata(path).map_err(|_| RegistrationError::ConfigUnavailable)?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_CONFIG_BYTES {
        return Err(RegistrationError::ConfigUnavailable);
    }
    // A zero-byte vendor file is an absent config, not a corrupt one: the
    // approval digest binds the same "<absent>" marker and the install writes
    // a fresh object. Non-empty invalid JSON stays fail-closed in parse_config.
    let raw = fs::read(path).map_err(|_| RegistrationError::ConfigUnavailable)?;
    if raw.is_empty() {
        return Ok(None);
    }
    Ok(Some(raw))
}

fn read_optional_skill(path: &Path) -> Result<Option<Vec<u8>>, RegistrationError> {
    read_optional_config(path)
}

enum ProviderConfig {
    Json(Value),
    Toml(toml::Table),
}

fn is_licoup_cli_connector(connector: &Path) -> bool {
    connector
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| {
            stem.eq_ignore_ascii_case("lico") || stem.eq_ignore_ascii_case("licoup")
        })
}

fn is_known_mcp_connector_name(command: &Path) -> bool {
    command
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| {
            stem.eq_ignore_ascii_case("lico-subagent-mcp")
                || stem.eq_ignore_ascii_case("lico")
                || stem.eq_ignore_ascii_case("licoup")
        })
}

fn mcp_args(kind: ProviderConfigKind, connector: &Path) -> Result<Vec<String>, RegistrationError> {
    let selection =
        paths::selected_data_home().map_err(|_| RegistrationError::ConfigUnavailable)?;
    connector_args(
        kind,
        connector,
        paths::managed_data_home_override(&selection),
    )
}

fn connector_args(
    kind: ProviderConfigKind,
    connector: &Path,
    root: Option<&Path>,
) -> Result<Vec<String>, RegistrationError> {
    let mut args = Vec::new();
    if is_licoup_cli_connector(connector) {
        args.extend(["mcp".to_owned(), "stdio".to_owned()]);
    }
    args.extend(["--caller".to_owned(), kind.provider_id().to_owned()]);
    if let Some(root) = root {
        let root = root
            .to_str()
            .ok_or(RegistrationError::ConfigPathUnsupported)?;
        args.extend(["--data-home".to_owned(), root.to_owned()]);
    }
    Ok(args)
}

fn codex_context_env_vars() -> toml::Value {
    toml::Value::Array(
        McpLaunchScope::environment_keys()
            .map(|name| toml::Value::String(name.to_owned()))
            .collect(),
    )
}

fn parse_config_for(
    kind: ProviderConfigKind,
    raw: Option<&[u8]>,
) -> Result<ProviderConfig, RegistrationError> {
    match kind {
        ProviderConfigKind::Codex => parse_codex_config(raw).map(ProviderConfig::Toml),
        ProviderConfigKind::Antigravity | ProviderConfigKind::ClaudeCode => {
            parse_config(raw).map(ProviderConfig::Json)
        }
    }
}

fn parse_codex_config(raw: Option<&[u8]>) -> Result<toml::Table, RegistrationError> {
    let mut table = match raw {
        Some(raw) => {
            let text =
                std::str::from_utf8(raw).map_err(|_| RegistrationError::ConfigUnavailable)?;
            toml::from_str::<toml::Table>(text).map_err(|_| RegistrationError::ConfigUnavailable)?
        }
        None => toml::Table::new(),
    };
    match table.get("mcp_servers") {
        None => {
            table.insert(
                "mcp_servers".to_owned(),
                toml::Value::Table(toml::Table::new()),
            );
        }
        Some(toml::Value::Table(_)) => {}
        Some(_) => return Err(RegistrationError::ConfigUnavailable),
    }
    Ok(table)
}

fn parse_config(raw: Option<&[u8]>) -> Result<Value, RegistrationError> {
    let mut config = match raw {
        Some(raw) => {
            serde_json::from_slice(raw).map_err(|_| RegistrationError::ConfigUnavailable)?
        }
        None => json!({"mcpServers": {}}),
    };
    let object = config
        .as_object_mut()
        .ok_or(RegistrationError::ConfigUnavailable)?;
    match object.get("mcpServers") {
        None => {
            object.insert("mcpServers".to_owned(), json!({}));
        }
        Some(Value::Object(_)) => {}
        Some(_) => return Err(RegistrationError::ConfigUnavailable),
    }
    Ok(config)
}

fn servers_mut(config: &mut Value) -> Result<&mut Map<String, Value>, RegistrationError> {
    config
        .get_mut("mcpServers")
        .and_then(Value::as_object_mut)
        .ok_or(RegistrationError::ConfigUnavailable)
}

fn codex_servers_mut(config: &mut toml::Table) -> Result<&mut toml::Table, RegistrationError> {
    config
        .get_mut("mcp_servers")
        .and_then(toml::Value::as_table_mut)
        .ok_or(RegistrationError::ConfigUnavailable)
}

fn entry(config: &Value) -> Option<&Map<String, Value>> {
    config
        .get("mcpServers")?
        .as_object()?
        .get(SERVER_ID)?
        .as_object()
}

fn codex_entry(config: &toml::Table) -> Option<&toml::Table> {
    config
        .get("mcp_servers")?
        .as_table()?
        .get(SERVER_ID)?
        .as_table()
}

fn ensure_owned_entry_unambiguous_doc(
    config: &ProviderConfig,
    kind: ProviderConfigKind,
    connector: &Path,
) -> Result<(), RegistrationError> {
    match config {
        ProviderConfig::Json(json) => ensure_owned_entry_unambiguous(json, kind, connector),
        ProviderConfig::Toml(table) => ensure_owned_codex_entry_unambiguous(table, kind, connector),
    }
}

fn config_entry_is_exact(
    config: &ProviderConfig,
    kind: ProviderConfigKind,
    connector: &Path,
    args: &[String],
) -> bool {
    match config {
        ProviderConfig::Json(json) => {
            entry(json).is_some_and(|entry| entry_is_exact(entry, kind, connector, args))
        }
        ProviderConfig::Toml(table) => {
            codex_entry(table).is_some_and(|entry| codex_entry_is_exact(entry, connector, args))
        }
    }
}

fn insert_owned_entry(
    config: &mut ProviderConfig,
    kind: ProviderConfigKind,
    connector: &Path,
    args: &[String],
) -> Result<(), RegistrationError> {
    match config {
        ProviderConfig::Json(json) => {
            let mut owned_entry = json!({
                "command": connector.to_string_lossy(),
                "args": args,
                "disabled": false,
                "managedBy": MANAGED_BY,
                "schemaVersion": ENTRY_SCHEMA,
                "provider": kind.provider_id(),
            });
            owned_entry["env"] = context_environment();
            servers_mut(json)?.insert(SERVER_ID.to_owned(), owned_entry);
            Ok(())
        }
        ProviderConfig::Toml(table) => {
            let mut owned_entry = toml::Table::new();
            owned_entry.insert(
                "command".to_owned(),
                toml::Value::String(connector.to_string_lossy().into_owned()),
            );
            owned_entry.insert(
                "args".to_owned(),
                toml::Value::Array(args.iter().cloned().map(toml::Value::String).collect()),
            );
            owned_entry.insert("enabled".to_owned(), toml::Value::Boolean(true));
            owned_entry.insert("env_vars".to_owned(), codex_context_env_vars());
            codex_servers_mut(table)?.insert(SERVER_ID.to_owned(), toml::Value::Table(owned_entry));
            Ok(())
        }
    }
}

fn remove_owned_entry(config: &mut ProviderConfig) -> Result<bool, RegistrationError> {
    match config {
        ProviderConfig::Json(json) => {
            if entry(json).is_none() {
                return Ok(false);
            }
            servers_mut(json)?.remove(SERVER_ID);
            Ok(true)
        }
        ProviderConfig::Toml(table) => {
            if codex_entry(table).is_none() {
                return Ok(false);
            }
            codex_servers_mut(table)?.remove(SERVER_ID);
            Ok(true)
        }
    }
}

fn ensure_owned_codex_entry_unambiguous(
    config: &toml::Table,
    kind: ProviderConfigKind,
    connector: &Path,
) -> Result<(), RegistrationError> {
    if has_duplicate_codex_connector_entry(config, connector) {
        return Err(RegistrationError::DuplicateConnectorEntry);
    }
    let Some(servers) = config.get("mcp_servers").and_then(toml::Value::as_table) else {
        return Ok(());
    };
    let Some(raw_entry) = servers.get(SERVER_ID) else {
        return Ok(());
    };
    let Some(entry) = raw_entry.as_table() else {
        return Err(RegistrationError::OwnedEntryAmbiguous);
    };
    let Some(command) = entry.get("command").and_then(toml::Value::as_str) else {
        return Err(RegistrationError::OwnedEntryAmbiguous);
    };
    let args: Vec<&str> = entry
        .get("args")
        .and_then(toml::Value::as_array)
        .map(|items| items.iter().filter_map(toml::Value::as_str).collect())
        .unwrap_or_default();
    let owned_command = (command_is_connector(command, connector)
        && (!is_licoup_cli_connector(Path::new(command)) || args.starts_with(&["mcp", "stdio"])))
        || (is_known_mcp_connector_name(Path::new(command))
            && args
                .windows(2)
                .any(|pair| pair == ["--caller", kind.provider_id()]));
    if owned_command {
        Ok(())
    } else {
        Err(RegistrationError::OwnedEntryAmbiguous)
    }
}

fn has_duplicate_codex_connector_entry(config: &toml::Table, connector: &Path) -> bool {
    let Some(servers) = config.get("mcp_servers").and_then(toml::Value::as_table) else {
        return false;
    };
    servers.iter().any(|(key, value)| {
        if key == SERVER_ID {
            return false;
        }
        if key == "lico-up-subagents" {
            return true;
        }
        let Some(table) = value.as_table() else {
            return false;
        };
        let Some(command) = table.get("command").and_then(toml::Value::as_str) else {
            return false;
        };
        if !command_is_connector(command, connector) {
            return false;
        }
        if is_licoup_cli_connector(Path::new(command)) {
            let args: Vec<&str> = table
                .get("args")
                .and_then(toml::Value::as_array)
                .map(|items| items.iter().filter_map(toml::Value::as_str).collect())
                .unwrap_or_default();
            return args.starts_with(&["mcp", "stdio"]);
        }
        true
    })
}

/// Fail closed unless the namespaced entry is LicoUp's own and no sibling entry
/// registers the same connector under another key.
///
/// The owned key is rewritten by `install`; a sibling key for the same
/// connector would leave the client with two servers, two spawned processes and
/// one tool catalog listed twice. Both conditions are reported instead, so
/// `status` never reads as "not installed" while such an entry sits in the
/// config.
fn ensure_owned_entry_unambiguous(
    config: &Value,
    kind: ProviderConfigKind,
    connector: &Path,
) -> Result<(), RegistrationError> {
    if has_duplicate_connector_entry(config, connector) {
        return Err(RegistrationError::DuplicateConnectorEntry);
    }
    let Some(entry) = entry(config) else {
        return Ok(());
    };
    let owned = entry.get("managedBy").and_then(Value::as_str) == Some(MANAGED_BY)
        && entry.get("schemaVersion").and_then(Value::as_str) == Some(ENTRY_SCHEMA)
        && entry.get("provider").and_then(Value::as_str) == Some(kind.provider_id());
    if owned {
        Ok(())
    } else {
        Err(RegistrationError::OwnedEntryAmbiguous)
    }
}

/// Two shapes count as the same connector under a different key: an entry whose
/// `command` resolves to the connector, and an entry keyed by the connector's
/// own reported server identity. An earlier registration shape used that
/// identity as the key, which is why such an entry looks legitimate at a glance.
fn has_duplicate_connector_entry(config: &Value, connector: &Path) -> bool {
    let Some(servers) = config.get("mcpServers").and_then(Value::as_object) else {
        return false;
    };
    servers.iter().any(|(key, value)| {
        if key == SERVER_ID {
            return false;
        }
        if key == "lico-up-subagents" {
            return true;
        }
        let Some(object) = value.as_object() else {
            return false;
        };
        let Some(command) = object.get("command").and_then(Value::as_str) else {
            return false;
        };
        if !command_is_connector(command, connector) {
            return false;
        }
        if is_licoup_cli_connector(Path::new(command)) {
            let args: Vec<&str> = object
                .get("args")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            return args.starts_with(&["mcp", "stdio"]);
        }
        true
    })
}

/// Whether one `mcpServers[].command` names the connector.
///
/// A bare name is resolved through the client's `PATH`, not against the current
/// directory, so `fs::canonicalize` cannot settle it here: a sibling entry
/// holding the bare connector name would read as unrelated and another server
/// would be registered beside it. Bare names are therefore compared by file
/// name, which is the identity the client would resolve.
fn command_is_connector(command: &str, connector: &Path) -> bool {
    let command = Path::new(command);
    if !command.is_absolute()
        && command
            .parent()
            .is_none_or(|parent| parent.as_os_str().is_empty())
    {
        return command.file_name() == connector.file_name();
    }
    fs::canonicalize(command)
        .ok()
        .is_some_and(|resolved| resolved == connector)
}

fn entry_is_exact(
    entry: &Map<String, Value>,
    kind: ProviderConfigKind,
    connector: &Path,
    expected_args: &[String],
) -> bool {
    let args_exact = entry
        .get("args")
        .and_then(Value::as_array)
        .is_some_and(|args| {
            args.iter()
                .map(Value::as_str)
                .eq(expected_args.iter().map(|arg| Some(arg.as_str())))
        });
    let environment_exact = entry.get("env") == Some(&context_environment());
    if entry.get("managedBy").and_then(Value::as_str) != Some(MANAGED_BY)
        || entry.get("schemaVersion").and_then(Value::as_str) != Some(ENTRY_SCHEMA)
        || entry.get("provider").and_then(Value::as_str) != Some(kind.provider_id())
        || entry.get("disabled").and_then(Value::as_bool) != Some(false)
        || !args_exact
        || !environment_exact
    {
        return false;
    }
    entry
        .get("command")
        .and_then(Value::as_str)
        .map(Path::new)
        .and_then(|path| fs::canonicalize(path).ok())
        .is_some_and(|path| path == connector)
}

fn codex_entry_is_exact(entry: &toml::Table, connector: &Path, expected_args: &[String]) -> bool {
    let args_exact = entry
        .get("args")
        .and_then(toml::Value::as_array)
        .is_some_and(|args| {
            args.iter()
                .map(toml::Value::as_str)
                .eq(expected_args.iter().map(|arg| Some(arg.as_str())))
        });
    if entry.get("enabled").and_then(toml::Value::as_bool) != Some(true)
        || !args_exact
        || entry.contains_key("env")
        || entry.get("env_vars") != Some(&codex_context_env_vars())
    {
        return false;
    }
    entry
        .get("command")
        .and_then(toml::Value::as_str)
        .map(Path::new)
        .and_then(|path| fs::canonicalize(path).ok())
        .is_some_and(|path| path == connector)
}

fn write_config_doc(path: &Path, config: &ProviderConfig) -> Result<(), RegistrationError> {
    let text = match config {
        ProviderConfig::Json(json) => {
            serde_json::to_string_pretty(json).map_err(|_| RegistrationError::WriteFailed)?
        }
        ProviderConfig::Toml(table) => {
            toml::to_string_pretty(table).map_err(|_| RegistrationError::WriteFailed)?
        }
    };
    write_config_text(path, &text)
}

fn write_config_text(path: &Path, text: &str) -> Result<(), RegistrationError> {
    let parent = path.parent().ok_or(RegistrationError::WriteFailed)?;
    file_security::ensure_private_dir(parent).map_err(|_| RegistrationError::WriteFailed)?;
    if path.exists() {
        file_security::harden_private_path(path).map_err(|_| RegistrationError::WriteFailed)?;
    }
    file_security::atomic_write_private_text_bounded(path, text, MAX_CONFIG_BYTES as usize)
        .map_err(|_| RegistrationError::WriteFailed)
}

fn write_skill(path: &Path) -> Result<(), RegistrationError> {
    let parent = path.parent().ok_or(RegistrationError::WriteFailed)?;
    file_security::ensure_private_dir(parent).map_err(|_| RegistrationError::WriteFailed)?;
    if path.exists() {
        file_security::harden_private_path(path).map_err(|_| RegistrationError::WriteFailed)?;
    }
    file_security::atomic_write_private_text_bounded(path, SKILL_SOURCE, 64 * 1024)
        .map_err(|_| RegistrationError::WriteFailed)
}

/// Publish the embedded Skill as one copy on the shared surface.
///
/// The provider-local artifact is the one byte-verified against this connector;
/// the shared copy deliberately is not, because a single shared file serves
/// every installed connector version and a differing copy is version drift, not
/// a foreign artifact. The publication is secondary, so its failure never fails
/// an approved registration, and it returns the path only when this call
/// created it, so a failed config write can roll it back.
fn publish_shared_skill(path: &Path) -> Option<PathBuf> {
    if path.exists() {
        let _ = write_skill(path);
        return None;
    }
    write_skill(path).ok()?;
    Some(path.to_path_buf())
}

fn plan_digest(
    kind: ProviderConfigKind,
    connector: &Path,
    config_path: &Path,
    shared_skill_path: &Path,
    config_digest: &str,
    skill_digest: &str,
    args: &[String],
) -> Result<String, RegistrationError> {
    let binary = fs::read(connector).map_err(|_| RegistrationError::InvalidConnector)?;
    let mut digest = Sha256::new();
    for arg in args {
        digest.update(arg.as_bytes());
        digest.update([0]);
    }
    for value in [
        ENTRY_SCHEMA.as_bytes(),
        kind.provider_id().as_bytes(),
        SERVER_ID.as_bytes(),
        config_path.to_string_lossy().as_bytes(),
        shared_skill_path.to_string_lossy().as_bytes(),
        config_digest.as_bytes(),
        skill_digest.as_bytes(),
        SKILL_SOURCE.as_bytes(),
        &binary,
    ] {
        digest.update(value);
        digest.update([0]);
    }
    Ok(format!("sha256:{:x}", digest.finalize()))
}

fn digest_bytes(value: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(value))
}

#[cfg(test)]
#[path = "provider_mcp_registration_tests.rs"]
mod tests;
