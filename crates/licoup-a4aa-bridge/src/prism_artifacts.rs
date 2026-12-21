//! Port for a pinned, bounded A4AA snapshot and its canonical ACOP projection.

use crate::OperatorError;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactScope {
    pub session: String,
    pub turn: String,
    pub revision: String,
    pub start: u64,
    pub end: u64,
}

#[derive(Clone, Copy)]
pub struct ReadBounds {
    pub bytes: usize,
    pub row_bytes: usize,
    pub records: usize,
    pub nodes: usize,
}

impl Default for ReadBounds {
    fn default() -> Self {
        Self {
            bytes: 8 * 1024 * 1024,
            row_bytes: 256 * 1024,
            records: 2048,
            nodes: 64,
        }
    }
}

pub struct Snapshot<T> {
    pub scope: ArtifactScope,
    pub bytes_read: usize,
    pub largest_row: usize,
    pub data: T,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyKind {
    User,
    Assistant,
    ToolCall,
    ToolResult,
}

#[derive(Debug, Clone)]
pub struct Record {
    /// Root watermark for this record or the proven spawn of its containing task.
    pub position: u64,
    pub kind: BodyKind,
    /// Only the projected visible body, never a serialized native record.
    pub text: String,
}

pub use acop_usage_core::Coverage as Accounting;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Usage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
}

impl Usage {
    pub fn is_empty(&self) -> bool {
        self.input.is_none()
            && self.output.is_none()
            && self.cache_read.is_none()
            && self.cache_write.is_none()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Counters {
    Delta(Usage),
    Cumulative { baseline: Usage, current: Usage },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeState {
    Running,
    Completed,
    Failed,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    Observed,
    Unverified,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// Snapshot-local identity, deduplicated by codec/store/session or task. Root is 0.
    pub id: u64,
    pub parent: Option<u64>,
    pub label: Option<String>,
    pub state: NodeState,
    pub coverage: Coverage,
    pub usage: Option<Counters>,
    pub accounting: Accounting,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolStepDetail {
    pub title: String,
    pub kind: String,
    pub input: String,
    pub output: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeSessionFacts {
    pub exists: bool,
    pub resumable: bool,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub working_directory: Option<String>,
    pub source_path: Option<String>,
}

/// Implementations must verify pinned identity, read-only non-symlink containment,
/// exact window and descendant evidence, and enforce bounds before materializing
/// any rows. Return Budget instead of incomplete records or an unproven bound.
pub trait ArtifactOps: Send + Sync {
    fn read(
        &self,
        scope: &ArtifactScope,
        node: u64,
        bounds: ReadBounds,
    ) -> Result<Snapshot<Vec<Record>>, OperatorError>;
    fn children(
        &self,
        scope: &ArtifactScope,
        bounds: ReadBounds,
    ) -> Result<Snapshot<Vec<Node>>, OperatorError>;
    fn node_details(
        &self,
        _scope: &ArtifactScope,
        _bounds: ReadBounds,
    ) -> Result<Vec<(u64, ToolStepDetail)>, OperatorError> {
        Ok(Vec::new())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StoreDriver {
    Codex,
    Claude,
    Factory,
    Devin,
    OpenCode,
}

impl StoreDriver {
    const fn agent_id(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude-code",
            Self::Factory => "factory",
            Self::Devin => "devin",
            Self::OpenCode => "opencode",
        }
    }
}

pub struct HostArtifactOps {
    driver: StoreDriver,
    home_override: Option<PathBuf>,
}

impl HostArtifactOps {
    const fn new(driver: StoreDriver) -> Self {
        Self {
            driver,
            home_override: None,
        }
    }

    #[cfg(test)]
    fn with_home(driver: StoreDriver, home: PathBuf) -> Self {
        Self {
            driver,
            home_override: Some(home),
        }
    }

    fn home_dir(&self) -> Result<PathBuf, OperatorError> {
        if let Some(ref h) = self.home_override {
            return Ok(h.clone());
        }
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .ok_or(OperatorError::Unavailable)
    }

    fn xdg_data_dir(&self, home: &Path) -> PathBuf {
        if self.home_override.is_some() {
            return home.join(".local/share");
        }
        std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"))
    }

    fn codex_home(&self, home: &Path) -> PathBuf {
        if self.home_override.is_some() {
            return home.join(".codex");
        }
        std::env::var_os("CODEX_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"))
    }
}

static CODEX_OPS: HostArtifactOps = HostArtifactOps::new(StoreDriver::Codex);
static CLAUDE_OPS: HostArtifactOps = HostArtifactOps::new(StoreDriver::Claude);
static FACTORY_OPS: HostArtifactOps = HostArtifactOps::new(StoreDriver::Factory);
static DEVIN_OPS: HostArtifactOps = HostArtifactOps::new(StoreDriver::Devin);
static OPENCODE_OPS: HostArtifactOps = HostArtifactOps::new(StoreDriver::OpenCode);

fn host_ops_for(agent_id: &str) -> Option<&'static HostArtifactOps> {
    let card = crate::card_for(agent_id)?;
    match card.id {
        "codex" => Some(&CODEX_OPS),
        "claude" => Some(&CLAUDE_OPS),
        "factory" => Some(&FACTORY_OPS),
        "devin" => Some(&DEVIN_OPS),
        "opencode" => Some(&OPENCODE_OPS),
        _ => None,
    }
}

pub fn artifacts_for(agent_id: &str) -> Option<&'static dyn ArtifactOps> {
    host_ops_for(agent_id).map(|ops| ops as &'static dyn ArtifactOps)
}

/// Read the pre-run record count for an existing session before resuming it.
pub fn probe_watermark(agent_id: &str, session_id: &str) -> Option<u64> {
    let ops = host_ops_for(agent_id)?;
    ops.watermark(session_id).ok()
}

/// Capture a pinned `[start..end)` artifact window and content-bound revision.
pub fn capture_window(
    agent_id: &str,
    session_id: &str,
    turn_id: &str,
    start: u64,
) -> Option<ArtifactScope> {
    let ops = host_ops_for(agent_id)?;
    ops.build_window(session_id, turn_id, start, ReadBounds::default())
        .ok()
}

/// Probe a native session store for existence, resumability, and persisted
/// model / reasoning effort / working directory facts.
pub fn inspect_native_session_facts(
    agent_id: &str,
    session_id: &str,
    turn_id: Option<&str>,
) -> Option<NativeSessionFacts> {
    if !valid_session_token(session_id) {
        return None;
    }
    if agent_id.eq_ignore_ascii_case("antigravity") {
        return inspect_antigravity_session_facts(session_id);
    }
    let ops = host_ops_for(agent_id)?;
    let m = ops
        .materialize(session_id, turn_id, ReadBounds::default())
        .ok()?;
    let can_resume = crate::card_for(agent_id).is_some();
    Some(NativeSessionFacts {
        exists: true,
        resumable: can_resume,
        model: m.observed_model,
        reasoning_effort: m.observed_effort,
        working_directory: m.working_directory,
        source_path: m.source_path,
    })
}

fn inspect_antigravity_session_facts(session_id: &str) -> Option<NativeSessionFacts> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)?;
    for app_dir in [".gemini/antigravity", ".gemini/antigravity-cli"] {
        let base = home.join(app_dir);
        let brain = base.join("brain").join(session_id);
        let pb = base.join("conversations").join(format!("{session_id}.pb"));
        if !brain.is_dir() && !pb.is_file() {
            continue;
        }
        let mut observed_model = None;
        let transcript = brain.join(".system_generated/logs/transcript.jsonl");
        if let Ok(raw) = fs::read_to_string(&transcript) {
            for line in raw.lines().rev().take(120) {
                if let Ok(val) = serde_json::from_str::<Value>(line)
                    && val.get("type").and_then(Value::as_str) == Some("PLANNER_RESPONSE")
                    && let Some(m) = val
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    observed_model = Some(m.replace("-tiered-", "-"));
                    break;
                }
            }
        }
        let source_path = if brain.is_dir() {
            Some(brain.display().to_string())
        } else {
            Some(pb.display().to_string())
        };
        return Some(NativeSessionFacts {
            exists: true,
            resumable: true,
            model: observed_model,
            reasoning_effort: None,
            working_directory: None,
            source_path,
        });
    }
    None
}

/// The published A4AA artifact operator for one agent card, when a card exists.
pub fn upstream_artifact_ops(agent_id: &str) -> Option<&'static dyn a4aa::artifact::ArtifactOps> {
    crate::card_for(agent_id).map(|card| card as &'static dyn a4aa::artifact::ArtifactOps)
}

/// Read one host-authorized source through the upstream card operator and
/// project the bounded page into the bridge snapshot.
pub fn read_bounded_source(
    ops: &dyn a4aa::artifact::ArtifactOps,
    scope: &ArtifactScope,
    source: a4aa::artifact::ArtifactSource<'_>,
    bounds: ReadBounds,
) -> Result<Snapshot<Vec<Record>>, OperatorError> {
    if scope.start > scope.end {
        return Err(OperatorError::ScopeDenied);
    }
    let upstream_bounds = a4aa::artifact::ReadBounds {
        max_bytes: bounds.bytes,
        max_row_bytes: bounds.row_bytes,
        max_records: bounds.records,
    };
    let page = ops
        .read(&scope.session, source, upstream_bounds)
        .map_err(map_artifact_error)?;
    if page.session != scope.session {
        return Err(OperatorError::ScopeDenied);
    }
    if page.bytes_read > bounds.bytes {
        return Err(OperatorError::Budget);
    }
    if page.records.len() > bounds.records {
        return Err(OperatorError::Budget);
    }
    if page.records.len() as u64 > scope.end - scope.start {
        return Err(OperatorError::ScopeDenied);
    }
    let mut records = Vec::with_capacity(page.records.len());
    let mut largest_row = 0usize;
    for (index, record) in page.records.iter().enumerate() {
        let row_bytes = serde_json::to_vec(&record.body)
            .map_err(|_| OperatorError::Unavailable)?
            .len();
        if row_bytes > bounds.row_bytes {
            return Err(OperatorError::Budget);
        }
        largest_row = largest_row.max(row_bytes);
        records.push(Record {
            position: scope.start + index as u64,
            kind: map_kind(record.kind),
            text: project_body(record.kind, &record.body),
        });
    }
    Ok(Snapshot {
        scope: scope.clone(),
        bytes_read: page.bytes_read,
        largest_row,
        data: records,
    })
}

fn map_kind(kind: a4aa::artifact::ArtifactKind) -> BodyKind {
    match kind {
        a4aa::artifact::ArtifactKind::User => BodyKind::User,
        a4aa::artifact::ArtifactKind::Assistant => BodyKind::Assistant,
        a4aa::artifact::ArtifactKind::ToolCall => BodyKind::ToolCall,
        a4aa::artifact::ArtifactKind::ToolResult => BodyKind::ToolResult,
    }
}

fn map_artifact_error(error: a4aa::artifact::ArtifactError) -> OperatorError {
    match error {
        a4aa::artifact::ArtifactError::Budget => OperatorError::Budget,
        a4aa::artifact::ArtifactError::Identity => OperatorError::ScopeDenied,
        a4aa::artifact::ArtifactError::Unavailable | a4aa::artifact::ArtifactError::Unsupported => {
            OperatorError::Unavailable
        }
    }
}

struct ChildSessionMaterialized {
    label: Option<String>,
    state: NodeState,
    usage: Option<Usage>,
    records: Vec<Record>,
}

struct ToolStepMaterialized {
    label: String,
    plaintext_title: String,
    kind: String,
    input: String,
    output: Option<String>,
    state: NodeState,
    position: u64,
    text: String,
}

type ProjectedRow = (BodyKind, String, Value);

struct MaterializedSession {
    all_records: Vec<ProjectedRow>,
    root_usage: Option<Usage>,
    root_state: NodeState,
    bytes_read: usize,
    largest_row: usize,
    child_sessions: Vec<ChildSessionMaterialized>,
    explicit_tools: Vec<ToolStepMaterialized>,
    observed_model: Option<String>,
    observed_effort: Option<String>,
    working_directory: Option<String>,
    source_path: Option<String>,
}

fn valid_session_token(id: &str) -> bool {
    !id.trim().is_empty()
        && id.len() <= 256
        && !id
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\'))
}

fn verify_non_symlink_containment(base: &Path, target: &Path) -> Result<PathBuf, OperatorError> {
    let rel = target
        .strip_prefix(base)
        .map_err(|_| OperatorError::ScopeDenied)?;
    let mut cur = base.to_path_buf();
    let mut clean_rel = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => {
                cur.push(part);
                clean_rel.push(part);
                let meta = fs::symlink_metadata(&cur).map_err(|_| OperatorError::Unavailable)?;
                if meta.file_type().is_symlink() {
                    return Err(OperatorError::ScopeDenied);
                }
            }
            _ => return Err(OperatorError::ScopeDenied),
        }
    }
    Ok(clean_rel)
}

fn open_readonly_sqlite(base: &Path, db_path: &Path) -> Result<Connection, OperatorError> {
    let _ = verify_non_symlink_containment(base, db_path)?;
    if !db_path.is_file() {
        return Err(OperatorError::Unavailable);
    }
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| OperatorError::Unavailable)?;
    let _ = conn.busy_timeout(Duration::from_secs(1));
    Ok(conn)
}

fn sum_reported_tokens(items: &[acop_usage_core::ReportedTokens]) -> Option<Usage> {
    let mut input = None::<u64>;
    let mut output = None::<u64>;
    let mut cache_read = None::<u64>;
    let mut cache_write = None::<u64>;
    for item in items {
        if let Some(v) = item.input {
            input = Some(input.unwrap_or(0).saturating_add(v));
        }
        if let Some(v) = item.output {
            output = Some(output.unwrap_or(0).saturating_add(v));
        }
        if let Some(v) = item.cache_read {
            cache_read = Some(cache_read.unwrap_or(0).saturating_add(v));
        }
        if let Some(v) = item.cache_write.filter(|&w| w > 0) {
            cache_write = Some(cache_write.unwrap_or(0).saturating_add(v));
        }
    }
    let usage = Usage {
        input,
        output,
        cache_read,
        cache_write,
    };
    (!usage.is_empty()).then_some(usage)
}

fn compute_window_revision(
    driver: StoreDriver,
    session: &str,
    start: u64,
    end: u64,
    records: &[ProjectedRow],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(driver.agent_id().as_bytes());
    hasher.update([0]);
    hasher.update(session.as_bytes());
    hasher.update([0]);
    hasher.update(start.to_le_bytes());
    hasher.update(end.to_le_bytes());
    for (kind, text, _) in records {
        let tag = match kind {
            BodyKind::User => 1u8,
            BodyKind::Assistant => 2u8,
            BodyKind::ToolCall => 3u8,
            BodyKind::ToolResult => 4u8,
        };
        hasher.update([tag]);
        hasher.update((text.len() as u64).to_le_bytes());
        hasher.update(text.as_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn first_command_hint(raw_cmd: &str) -> Option<String> {
    let mut tokens = raw_cmd
        .lines()
        .find(|l| !l.trim().is_empty())?
        .split_whitespace()
        .filter(|tok| {
            !tok.is_empty()
                && !matches!(*tok, "env" | "command" | "nohup" | "nice")
                && (!tok.contains('=') || tok.starts_with('-'))
        });
    let first = tokens.next()?;
    let base = first
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(first)
        .trim_matches(|c: char| matches!(c, '"' | '\'' | ';' | '&' | '|' | '(' | ')'));
    if base.is_empty() || base.len() > 32 || base.chars().any(char::is_control) {
        return None;
    }
    if matches!(
        base,
        "cargo" | "git" | "npm" | "flutter" | "dart" | "python" | "python3"
    ) && let Some(sub) = tokens.next()
    {
        let clean_sub =
            sub.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_');
        if !clean_sub.is_empty() && clean_sub.len() <= 24 && !sub.starts_with('-') {
            return Some(format!("{base} {clean_sub}"));
        }
    }
    Some(base.to_owned())
}

fn extract_tool_args_object(body: &Value) -> Option<serde_json::Map<String, Value>> {
    for key in ["arguments", "input", "rawInput", "params"] {
        match body.get(key) {
            Some(Value::Object(map)) => return Some(map.clone()),
            Some(Value::String(raw)) if raw.trim_start().starts_with('{') => {
                if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) {
                    return Some(map);
                }
            }
            _ => {}
        }
    }
    None
}

fn format_tool_plaintext_input(body: &Value) -> String {
    if let Some(map) = extract_tool_args_object(body) {
        for cmd_key in ["cmd", "command", "CommandLine"] {
            if let Some(cmd) = map.get(cmd_key).and_then(Value::as_str)
                && !cmd.trim().is_empty()
            {
                return cmd.trim().to_owned();
            }
        }
        if let Ok(pretty) = serde_json::to_string_pretty(&Value::Object(map)) {
            return pretty;
        }
    }
    for key in ["arguments", "input"] {
        if let Some(Value::String(raw)) = body.get(key)
            && !raw.trim().is_empty()
        {
            return raw.trim().to_owned();
        }
    }
    serde_json::to_string_pretty(body).unwrap_or_default()
}

fn summarize_tool_plaintext_title(body: &Value) -> String {
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("tool");
    if let Some(map) = extract_tool_args_object(body) {
        for cmd_key in ["cmd", "command", "CommandLine"] {
            if let Some(cmd) = map.get(cmd_key).and_then(Value::as_str) {
                let first_line = cmd
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or_default()
                    .trim();
                if !first_line.is_empty() {
                    return format!("{name} · {}", truncate_clean_label(first_line, 110));
                }
            }
        }
        for path_key in [
            "file_path",
            "path",
            "Path",
            "TargetFile",
            "directory",
            "cwd",
        ] {
            if let Some(p) = map.get(path_key).and_then(Value::as_str)
                && !p.trim().is_empty()
            {
                return format!("{name} · {}", truncate_clean_label(p.trim(), 110));
            }
        }
        for q_key in ["query", "pattern", "search", "url"] {
            if let Some(q) = map.get(q_key).and_then(Value::as_str)
                && !q.trim().is_empty()
            {
                return format!("{name} · {}", truncate_clean_label(q.trim(), 110));
            }
        }
    }
    for key in ["arguments", "input"] {
        if let Some(Value::String(raw)) = body.get(key)
            && !raw.trim().is_empty()
        {
            return format!("{name} · {}", truncate_clean_label(raw.trim(), 110));
        }
    }
    name.to_owned()
}

fn summarize_tool_call_label(body: &Value) -> String {
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("tool");
    if let Some(map) = extract_tool_args_object(body) {
        for cmd_key in ["cmd", "command", "CommandLine"] {
            if let Some(cmd) = map.get(cmd_key).and_then(Value::as_str)
                && let Some(hint) = first_command_hint(cmd)
            {
                return format!("{name} · {hint}");
            }
        }
        for path_key in ["file_path", "path", "Path", "TargetFile"] {
            if let Some(p) = map.get(path_key).and_then(Value::as_str) {
                let base = p.trim().rsplit(['/', '\\']).next().unwrap_or(p.trim());
                if !base.is_empty() {
                    return format!("{name} · {}", truncate_clean_label(base, 48));
                }
            }
        }
        for q_key in ["query", "pattern"] {
            if let Some(q) = map.get(q_key).and_then(Value::as_str)
                && !q.trim().is_empty()
            {
                return format!("{name} · {}", truncate_clean_label(q.trim(), 48));
            }
        }
    }
    format!("Tool · {name}")
}

fn truncate_clean_label(raw: &str, max_chars: usize) -> String {
    let single: String = raw
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = single.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_owned()
    } else {
        let mut out: String = trimmed.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

struct CodexExtraFacts {
    usage: Option<Usage>,
    state: NodeState,
    subagent_label: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    cwd: Option<String>,
}

fn scan_codex_rollout_extras(
    path: &Path,
    turn_id: Option<&str>,
    bounds: ReadBounds,
) -> Result<CodexExtraFacts, OperatorError> {
    let file = File::open(path).map_err(|_| OperatorError::Unavailable)?;
    let size = file
        .metadata()
        .map_err(|_| OperatorError::Unavailable)?
        .len();
    if size > bounds.bytes as u64 {
        return Err(OperatorError::Budget);
    }
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut read_total = 0usize;
    let mut all_usages = Vec::<Usage>::new();
    let mut turn_usages = Vec::<Usage>::new();
    let mut state = NodeState::Completed;
    let mut subagent_label = None;
    let mut observed_model = None;
    let mut observed_effort = None;
    let mut observed_cwd = None;
    let wanted_turn = turn_id.map(str::trim).filter(|s| !s.is_empty());

    loop {
        line.clear();
        let n = reader
            .read_until(b'\n', &mut line)
            .map_err(|_| OperatorError::Unavailable)?;
        if n == 0 {
            break;
        }
        if n > bounds.row_bytes {
            return Err(OperatorError::Budget);
        }
        read_total = read_total.saturating_add(n);
        if read_total > bounds.bytes {
            return Err(OperatorError::Budget);
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(row) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        match row.get("type").and_then(Value::as_str) {
            Some("session_meta") => {
                let payload = &row["payload"];
                if let Some(cwd) = payload
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    observed_cwd = Some(cwd.to_owned());
                }
                for key in ["agent_nickname", "agentNickname", "agent_role", "agentRole"] {
                    if let Some(role) = payload
                        .pointer(&format!("/source/subagent/thread_spawn/{key}"))
                        .or_else(|| payload.pointer(&format!("/source/subagent/threadSpawn/{key}")))
                        .or_else(|| payload.get(key))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        subagent_label =
                            Some(format!("Subagent · {}", truncate_clean_label(role, 40)));
                        break;
                    }
                }
            }
            Some("turn_context") => {
                let payload = &row["payload"];
                if let Some(m) = payload
                    .get("model")
                    .or_else(|| payload.pointer("/collaboration_mode/settings/model"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    observed_model = Some(m.to_owned());
                }
                if let Some(e) = payload
                    .get("effort")
                    .or_else(|| payload.get("reasoning_effort"))
                    .or_else(|| payload.pointer("/collaboration_mode/settings/reasoning_effort"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    observed_effort = Some(e.to_owned());
                }
                if let Some(cwd) = payload
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    observed_cwd = Some(cwd.to_owned());
                }
            }
            Some("event_msg") => {
                match row
                    .get("payload")
                    .and_then(|p| p.get("type"))
                    .and_then(Value::as_str)
                {
                    Some("task_started") => state = NodeState::Running,
                    Some("task_complete" | "turn_completed") => state = NodeState::Completed,
                    Some("task_cancelled" | "turn_aborted" | "turn_cancelled") => {
                        state = NodeState::Failed
                    }
                    _ => {}
                }
            }
            Some("token_usage_record") => {
                let payload = &row["payload"];
                let u = &payload["usage"];
                if u.is_object() {
                    let item = Usage {
                        input: u.get("input_tokens").and_then(Value::as_u64),
                        output: u.get("output_tokens").and_then(Value::as_u64),
                        cache_read: u.get("cached_input_tokens").and_then(Value::as_u64),
                        cache_write: u
                            .get("cache_write_input_tokens")
                            .and_then(Value::as_u64)
                            .filter(|&w| w > 0),
                    };
                    if !item.is_empty() {
                        if let Some(target_turn) = wanted_turn
                            && payload.get("turn_id").and_then(Value::as_str) == Some(target_turn)
                        {
                            turn_usages.push(item);
                        }
                        all_usages.push(item);
                    }
                }
            }
            _ => {}
        }
    }

    let chosen = if !turn_usages.is_empty() {
        &turn_usages
    } else {
        &all_usages
    };
    let mut sum = Usage::default();
    for item in chosen {
        if let Some(v) = item.input {
            sum.input = Some(sum.input.unwrap_or(0).saturating_add(v));
        }
        if let Some(v) = item.output {
            sum.output = Some(sum.output.unwrap_or(0).saturating_add(v));
        }
        if let Some(v) = item.cache_read {
            sum.cache_read = Some(sum.cache_read.unwrap_or(0).saturating_add(v));
        }
        if let Some(v) = item.cache_write {
            sum.cache_write = Some(sum.cache_write.unwrap_or(0).saturating_add(v));
        }
    }
    Ok(CodexExtraFacts {
        usage: (!sum.is_empty()).then_some(sum),
        state,
        subagent_label,
        model: observed_model,
        effort: observed_effort,
        cwd: observed_cwd,
    })
}

fn find_codex_rollout_in_sessions_dir(sessions_dir: &Path, session_id: &str) -> Option<PathBuf> {
    let suffix = format!("{session_id}.jsonl");
    let mut years: Vec<PathBuf> = fs::read_dir(sessions_dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    years.sort();
    years.reverse();
    for year in years {
        let mut months: Vec<PathBuf> = fs::read_dir(&year)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_dir())
            .collect();
        months.sort();
        months.reverse();
        for month in months {
            let mut days: Vec<PathBuf> = fs::read_dir(&month)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_dir())
                .collect();
            days.sort();
            days.reverse();
            for day in days {
                for entry in fs::read_dir(&day).ok().into_iter().flatten().flatten() {
                    let path = entry.path();
                    if path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|name| name.ends_with(&suffix))
                    {
                        return Some(path);
                    }
                }
            }
        }
    }
    None
}

fn newest_codex_state_db(codex_home: &Path) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = fs::read_dir(codex_home)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("state_") && n.ends_with(".sqlite"))
        })
        .collect();
    candidates.sort();
    candidates.pop()
}

fn find_codex_session_and_children(
    codex_home: &Path,
    session_id: &str,
    max_children: usize,
) -> Result<(PathBuf, Vec<(String, PathBuf)>), OperatorError> {
    let sessions_dir = codex_home.join("sessions");
    let mut root_path = None;
    let mut child_ids = Vec::<String>::new();

    if let Some(state_db) = newest_codex_state_db(codex_home)
        && let Ok(conn) = open_readonly_sqlite(codex_home, &state_db)
    {
        if let Ok(Some(path_str)) = conn
            .query_row(
                "SELECT rollout_path FROM threads WHERE id = ?1 LIMIT 1",
                [session_id],
                |r| r.get::<_, String>(0),
            )
            .optional()
        {
            let candidate = PathBuf::from(path_str);
            if candidate.starts_with(&sessions_dir) && candidate.is_file() {
                root_path = Some(candidate);
            }
        }
        if let Ok(mut stmt) = conn.prepare(
            "SELECT child_thread_id FROM thread_spawn_edges WHERE parent_thread_id = ?1 LIMIT ?2",
        ) && let Ok(rows) = stmt
            .query_map(rusqlite::params![session_id, max_children as i64], |r| {
                r.get::<_, String>(0)
            })
        {
            for id in rows.flatten() {
                if valid_session_token(&id) && id != session_id && !child_ids.contains(&id) {
                    child_ids.push(id);
                }
            }
        }
    }

    let root = match root_path {
        Some(p) => p,
        None => find_codex_rollout_in_sessions_dir(&sessions_dir, session_id)
            .ok_or(OperatorError::Unavailable)?,
    };
    let _ = verify_non_symlink_containment(&sessions_dir, &root)?;

    let mut children = Vec::new();
    for cid in &child_ids {
        if let Some(cpath) = find_codex_rollout_in_sessions_dir(&sessions_dir, cid)
            && verify_non_symlink_containment(&sessions_dir, &cpath).is_ok()
        {
            children.push((cid.clone(), cpath));
        }
    }
    // Also inspect sibling rollouts in the same day directory for unindexed spawns.
    if children.len() < max_children
        && let Some(day_dir) = root.parent()
        && let Ok(entries) = fs::read_dir(day_dir)
    {
        for entry in entries.flatten() {
            if children.len() >= max_children {
                break;
            }
            let path = entry.path();
            if path == root || path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            if verify_non_symlink_containment(&sessions_dir, &path).is_err() {
                continue;
            }
            let Ok(file) = File::open(&path) else {
                continue;
            };
            let mut reader = BufReader::new(file);
            let mut first_line = String::new();
            if reader
                .read_line(&mut first_line)
                .ok()
                .filter(|&n| n > 0 && n <= 65536)
                .is_none()
            {
                continue;
            }
            let Ok(header) = serde_json::from_str::<Value>(&first_line) else {
                continue;
            };
            if header.get("type").and_then(Value::as_str) != Some("session_meta") {
                continue;
            }
            let Some(cid) = header
                .pointer("/payload/id")
                .and_then(Value::as_str)
                .filter(|id| valid_session_token(id) && *id != session_id)
            else {
                continue;
            };
            if children.iter().any(|(existing, _)| existing == cid) {
                continue;
            }
            let source = &header["payload"]["source"]["subagent"];
            let mut matches_parent = false;
            for spawn in [source.get("thread_spawn"), source.get("threadSpawn")]
                .into_iter()
                .flatten()
            {
                for key in [
                    "parent_thread_id",
                    "parentThreadId",
                    "parent_session_id",
                    "parentSessionId",
                ] {
                    if spawn.get(key).and_then(Value::as_str) == Some(session_id) {
                        matches_parent = true;
                    }
                }
            }
            if matches_parent {
                children.push((cid.to_owned(), path));
            }
        }
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));
    Ok((root, children))
}

fn read_claude_subagent_label(jsonl_path: &Path) -> Option<String> {
    let stem = jsonl_path.file_stem()?.to_str()?;
    let meta_path = jsonl_path.with_file_name(format!("{stem}.meta.json"));
    let meta = fs::symlink_metadata(&meta_path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 65536 {
        return None;
    }
    let bytes = fs::read(&meta_path).ok()?;
    let val = serde_json::from_slice::<Value>(&bytes).ok()?;
    let desc = val
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let agent_type = val
        .get("agentType")
        .or_else(|| val.get("agent_type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match (agent_type, desc) {
        (Some(t), Some(d)) => Some(truncate_clean_label(&format!("{t} · {d}"), 72)),
        (None, Some(d)) => Some(truncate_clean_label(d, 72)),
        (Some(t), None) => Some(format!("Subagent · {}", truncate_clean_label(t, 48))),
        (None, None) => None,
    }
}

impl HostArtifactOps {
    fn materialize(
        &self,
        session_id: &str,
        turn_id: Option<&str>,
        bounds: ReadBounds,
    ) -> Result<MaterializedSession, OperatorError> {
        if !valid_session_token(session_id) {
            return Err(OperatorError::ScopeDenied);
        }
        let upstream =
            upstream_artifact_ops(self.driver.agent_id()).ok_or(OperatorError::Unavailable)?;
        let upstream_bounds = a4aa::artifact::ReadBounds {
            max_bytes: bounds.bytes,
            max_row_bytes: bounds.row_bytes,
            max_records: bounds.records,
        };
        let home = self.home_dir()?;

        match self.driver {
            StoreDriver::Codex => {
                let codex_home = self.codex_home(&home);
                let sessions_dir = codex_home.join("sessions");
                let max_children = bounds.nodes.saturating_sub(1);
                let (root_path, child_paths) =
                    find_codex_session_and_children(&codex_home, session_id, max_children)?;
                let relative = verify_non_symlink_containment(&sessions_dir, &root_path)?;
                let mut file = File::open(&root_path).map_err(|_| OperatorError::Unavailable)?;
                let size = file
                    .metadata()
                    .map_err(|_| OperatorError::Unavailable)?
                    .len();
                let page = upstream
                    .read(
                        session_id,
                        a4aa::artifact::ArtifactSource::Transcript {
                            reader: &mut file,
                            size,
                            relative: &relative,
                        },
                        upstream_bounds,
                    )
                    .map_err(map_artifact_error)?;
                let extras = scan_codex_rollout_extras(&root_path, turn_id, bounds)?;
                let (all_records, largest_row) = project_raw_records(&page.records, bounds)?;
                let root_usage = extras.usage.or_else(|| sum_reported_tokens(&page.usage));

                let mut child_sessions = Vec::new();
                for (cid, cpath) in child_paths {
                    let Ok(crel) = verify_non_symlink_containment(&sessions_dir, &cpath) else {
                        continue;
                    };
                    let Ok(mut cfile) = File::open(&cpath) else {
                        continue;
                    };
                    let Ok(cmeta) = cfile.metadata() else {
                        continue;
                    };
                    let Ok(cpage) = upstream.read(
                        &cid,
                        a4aa::artifact::ArtifactSource::Transcript {
                            reader: &mut cfile,
                            size: cmeta.len(),
                            relative: &crel,
                        },
                        upstream_bounds,
                    ) else {
                        continue;
                    };
                    if cpage
                        .parent
                        .as_ref()
                        .is_none_or(|edge| edge.parent != session_id)
                    {
                        continue;
                    }
                    let Ok(cextras) = scan_codex_rollout_extras(&cpath, None, bounds) else {
                        continue;
                    };
                    let Ok((crecords_raw, _)) = project_raw_records(&cpage.records, bounds) else {
                        continue;
                    };
                    let crecords = crecords_raw
                        .into_iter()
                        .enumerate()
                        .map(|(i, (kind, text, _))| Record {
                            position: i as u64,
                            kind,
                            text,
                        })
                        .collect();
                    child_sessions.push(ChildSessionMaterialized {
                        label: cextras.subagent_label,
                        state: cextras.state,
                        usage: cextras.usage.or_else(|| sum_reported_tokens(&cpage.usage)),
                        records: crecords,
                    });
                }

                Ok(MaterializedSession {
                    all_records,
                    root_usage,
                    root_state: extras.state,
                    bytes_read: page.bytes_read,
                    largest_row,
                    child_sessions,
                    explicit_tools: Vec::new(),
                    observed_model: extras.model,
                    observed_effort: extras.effort,
                    working_directory: extras.cwd,
                    source_path: Some(root_path.to_string_lossy().into_owned()),
                })
            }
            StoreDriver::Claude => {
                let projects_dir = home.join(".claude/projects");
                let file_name = format!("{session_id}.jsonl");
                let mut found = None;
                for entry in fs::read_dir(&projects_dir)
                    .map_err(|_| OperatorError::Unavailable)?
                    .flatten()
                {
                    let proj = entry.path();
                    let candidate = proj.join(&file_name);
                    if candidate.exists() {
                        let rel = verify_non_symlink_containment(&projects_dir, &candidate)?;
                        found = Some((proj, candidate, rel));
                        break;
                    }
                }
                let (proj_dir, root_path, relative) = found.ok_or(OperatorError::Unavailable)?;
                let mut file = File::open(&root_path).map_err(|_| OperatorError::Unavailable)?;
                let size = file
                    .metadata()
                    .map_err(|_| OperatorError::Unavailable)?
                    .len();
                let page = upstream
                    .read(
                        session_id,
                        a4aa::artifact::ArtifactSource::Transcript {
                            reader: &mut file,
                            size,
                            relative: &relative,
                        },
                        upstream_bounds,
                    )
                    .map_err(map_artifact_error)?;
                let (all_records, largest_row) = project_raw_records(&page.records, bounds)?;
                let root_usage = sum_reported_tokens(&page.usage);

                let mut child_sessions = Vec::new();
                let subagents_dir = proj_dir.join(session_id).join("subagents");
                if subagents_dir.is_dir()
                    && verify_non_symlink_containment(&projects_dir, &subagents_dir).is_ok()
                    && let Ok(entries) = fs::read_dir(&subagents_dir)
                {
                    let mut sub_files: Vec<PathBuf> = entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| {
                            p.extension().and_then(|e| e.to_str()) == Some("jsonl")
                                && p.file_stem().and_then(|s| s.to_str()).is_some_and(|s| {
                                    s.starts_with("agent-") && !s.ends_with(".meta")
                                })
                        })
                        .collect();
                    sub_files.sort();
                    for cpath in sub_files.into_iter().take(bounds.nodes.saturating_sub(1)) {
                        let Ok(crel) = verify_non_symlink_containment(&projects_dir, &cpath) else {
                            continue;
                        };
                        let Some(cid) = cpath.file_stem().and_then(|s| s.to_str()) else {
                            continue;
                        };
                        let Ok(mut cfile) = File::open(&cpath) else {
                            continue;
                        };
                        let Ok(cmeta) = cfile.metadata() else {
                            continue;
                        };
                        let Ok(cpage) = upstream.read(
                            cid,
                            a4aa::artifact::ArtifactSource::Transcript {
                                reader: &mut cfile,
                                size: cmeta.len(),
                                relative: &crel,
                            },
                            upstream_bounds,
                        ) else {
                            continue;
                        };
                        if cpage
                            .parent
                            .as_ref()
                            .is_none_or(|edge| edge.parent != session_id)
                        {
                            continue;
                        }
                        let Ok((crecords_raw, _)) = project_raw_records(&cpage.records, bounds)
                        else {
                            continue;
                        };
                        let crecords = crecords_raw
                            .into_iter()
                            .enumerate()
                            .map(|(i, (kind, text, _))| Record {
                                position: i as u64,
                                kind,
                                text,
                            })
                            .collect();
                        child_sessions.push(ChildSessionMaterialized {
                            label: read_claude_subagent_label(&cpath),
                            state: NodeState::Completed,
                            usage: sum_reported_tokens(&cpage.usage),
                            records: crecords,
                        });
                    }
                }

                let (claude_model, claude_cwd) = scan_jsonl_model_and_cwd(&root_path, bounds);
                Ok(MaterializedSession {
                    all_records,
                    root_usage,
                    root_state: NodeState::Completed,
                    bytes_read: page.bytes_read,
                    largest_row,
                    child_sessions,
                    explicit_tools: Vec::new(),
                    observed_model: claude_model,
                    observed_effort: None,
                    working_directory: claude_cwd,
                    source_path: Some(root_path.to_string_lossy().into_owned()),
                })
            }
            StoreDriver::Factory => {
                let sessions_dir = home.join(".factory/sessions");
                let file_name = format!("{session_id}.jsonl");
                let direct = sessions_dir.join(&file_name);
                let root_path = if direct.exists() {
                    direct
                } else {
                    let mut nested = None;
                    if let Ok(entries) = fs::read_dir(&sessions_dir) {
                        for entry in entries.flatten() {
                            let candidate = entry.path().join(&file_name);
                            if candidate.exists() {
                                nested = Some(candidate);
                                break;
                            }
                        }
                    }
                    nested.ok_or(OperatorError::Unavailable)?
                };
                let relative = verify_non_symlink_containment(&sessions_dir, &root_path)?;
                let mut file = File::open(&root_path).map_err(|_| OperatorError::Unavailable)?;
                let size = file
                    .metadata()
                    .map_err(|_| OperatorError::Unavailable)?
                    .len();
                let page = upstream
                    .read(
                        session_id,
                        a4aa::artifact::ArtifactSource::Transcript {
                            reader: &mut file,
                            size,
                            relative: &relative,
                        },
                        upstream_bounds,
                    )
                    .map_err(map_artifact_error)?;
                let (all_records, largest_row) = project_raw_records(&page.records, bounds)?;
                let (factory_model, factory_cwd) = scan_jsonl_model_and_cwd(&root_path, bounds);
                Ok(MaterializedSession {
                    all_records,
                    root_usage: sum_reported_tokens(&page.usage),
                    root_state: NodeState::Completed,
                    bytes_read: page.bytes_read,
                    largest_row,
                    child_sessions: Vec::new(),
                    explicit_tools: Vec::new(),
                    observed_model: factory_model,
                    observed_effort: None,
                    working_directory: factory_cwd,
                    source_path: Some(root_path.to_string_lossy().into_owned()),
                })
            }
            StoreDriver::Devin => {
                let xdg = self.xdg_data_dir(&home);
                let candidates = [
                    (xdg.clone(), xdg.join("devin/cli/sessions.db")),
                    (
                        home.clone(),
                        home.join(".local/share/devin/cli/sessions.db"),
                    ),
                ];
                let mut conn_opt = None;
                for (base, db_path) in &candidates {
                    if db_path.exists() {
                        conn_opt = Some(open_readonly_sqlite(base, db_path)?);
                        break;
                    }
                }
                let mut conn = conn_opt.ok_or(OperatorError::Unavailable)?;
                let page = upstream
                    .read(
                        session_id,
                        a4aa::artifact::ArtifactSource::Database(&mut conn),
                        upstream_bounds,
                    )
                    .map_err(map_artifact_error)?;
                let (all_records, largest_row) = project_raw_records(&page.records, bounds)?;

                let mut child_sessions = Vec::new();
                if let Ok(mut stmt) = conn.prepare(
                    "SELECT substr(agent_id, 1, 128) FROM subagent_heads WHERE session_id = ?1 ORDER BY updated_at ASC LIMIT ?2",
                ) && let Ok(rows) =
                    stmt.query_map(rusqlite::params![session_id, bounds.nodes as i64], |r| {
                        r.get::<_, String>(0)
                    })
                {
                    for agent in rows.flatten() {
                        let clean = truncate_clean_label(&agent, 48);
                        if !clean.is_empty() {
                            child_sessions.push(ChildSessionMaterialized {
                                label: Some(format!("Subagent · {clean}")),
                                state: NodeState::Completed,
                                usage: None,
                                records: Vec::new(),
                            });
                        }
                    }
                }

                let mut explicit_tools = Vec::new();
                if let Ok(mut stmt) = conn.prepare(
                    "SELECT substr(COALESCE(tool_call_json,''), 1, 32768), substr(COALESCE(tool_call_update_json,''), 1, 65536)
                     FROM tool_call_state
                     WHERE session_id = ?1
                     ORDER BY rowid ASC
                     LIMIT ?2",
                ) && let Ok(rows) =
                    stmt.query_map(rusqlite::params![session_id, bounds.nodes as i64], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                {
                    let anchor_pos = all_records.len().saturating_sub(1) as u64;
                    for (call_raw, update_raw) in rows.flatten() {
                        let call_val = serde_json::from_str::<Value>(&call_raw).ok();
                        let update_val = serde_json::from_str::<Value>(&update_raw).ok();
                        let raw_title = call_val
                            .as_ref()
                            .and_then(|v| v.get("title").and_then(Value::as_str))
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        let tool_name = update_val
                            .as_ref()
                            .and_then(|v| {
                                v.pointer("/_meta/cognition.ai~1inferenceToolName")
                                    .and_then(Value::as_str)
                            })
                            .or_else(|| {
                                call_val
                                    .as_ref()
                                    .and_then(|v| v.get("kind").and_then(Value::as_str))
                            })
                            .unwrap_or("tool");
                        let title = raw_title
                            .as_deref()
                            .map(|s| truncate_clean_label(s, 72))
                            .unwrap_or_else(|| format!("Tool · {}", truncate_clean_label(tool_name, 32)));
                        let plaintext_title = raw_title
                            .clone()
                            .unwrap_or_else(|| title.clone());
                        let input = call_val
                            .as_ref()
                            .and_then(|v| v.get("rawInput"))
                            .filter(|v| !v.is_null())
                            .and_then(|v| serde_json::to_string_pretty(v).ok())
                            .or_else(|| {
                                call_val
                                    .as_ref()
                                    .and_then(|v| v.get("locations"))
                                    .filter(|v| !v.is_null())
                                    .and_then(|v| serde_json::to_string_pretty(v).ok())
                            })
                            .unwrap_or_else(|| plaintext_title.clone());
                        let output = update_val.as_ref().and_then(extract_devin_tool_output);
                        let state = match update_val
                            .as_ref()
                            .and_then(|v| v.get("status").and_then(Value::as_str))
                        {
                            Some("failed" | "error") => NodeState::Failed,
                            Some("in_progress" | "running" | "pending") => NodeState::Running,
                            Some(_) => NodeState::Completed,
                            None => NodeState::Completed,
                        };
                        explicit_tools.push(ToolStepMaterialized {
                            text: if let Some(ref out) = output {
                                format!("{plaintext_title}\n{input}\n---\n{out}")
                            } else {
                                format!("{plaintext_title}\n{input}")
                            },
                            label: title,
                            plaintext_title,
                            kind: tool_name.to_owned(),
                            input,
                            output,
                            state,
                            position: anchor_pos,
                        });
                    }
                }

                let devin_model = conn
                    .query_row(
                        "SELECT chat_message FROM message_nodes WHERE session_id = ?1 ORDER BY node_id DESC LIMIT 10",
                        [session_id],
                        |r| r.get::<_, String>(0),
                    )
                    .ok()
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                    .and_then(|v| {
                        v.get("model")
                            .or_else(|| v.get("model_id"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    });

                Ok(MaterializedSession {
                    all_records,
                    root_usage: sum_reported_tokens(&page.usage),
                    root_state: NodeState::Completed,
                    bytes_read: page.bytes_read,
                    largest_row,
                    child_sessions,
                    explicit_tools,
                    observed_model: devin_model,
                    observed_effort: None,
                    working_directory: None,
                    source_path: None,
                })
            }
            StoreDriver::OpenCode => {
                let xdg = self.xdg_data_dir(&home);
                let candidates = [
                    (xdg.clone(), xdg.join("opencode/opencode.db")),
                    (home.clone(), home.join(".local/share/opencode/opencode.db")),
                ];
                let mut conn_opt = None;
                for (base, db_path) in &candidates {
                    if db_path.exists() {
                        conn_opt = Some(open_readonly_sqlite(base, db_path)?);
                        break;
                    }
                }
                let mut conn = conn_opt.ok_or(OperatorError::Unavailable)?;
                let page = upstream
                    .read(
                        session_id,
                        a4aa::artifact::ArtifactSource::Database(&mut conn),
                        upstream_bounds,
                    )
                    .map_err(map_artifact_error)?;
                let (all_records, largest_row) = project_raw_records(&page.records, bounds)?;

                let mut child_sessions = Vec::new();
                let mut child_ids = Vec::<(String, Option<String>)>::new();
                if let Ok(mut stmt) = conn.prepare(
                    "SELECT substr(id, 1, 256), substr(COALESCE(title,''), 1, 128) FROM session WHERE parent_id = ?1 ORDER BY time_created ASC, id ASC LIMIT ?2",
                ) && let Ok(rows) =
                    stmt.query_map(rusqlite::params![session_id, bounds.nodes as i64], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                {
                    for (cid, title) in rows.flatten() {
                        if valid_session_token(&cid) && cid != session_id {
                            let label = (!title.trim().is_empty())
                                .then(|| truncate_clean_label(&title, 64));
                            child_ids.push((cid, label));
                        }
                    }
                }
                for (cid, label) in child_ids {
                    if let Ok(cpage) = upstream.read(
                        &cid,
                        a4aa::artifact::ArtifactSource::Database(&mut conn),
                        upstream_bounds,
                    ) && cpage
                        .parent
                        .as_ref()
                        .is_some_and(|e| e.parent == session_id)
                        && let Ok((crecords_raw, _)) = project_raw_records(&cpage.records, bounds)
                    {
                        let crecords = crecords_raw
                            .into_iter()
                            .enumerate()
                            .map(|(i, (kind, text, _))| Record {
                                position: i as u64,
                                kind,
                                text,
                            })
                            .collect();
                        child_sessions.push(ChildSessionMaterialized {
                            label,
                            state: NodeState::Completed,
                            usage: sum_reported_tokens(&cpage.usage),
                            records: crecords,
                        });
                    }
                }

                let opencode_model = conn
                    .query_row(
                        "SELECT data FROM message WHERE session_id = ?1 ORDER BY time_created DESC LIMIT 1",
                        [session_id],
                        |r| r.get::<_, String>(0),
                    )
                    .ok()
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                    .and_then(|v| {
                        v.get("modelID")
                            .or_else(|| v.pointer("/model/modelID"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    });

                Ok(MaterializedSession {
                    all_records,
                    root_usage: sum_reported_tokens(&page.usage),
                    root_state: NodeState::Completed,
                    bytes_read: page.bytes_read,
                    largest_row,
                    child_sessions,
                    explicit_tools: Vec::new(),
                    observed_model: opencode_model,
                    observed_effort: None,
                    working_directory: None,
                    source_path: None,
                })
            }
        }
    }

    fn watermark(&self, session_id: &str) -> Result<u64, OperatorError> {
        let m = self.materialize(session_id, None, ReadBounds::default())?;
        Ok(m.all_records.len() as u64)
    }

    fn build_window(
        &self,
        session_id: &str,
        turn_id: &str,
        start: u64,
        bounds: ReadBounds,
    ) -> Result<ArtifactScope, OperatorError> {
        let m = self.materialize(session_id, Some(turn_id), bounds)?;
        let total = m.all_records.len() as u64;
        let clamped_start = start.min(total);
        let slice = &m.all_records[clamped_start as usize..total as usize];
        let revision =
            compute_window_revision(self.driver, session_id, clamped_start, total, slice);
        Ok(ArtifactScope {
            session: session_id.to_owned(),
            turn: turn_id.to_owned(),
            revision,
            start: clamped_start,
            end: total,
        })
    }

    fn verified_slice<'a>(
        &self,
        scope: &ArtifactScope,
        m: &'a MaterializedSession,
    ) -> Result<&'a [ProjectedRow], OperatorError> {
        if scope.start > scope.end {
            return Err(OperatorError::ScopeDenied);
        }
        if scope.end > m.all_records.len() as u64 {
            return Err(OperatorError::RevisionMismatch);
        }
        let slice = &m.all_records[scope.start as usize..scope.end as usize];
        let actual_rev =
            compute_window_revision(self.driver, &scope.session, scope.start, scope.end, slice);
        if actual_rev != scope.revision {
            return Err(OperatorError::RevisionMismatch);
        }
        Ok(slice)
    }
}

fn project_raw_records(
    records: &[a4aa::artifact::ArtifactRecord],
    bounds: ReadBounds,
) -> Result<(Vec<ProjectedRow>, usize), OperatorError> {
    if records.len() > bounds.records {
        return Err(OperatorError::Budget);
    }
    let mut out = Vec::with_capacity(records.len());
    let mut largest_row = 0usize;
    for record in records {
        let row_bytes = serde_json::to_vec(&record.body)
            .map_err(|_| OperatorError::Unavailable)?
            .len();
        if row_bytes > bounds.row_bytes {
            return Err(OperatorError::Budget);
        }
        largest_row = largest_row.max(row_bytes);
        out.push((
            map_kind(record.kind),
            project_body(record.kind, &record.body),
            record.body.clone(),
        ));
    }
    Ok((out, largest_row))
}

impl ArtifactOps for HostArtifactOps {
    fn read(
        &self,
        scope: &ArtifactScope,
        node: u64,
        bounds: ReadBounds,
    ) -> Result<Snapshot<Vec<Record>>, OperatorError> {
        let m = self.materialize(&scope.session, Some(&scope.turn), bounds)?;
        let slice = self.verified_slice(scope, &m)?;
        let tool_steps = collect_tool_steps(scope, slice, &m.explicit_tools);

        let data = if node == 0 {
            slice
                .iter()
                .enumerate()
                .map(|(offset, (kind, text, _))| Record {
                    position: scope.start + offset as u64,
                    kind: *kind,
                    text: text.clone(),
                })
                .collect()
        } else {
            let sub_idx = (node - 1) as usize;
            if sub_idx < m.child_sessions.len() {
                if scope.start >= scope.end {
                    return Err(OperatorError::ScopeDenied);
                }
                let anchor = scope.start;
                m.child_sessions[sub_idx]
                    .records
                    .iter()
                    .map(|r| Record {
                        position: anchor,
                        kind: r.kind,
                        text: r.text.clone(),
                    })
                    .collect()
            } else {
                let tool_idx = sub_idx - m.child_sessions.len();
                let Some(tool) = tool_steps.get(tool_idx) else {
                    return Err(OperatorError::ScopeDenied);
                };
                if !(scope.start..scope.end).contains(&tool.position) {
                    return Err(OperatorError::ScopeDenied);
                }
                vec![Record {
                    position: tool.position,
                    kind: BodyKind::ToolCall,
                    text: tool.text.clone(),
                }]
            }
        };

        Ok(Snapshot {
            scope: scope.clone(),
            bytes_read: m.bytes_read,
            largest_row: m.largest_row,
            data,
        })
    }

    fn children(
        &self,
        scope: &ArtifactScope,
        bounds: ReadBounds,
    ) -> Result<Snapshot<Vec<Node>>, OperatorError> {
        if bounds.nodes == 0 {
            return Err(OperatorError::Budget);
        }
        let m = self.materialize(&scope.session, Some(&scope.turn), bounds)?;
        let slice = self.verified_slice(scope, &m)?;
        let tool_steps = collect_tool_steps(scope, slice, &m.explicit_tools);

        let mut nodes = Vec::new();
        nodes.push(Node {
            id: 0,
            parent: None,
            label: None,
            state: m.root_state,
            coverage: Coverage::Observed,
            usage: m.root_usage.map(Counters::Delta),
            accounting: Accounting::Included,
        });

        let mut next_id = 1u64;
        for child in &m.child_sessions {
            if nodes.len() >= bounds.nodes {
                break;
            }
            nodes.push(Node {
                id: next_id,
                parent: Some(0),
                label: child.label.clone(),
                state: child.state,
                coverage: Coverage::Observed,
                usage: child.usage.map(Counters::Delta),
                accounting: Accounting::Additional,
            });
            next_id += 1;
        }
        for tool in &tool_steps {
            if nodes.len() >= bounds.nodes {
                break;
            }
            nodes.push(Node {
                id: next_id,
                parent: Some(0),
                label: Some(tool.label.clone()),
                state: tool.state,
                coverage: Coverage::Observed,
                usage: None,
                accounting: Accounting::Included,
            });
            next_id += 1;
        }

        Ok(Snapshot {
            scope: scope.clone(),
            bytes_read: m.bytes_read,
            largest_row: m.largest_row,
            data: nodes,
        })
    }

    fn node_details(
        &self,
        scope: &ArtifactScope,
        bounds: ReadBounds,
    ) -> Result<Vec<(u64, ToolStepDetail)>, OperatorError> {
        let m = self.materialize(&scope.session, Some(&scope.turn), bounds)?;
        let slice = self.verified_slice(scope, &m)?;
        let tool_steps = collect_tool_steps(scope, slice, &m.explicit_tools);
        let mut details = Vec::new();
        let mut next_id = 1u64;
        for child in &m.child_sessions {
            if next_id as usize >= bounds.nodes {
                break;
            }
            let transcript = child
                .records
                .iter()
                .map(|r| {
                    let role = match r.kind {
                        BodyKind::User => "[User]",
                        BodyKind::Assistant => "[Assistant]",
                        BodyKind::ToolCall => "[Tool Call]",
                        BodyKind::ToolResult => "[Tool Result]",
                    };
                    format!("{role}\n{}", r.text)
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            details.push((
                next_id,
                ToolStepDetail {
                    title: child.label.clone().unwrap_or_else(|| "Subagent".to_owned()),
                    kind: "subagent".to_owned(),
                    input: String::new(),
                    output: (!transcript.trim().is_empty()).then_some(transcript),
                },
            ));
            next_id += 1;
        }
        for tool in &tool_steps {
            if next_id as usize >= bounds.nodes {
                break;
            }
            details.push((
                next_id,
                ToolStepDetail {
                    title: tool.plaintext_title.clone(),
                    kind: tool.kind.clone(),
                    input: tool.input.clone(),
                    output: tool.output.clone(),
                },
            ));
            next_id += 1;
        }
        Ok(details)
    }
}

fn scan_jsonl_model_and_cwd(path: &Path, bounds: ReadBounds) -> (Option<String>, Option<String>) {
    let Ok(file) = File::open(path) else {
        return (None, None);
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut total = 0usize;
    let mut model = None;
    let mut cwd = None;
    while let Ok(n) = reader.read_until(b'\n', &mut line) {
        if n == 0 || n > bounds.row_bytes {
            break;
        }
        total = total.saturating_add(n);
        if total > bounds.bytes {
            break;
        }
        if let Ok(row) = serde_json::from_slice::<Value>(&line) {
            if let Some(m) = row
                .pointer("/message/model")
                .or_else(|| row.get("model"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "<synthetic>")
            {
                model = Some(m.to_owned());
            }
            if let Some(c) = row
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                cwd = Some(c.to_owned());
            }
        }
        line.clear();
    }
    (model, cwd)
}

fn extract_devin_tool_output(update: &Value) -> Option<String> {
    if let Some(raw_out) = update.get("rawOutput")
        && !raw_out.is_null()
    {
        if let Some(s) = raw_out.as_str() {
            if !s.trim().is_empty() {
                return Some(s.to_owned());
            }
        } else if let Ok(pretty) = serde_json::to_string_pretty(raw_out) {
            return Some(pretty);
        }
    }
    if let Some(arr) = update.get("content").and_then(Value::as_array) {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(t) = item
                .pointer("/content/text")
                .or_else(|| item.get("text"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                parts.push(t.to_owned());
            }
        }
        if !parts.is_empty() {
            return Some(parts.join("\n"));
        }
    }
    None
}

fn collect_tool_steps(
    scope: &ArtifactScope,
    slice: &[ProjectedRow],
    explicit_tools: &[ToolStepMaterialized],
) -> Vec<ToolStepMaterialized> {
    if !explicit_tools.is_empty() {
        let fallback_pos = scope.start;
        return explicit_tools
            .iter()
            .map(|t| ToolStepMaterialized {
                label: t.label.clone(),
                plaintext_title: t.plaintext_title.clone(),
                kind: t.kind.clone(),
                input: t.input.clone(),
                output: t.output.clone(),
                state: t.state,
                position: t
                    .position
                    .clamp(scope.start, scope.end.saturating_sub(1))
                    .max(fallback_pos),
                text: t.text.clone(),
            })
            .collect();
    }
    let mut out = Vec::new();
    for (offset, (kind, text, raw_body)) in slice.iter().enumerate() {
        if *kind == BodyKind::ToolCall {
            let name = raw_body
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_owned();
            let input = format_tool_plaintext_input(raw_body);
            let output = slice
                .get(offset + 1)
                .filter(|(next_kind, _, _)| *next_kind == BodyKind::ToolResult)
                .map(|(_, out_text, _)| out_text.clone())
                .filter(|s| !s.trim().is_empty());
            out.push(ToolStepMaterialized {
                label: summarize_tool_call_label(raw_body),
                plaintext_title: summarize_tool_plaintext_title(raw_body),
                kind: name,
                input,
                output,
                state: NodeState::Completed,
                position: scope.start + offset as u64,
                text: text.clone(),
            });
        }
    }
    out
}

fn project_body(kind: a4aa::artifact::ArtifactKind, body: &serde_json::Value) -> String {
    match body {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(items) => items
            .iter()
            .map(|item| visible_value(kind, item))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => visible_value(kind, body),
    }
}

fn visible_value(kind: a4aa::artifact::ArtifactKind, value: &serde_json::Value) -> String {
    use a4aa::artifact::ArtifactKind;
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Null => String::new(),
        serde_json::Value::Object(map) if kind == ArtifactKind::ToolCall => {
            let name = map
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let arguments = map
                .get("arguments")
                .or_else(|| map.get("input"))
                .map(|arguments| match arguments {
                    serde_json::Value::String(text) => text.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_default();
            match (name.is_empty(), arguments.is_empty()) {
                (true, true) => String::new(),
                (true, false) => arguments,
                (false, true) => name.to_owned(),
                (false, false) => format!("{name} {arguments}"),
            }
        }
        serde_json::Value::Object(map) => {
            if let Some(block) = map.get("type").and_then(serde_json::Value::as_str) {
                return match block {
                    "text" | "input_text" | "output_text" => map
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    "tool_result" => map
                        .get("content")
                        .map(|content| project_body(kind, content))
                        .unwrap_or_default(),
                    // Binary attachments, reasoning and unmodelled blocks are
                    // not part of the projected visible body.
                    _ => String::new(),
                };
            }
            if let Some(text) = map.get("text").and_then(serde_json::Value::as_str) {
                return text.to_owned();
            }
            if let Some(content) = map.get("content") {
                return project_body(kind, content);
            }
            String::new()
        }
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::path::Path;

    const BOUNDS: ReadBounds = ReadBounds {
        bytes: 1 << 20,
        row_bytes: 4096,
        records: 16,
        nodes: 16,
    };

    fn claude_transcript() -> Vec<u8> {
        [
            r#"{"sessionId":"sess-1","type":"user","message":{"role":"user","content":"hello"}}"#,
            r#"{"sessionId":"sess-1","type":"assistant","message":{"role":"assistant","usage":{"input_tokens":120,"cache_read_input_tokens":30,"output_tokens":45},"content":[{"type":"text","text":"hi"},{"type":"tool_use","name":"Read","input":{"file_path":"/tmp/x"}}]}}"#,
            r#"{"sessionId":"sess-1","type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call-1","content":[{"type":"text","text":"result text"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"c2VjcmV0"}}]}]}}"#,
        ]
        .join("\n")
        .into_bytes()
    }

    fn scope(start: u64, end: u64) -> ArtifactScope {
        ArtifactScope {
            session: "sess-1".into(),
            turn: "turn-1".into(),
            revision: "rev-1".into(),
            start,
            end,
        }
    }

    #[test]
    fn upstream_and_host_artifact_ops_resolve_supported_cards_and_keep_unmapped_absent() {
        let claude = upstream_artifact_ops("claude-code").expect("claude card");
        assert_eq!(claude.card().id, "claude");
        let devin = upstream_artifact_ops("devin").expect("devin card");
        assert_eq!(devin.card().id, "devin");
        for supported in ["codex", "claude-code", "factory", "devin", "opencode"] {
            assert!(artifacts_for(supported).is_some(), "{supported}");
        }
        for absent in ["code", "unseen", "kiro", "cursor", "antigravity"] {
            assert!(artifacts_for(absent).is_none(), "{absent}");
        }
        for absent in ["code", "unseen", "kiro", "cursor"] {
            assert!(upstream_artifact_ops(absent).is_none(), "{absent}");
        }
    }

    #[test]
    fn read_bounded_source_projects_transcript_without_native_records() {
        let ops = upstream_artifact_ops("claude-code").unwrap();
        let bytes = claude_transcript();
        let mut reader = Cursor::new(&bytes);
        let source = a4aa::artifact::ArtifactSource::Transcript {
            reader: &mut reader,
            size: bytes.len() as u64,
            relative: Path::new("projects/sess-1.jsonl"),
        };
        let window = scope(100, 200);
        let snapshot = read_bounded_source(ops, &window, source, BOUNDS).unwrap();
        assert_eq!(snapshot.scope, window);
        assert!(snapshot.bytes_read > 0);
        assert!(snapshot.largest_row <= BOUNDS.row_bytes);
        assert_eq!(snapshot.data.len(), 4);
        assert_eq!(snapshot.data[0].position, 100);
        assert_eq!(snapshot.data[0].kind, BodyKind::User);
        assert_eq!(snapshot.data[0].text, "hello");
        assert_eq!(snapshot.data[1].position, 101);
        assert_eq!(snapshot.data[1].kind, BodyKind::Assistant);
        assert_eq!(snapshot.data[1].text, "hi");
        assert_eq!(snapshot.data[2].position, 102);
        assert_eq!(snapshot.data[2].kind, BodyKind::ToolCall);
        assert!(snapshot.data[2].text.starts_with("Read "));
        assert!(snapshot.data[2].text.contains("/tmp/x"));
        assert!(!snapshot.data[2].text.contains("sessionId"));
        assert_eq!(snapshot.data[3].position, 103);
        assert_eq!(snapshot.data[3].kind, BodyKind::ToolResult);
        assert_eq!(snapshot.data[3].text, "result text");
        assert!(
            snapshot
                .data
                .iter()
                .all(|record| !record.text.contains("c2VjcmV0"))
        );
    }

    #[test]
    fn read_bounded_source_maps_identity_budget_and_surface_failures() {
        let ops = upstream_artifact_ops("claude-code").unwrap();

        let wrong =
            br#"{"sessionId":"other","type":"user","message":{"role":"user","content":"hello"}}"#;
        let mut reader = Cursor::new(&wrong[..]);
        let source = a4aa::artifact::ArtifactSource::Transcript {
            reader: &mut reader,
            size: wrong.len() as u64,
            relative: Path::new("projects/other.jsonl"),
        };
        assert!(matches!(
            read_bounded_source(ops, &scope(0, 10), source, BOUNDS),
            Err(OperatorError::ScopeDenied)
        ));

        let bytes = claude_transcript();
        let mut reader = Cursor::new(&bytes);
        let source = a4aa::artifact::ArtifactSource::Transcript {
            reader: &mut reader,
            size: bytes.len() as u64,
            relative: Path::new("projects/sess-1.jsonl"),
        };
        let tight = ReadBounds {
            records: 1,
            ..BOUNDS
        };
        assert!(matches!(
            read_bounded_source(ops, &scope(0, 10), source, tight),
            Err(OperatorError::Budget)
        ));

        let mut reader = Cursor::new(&bytes);
        let source = a4aa::artifact::ArtifactSource::Transcript {
            reader: &mut reader,
            size: bytes.len() as u64,
            relative: Path::new("projects/sess-1.jsonl"),
        };
        assert!(matches!(
            read_bounded_source(ops, &scope(0, 2), source, BOUNDS),
            Err(OperatorError::ScopeDenied)
        ));

        let mut reader = Cursor::new(&bytes);
        let source = a4aa::artifact::ArtifactSource::Transcript {
            reader: &mut reader,
            size: bytes.len() as u64,
            relative: Path::new("projects/sess-1.jsonl"),
        };
        let invalid = ReadBounds { bytes: 0, ..BOUNDS };
        assert!(matches!(
            read_bounded_source(ops, &scope(0, 10), source, invalid),
            Err(OperatorError::Budget)
        ));

        let devin = upstream_artifact_ops("devin").unwrap();
        let mut reader = Cursor::new(&bytes);
        let source = a4aa::artifact::ArtifactSource::Transcript {
            reader: &mut reader,
            size: bytes.len() as u64,
            relative: Path::new("projects/sess-1.jsonl"),
        };
        assert!(matches!(
            read_bounded_source(devin, &scope(0, 10), source, BOUNDS),
            Err(OperatorError::Unavailable)
        ));
    }

    #[test]
    fn host_ops_reflect_codex_subagents_tools_and_turn_usage_and_devin_sqlite_tools() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();

        // 1. Codex root + spawned subagent + custom_tool_call + token_usage_record.
        let day_dir = home.join(".codex/sessions/2026/12/21");
        fs::create_dir_all(&day_dir).unwrap();
        let root_rollout = day_dir.join("rollout-2026-12-21T03-00-00-codex-root-1.jsonl");
        fs::write(
            &root_rollout,
            [
                r#"{"type":"session_meta","payload":{"id":"codex-root-1"}}"#,
                r#"{"type":"event_msg","payload":{"type":"task_started"}}"#,
                r#"{"type":"response_item","payload":{"type":"message","role":"user","content":"audit"}}"#,
                r#"{"type":"response_item","payload":{"type":"custom_tool_call","name":"exec","input":{"cmd":"CARGO_BUILD_JOBS=3 cargo test -p licoup"}}}"#,
                r#"{"type":"token_usage_record","payload":{"turn_id":"turn-a","usage":{"input_tokens":1500,"cached_input_tokens":800,"cache_write_input_tokens":0,"output_tokens":95}}}"#,
                r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":"ok"}}"#,
                r#"{"type":"event_msg","payload":{"type":"task_complete"}}"#,
            ]
            .join("\n"),
        )
        .unwrap();
        let child_rollout = day_dir.join("rollout-2026-12-21T03-00-02-codex-child-1.jsonl");
        fs::write(
            &child_rollout,
            [
                r#"{"type":"session_meta","payload":{"id":"codex-child-1","source":{"subagent":{"thread_spawn":{"parent_thread_id":"codex-root-1","agent_role":"Verifier"}}}}}"#,
                r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":"verified"}}"#,
                r#"{"type":"token_usage_record","payload":{"turn_id":"turn-c","usage":{"input_tokens":400,"cached_input_tokens":100,"output_tokens":30}}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let codex_ops = HostArtifactOps::with_home(StoreDriver::Codex, home.clone());
        let codex_win = codex_ops
            .build_window("codex-root-1", "turn-a", 0, BOUNDS)
            .unwrap();
        let codex_tree = codex_ops.children(&codex_win, BOUNDS).unwrap();
        assert_eq!(codex_tree.data.len(), 3);
        assert_eq!(
            codex_tree.data[0].usage,
            Some(Counters::Delta(Usage {
                input: Some(1500),
                output: Some(95),
                cache_read: Some(800),
                cache_write: None,
            }))
        );
        assert_eq!(
            codex_tree.data[1].label.as_deref(),
            Some("Subagent · Verifier")
        );
        assert_eq!(codex_tree.data[1].accounting, Accounting::Additional);
        assert_eq!(
            codex_tree.data[2].label.as_deref(),
            Some("exec · cargo test")
        );
        assert_eq!(codex_tree.data[2].accounting, Accounting::Included);

        // Appending a later turn does not invalidate Turn 1's window revision.
        let mut appended = fs::read_to_string(&root_rollout).unwrap();
        appended.push_str(
            "\n{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"follow-up\"}}",
        );
        fs::write(&root_rollout, appended).unwrap();
        assert_eq!(codex_ops.read(&codex_win, 0, BOUNDS).unwrap().data.len(), 3);

        // 2. Devin SQLite session + tool_call_state reflection.
        let devin_dir = home.join(".local/share/devin/cli");
        fs::create_dir_all(&devin_dir).unwrap();
        let devin_db = devin_dir.join("sessions.db");
        {
            let conn = Connection::open(&devin_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions(id TEXT PRIMARY KEY, main_chain_id INTEGER, hidden INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE message_nodes(session_id TEXT NOT NULL, node_id INTEGER NOT NULL, parent_node_id INTEGER, chat_message TEXT NOT NULL);
                 CREATE TABLE tool_call_state(session_id TEXT NOT NULL, tool_call_id TEXT NOT NULL, tool_call_json TEXT, tool_call_update_json TEXT, PRIMARY KEY(session_id, tool_call_id));
                 CREATE TABLE subagent_heads(session_id TEXT NOT NULL, agent_id TEXT NOT NULL, chain_node_id INTEGER NOT NULL, updated_at INTEGER NOT NULL, PRIMARY KEY(session_id, agent_id));",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO sessions(id, main_chain_id, hidden) VALUES('devin-s1', 2, 0)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message_nodes VALUES('devin-s1', 1, NULL, '{\"role\":\"user\",\"content\":\"check\"}')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message_nodes VALUES('devin-s1', 2, 1, '{\"role\":\"assistant\",\"content\":\"done\"}')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO tool_call_state VALUES('devin-s1', 'tc-1', '{\"title\":\"Search for CHUNK_THROTTLE_MS\",\"kind\":\"search\"}', '{\"status\":\"completed\"}')",
                [],
            )
            .unwrap();
        }
        let devin_ops = HostArtifactOps::with_home(StoreDriver::Devin, home);
        let devin_win = devin_ops
            .build_window("devin-s1", "turn-d1", 0, BOUNDS)
            .unwrap();
        let devin_tree = devin_ops.children(&devin_win, BOUNDS).unwrap();
        assert_eq!(devin_tree.data.len(), 2);
        assert_eq!(
            devin_tree.data[1].label.as_deref(),
            Some("Search for CHUNK_THROTTLE_MS")
        );
        assert_eq!(devin_tree.data[1].state, NodeState::Completed);
    }
}
