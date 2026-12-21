//! Run-scoped projections. No history discovery, codec fallback or seat lookup.

use acop::context::{
    ContextError, ContextPage, EdgeEvidence, LineageMember, NodeCoverage,
    NodeState as AcopNodeState, ParentEdge, ReportedTokens, TreeNode, Usage as AcopUsage,
};
use anyhow::{Result, anyhow, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hkdf::Hkdf;
use licoup_a4aa_bridge::{OperatorError, prism_artifacts::*};
use rand_core::{OsRng, RngCore};
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::Sha256;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};
use subtle::ConstantTimeEq;

const UNAVAILABLE: &str = "prism_context_unavailable";
const BUDGET: &str = "prism_context_budget";
const DENIED: &str = "prism_scope_denied";
const STALE: &str = "prism_cursor_stale";
const INVALID: &str = "invalid_request";
const KINDS: [&str; 4] = ["user", "assistant", "tool-call", "tool-result"];
const BOUNDS: ReadBounds = ReadBounds {
    bytes: 8 * 1024 * 1024,
    row_bytes: 256 * 1024,
    records: 2048,
    nodes: 64,
};
type Object = Map<String, Value>;

/// Construct only after the host has authorized this actor for the exact run.
/// A window belongs to the run, not the seat's most recent native binding.
pub(crate) struct RunReadScope<'a> {
    actor: &'a str,
    room: &'a str,
    run: &'a str,
    agent: &'a str,
    pub(crate) window: Option<&'a ArtifactScope>,
    pub(crate) unredacted: bool,
    ops: Option<&'a dyn ArtifactOps>,
}

impl<'a> RunReadScope<'a> {
    pub(crate) fn new(
        actor_id: &'a str,
        conversation_id: &'a str,
        run_id: &'a str,
        agent_id: &'a str,
    ) -> Self {
        Self {
            actor: actor_id,
            room: conversation_id,
            run: run_id,
            agent: agent_id,
            window: None,
            unredacted: false,
            ops: artifacts_for(agent_id),
        }
    }

    fn source(&self) -> Result<(&dyn ArtifactOps, &ArtifactScope)> {
        ensure!(
            [self.actor, self.room, self.run, self.agent]
                .iter()
                .all(|id| !id.trim().is_empty()),
            DENIED
        );
        let ops = self.ops.ok_or_else(|| anyhow!(UNAVAILABLE))?;
        let window = self.window.ok_or_else(|| anyhow!(UNAVAILABLE))?;
        ensure!(
            window.start <= window.end
                && [&window.session, &window.turn, &window.revision]
                    .iter()
                    .all(|id| !id.trim().is_empty()),
            UNAVAILABLE
        );
        Ok((ops, window))
    }

    fn token(&self, domain: &str, payload: &Value) -> Result<String> {
        // Continuations and references expire with this host. They never grant
        // access on their own, even within a still-live process.
        static KEY: LazyLock<Hkdf<Sha256>> = LazyLock::new(|| {
            let mut seed = [0; 32];
            OsRng.fill_bytes(&mut seed);
            Hkdf::new(Some(b"licoup.prism.context.v1"), &seed)
        });
        let (_, window) = self.source()?;
        let bytes = serde_json::to_vec(&(
            domain,
            self.actor,
            self.room,
            self.run,
            self.agent,
            &window.session,
            &window.turn,
            &window.revision,
            window.start,
            window.end,
            payload,
        ))?;
        let mut tag = [0; 24];
        KEY.expand(&bytes, &mut tag)
            .map_err(|_| anyhow!(UNAVAILABLE))?;
        Ok(URL_SAFE_NO_PAD.encode(tag))
    }

    fn node_id(&self, id: u64) -> Result<String> {
        Ok(format!("{id}.{}", self.token("node", &json!(id))?))
    }

    fn node(&self, id: &str) -> Result<u64> {
        let n = id
            .split_once('.')
            .and_then(|(n, _)| n.parse().ok())
            .ok_or_else(|| anyhow!(DENIED))?;
        ensure!(same(&self.node_id(n)?, id), DENIED);
        Ok(n)
    }

    fn reference(&self, node: u64, index: usize, kind: &str) -> Result<String> {
        let tag = self.token("ref", &json!([node, index, kind]))?;
        Ok(format!(
            "acop://prism/{node}.{tag}/index:{index}-{}?kind={kind}",
            index + 1
        ))
    }
}

fn same(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

fn checked<T>(window: &ArtifactScope, result: Result<Snapshot<T>, OperatorError>) -> Result<T> {
    let snapshot = result.map_err(|err| {
        anyhow!(match err {
            OperatorError::ScopeDenied => DENIED,
            OperatorError::RevisionMismatch => STALE,
            OperatorError::Budget => BUDGET,
            _ => UNAVAILABLE,
        })
    })?;
    ensure!(snapshot.scope.revision == window.revision, STALE);
    ensure!(snapshot.scope == *window, DENIED);
    ensure!(
        snapshot.bytes_read <= BOUNDS.bytes && snapshot.largest_row <= BOUNDS.row_bytes,
        BUDGET
    );
    Ok(snapshot.data)
}

pub(crate) fn validate_unmapped_refs(object: &Object) -> Result<()> {
    validate_context_refs(None, object)
}

/// Revalidate issuance against the currently authorized source window. A
/// later dereference must still re-open that exact pinned snapshot.
pub(crate) fn validate_context_refs<'a>(
    scope: impl Into<Option<&'a RunReadScope<'a>>>,
    object: &Object,
) -> Result<()> {
    let Some(raw) = object.get("contextRefs") else {
        return Ok(());
    };
    let refs = raw.as_array().ok_or_else(|| anyhow!(DENIED))?;
    if refs.is_empty() {
        return Ok(());
    }
    let scope = scope.into().ok_or_else(|| anyhow!(DENIED))?;
    ensure!(
        object.get("conversationId").and_then(Value::as_str) == Some(scope.room),
        DENIED
    );
    ensure!(refs.len() <= 16 && scope.source().is_ok(), DENIED);
    for item in refs {
        let raw = item
            .as_str()
            .filter(|s| s.len() <= 256)
            .ok_or_else(|| anyhow!(DENIED))?;
        let (handle, range) = raw
            .strip_prefix("acop://prism/")
            .and_then(|s| s.split_once("/index:"))
            .ok_or_else(|| anyhow!(DENIED))?;
        let node = handle
            .split_once('.')
            .and_then(|(n, _)| n.parse().ok())
            .ok_or_else(|| anyhow!(DENIED))?;
        let (indices, kind) = range.split_once("?kind=").ok_or_else(|| anyhow!(DENIED))?;
        let index = indices
            .split_once('-')
            .and_then(|(n, _)| n.parse::<usize>().ok())
            .filter(|n| *n < BOUNDS.records)
            .ok_or_else(|| anyhow!(DENIED))?;
        ensure!(
            KINDS.contains(&kind) && same(raw, &scope.reference(node, index, kind)?),
            DENIED
        );
    }
    Ok(())
}

fn scrub(text: String, window: &ArtifactScope) -> String {
    scrub_output(&text, Some(&window.session), Some(&window.turn))
}

pub(crate) fn scrub_output(text: &str, session: Option<&str>, turn: Option<&str>) -> String {
    static PRIVATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r#"(?i)(?:\b(?:[\w.-]*[_-])?(?:authorization|bearer|password|passwd|secret|credential|cookie|"#,
            r#"(?:access|refresh|session|auth|api|private|client)?[_-]?(?:token|key|secret)|"#,
            r#"(?:native|session|turn)[_-]?id)\b["']?[ \t]*[:= ][^\r\n]*|"#,
            r#"(?:[a-z]:[\\/]|~/|/)[^\s"']+)"#
        )).expect("valid private field pattern")
    });
    let mut value = Value::String(text.to_owned());
    acop::redact_value(&mut value, "[REDACTED]");
    let mut text = acop::redact_text(value.as_str().unwrap_or_default(), "[REDACTED]").text;
    for id in [session, turn]
        .into_iter()
        .flatten()
        .filter(|v| !v.is_empty())
    {
        text = text.replace(id, "[REDACTED]");
    }
    PRIVATE.replace_all(&text, "[REDACTED]").into_owned()
}

#[derive(Clone, Copy)]
struct Position {
    start: usize,
    end: usize,
    index: usize,
    offset: usize,
}

impl Position {
    fn encode(self, scope: &RunReadScope<'_>, filter: &Value) -> Result<String> {
        let raw = format!("{}.{}.{}.{}", self.start, self.end, self.index, self.offset);
        let tag = scope.token("cursor", &json!([filter, raw]))?;
        Ok(format!("{raw}.{tag}"))
    }
    fn decode(raw: &str, scope: &RunReadScope<'_>, filter: &Value) -> Result<Self> {
        ensure!(raw.len() <= 160, STALE);
        let mut fields = raw.split('.');
        let mut next = || {
            fields
                .next()
                .and_then(|s| s.parse::<usize>().ok())
                .ok_or_else(|| anyhow!(STALE))
        };
        let position = Self {
            start: next()?,
            end: next()?,
            index: next()?,
            offset: next()?,
        };
        ensure!(same(raw, &position.encode(scope, filter)?), STALE);
        Ok(position)
    }
}

pub(crate) fn search(scope: &RunReadScope<'_>, object: &Object) -> Result<Value> {
    let query = object
        .get("query")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!(INVALID))?;
    ensure!(
        !query.trim().is_empty() && query.len() <= 256 && !query.contains('\0'),
        INVALID
    );
    records(scope, object, Some(query))
}

pub(crate) fn slice(scope: &RunReadScope<'_>, object: &Object) -> Result<Value> {
    records(scope, object, None)
}

struct Item {
    index: usize,
    kind: &'static str,
    text: String,
}

fn number(object: &Object, key: &str, default: usize) -> Result<usize> {
    object.get(key).map_or(Ok(default), |v| {
        v.as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| anyhow!(INVALID))
    })
}

fn records(scope: &RunReadScope<'_>, object: &Object, query: Option<&str>) -> Result<Value> {
    ensure!(
        object.get("conversationId").and_then(Value::as_str) == Some(scope.room)
            && object.get("runId").and_then(Value::as_str) == Some(scope.run),
        DENIED
    );
    let (ops, window) = scope.source().map_err(|e| {
        if object.contains_key("nodeId") {
            anyhow!(DENIED)
        } else if object.contains_key("cursor") {
            anyhow!(STALE)
        } else {
            e
        }
    })?;
    let node = match object.get("nodeId") {
        None => 0,
        Some(id) => scope.node(id.as_str().ok_or_else(|| anyhow!(DENIED))?)?,
    };
    let kinds = if let Some(raw) = object.get("kinds") {
        let a = raw.as_array().ok_or_else(|| anyhow!(INVALID))?;
        let selected: BTreeSet<_> = a.iter().filter_map(Value::as_str).collect();
        ensure!(
            !selected.is_empty()
                && selected.len() == a.len()
                && selected.iter().all(|k| KINDS.contains(k)),
            INVALID
        );
        selected
    } else {
        KINDS.into_iter().collect()
    };
    let max_bytes = number(object, "maxBytes", 16384)?;
    let limit = if query.is_some() {
        number(object, "limit", 10)?
    } else {
        200
    };
    ensure!(
        (1024..=32768).contains(&max_bytes) && (query.is_none() || (1..=50).contains(&limit)),
        INVALID
    );
    let filter = json!([node, query, kinds]);
    let pos = if let Some(cursor) = object.get("cursor") {
        ensure!(
            !object.contains_key("startIndex") && !object.contains_key("endIndex"),
            INVALID
        );
        Position::decode(
            cursor.as_str().ok_or_else(|| anyhow!(STALE))?,
            scope,
            &filter,
        )?
    } else if query.is_some() {
        Position {
            start: 0,
            end: BOUNDS.records,
            index: 0,
            offset: 0,
        }
    } else {
        let start = number(object, "startIndex", 0)?;
        let end = number(object, "endIndex", start.saturating_add(50))?;
        ensure!(end >= start && end - start <= 200, INVALID);
        Position {
            start,
            end,
            index: start,
            offset: 0,
        }
    };
    let rows = checked(window, ops.read(window, node, BOUNDS))?;
    ensure!(rows.len() <= BOUNDS.records, BUDGET);
    let mut bytes = 0;
    for row in &rows {
        ensure!((window.start..window.end).contains(&row.position), DENIED);
        ensure!(row.text.len() <= BOUNDS.row_bytes, BUDGET);
        bytes += row.text.len();
        ensure!(bytes <= BOUNDS.bytes, BUDGET);
    }
    let mut selected = Vec::new();
    for (index, row) in rows.into_iter().enumerate().take(pos.end).skip(pos.index) {
        let kind = match row.kind {
            BodyKind::User => "user",
            BodyKind::Assistant => "assistant",
            BodyKind::ToolCall => "tool-call",
            BodyKind::ToolResult => "tool-result",
        };
        if !kinds.contains(kind) {
            continue;
        }
        let text = if scope.unredacted {
            row.text
        } else {
            scrub(row.text, window)
        };
        if query.is_some_and(|q| !text.contains(q)) {
            continue;
        }
        selected.push(Item { index, kind, text });
        if selected.len() > limit {
            break;
        }
    }
    if object.contains_key("cursor") {
        ensure!(
            selected
                .first()
                .is_some_and(|row| row.index == pos.index && row.text.is_char_boundary(pos.offset)),
            STALE
        );
    }
    let node_id = scope.node_id(node)?;
    let mut result = if query.is_some() {
        json!({"runId":scope.run,"hits":[],"truncated":false})
    } else {
        json!({"runId":scope.run,"nodeId":node_id,"records":[],"truncated":false})
    };
    let key = if query.is_some() { "hits" } else { "records" };
    ensure!(serde_json::to_vec(&result)?.len() <= max_bytes, BUDGET);
    for (i, item) in selected.iter().take(limit).enumerate() {
        let offset = if i == 0 { pos.offset } else { 0 };
        let mut row = json!({"index":item.index,"kind":item.kind});
        let field = if query.is_some() {
            row["nodeId"] = json!(node_id);
            row["ref"] = json!(scope.reference(node, item.index, item.kind)?);
            "excerpt"
        } else {
            "text"
        };
        let candidate = |end: usize| -> Result<Value> {
            let next = if end < item.text.len() {
                Some((item.index, end))
            } else {
                selected.get(i + 1).map(|item| (item.index, 0))
            };
            let mut page = result.clone();
            let mut entry = row.clone();
            entry[field] = json!(&item.text[offset..end]);
            page[key].as_array_mut().expect("page array").push(entry);
            page["truncated"] = json!(next.is_some());
            if let Some((index, offset)) = next {
                page["nextCursor"] = json!(
                    Position {
                        index,
                        offset,
                        ..pos
                    }
                    .encode(scope, &filter)?
                );
            } else {
                page.as_object_mut().expect("page").remove("nextCursor");
            }
            Ok(page)
        };
        if item.text.len() - offset <= max_bytes {
            let page = candidate(item.text.len())?;
            if serde_json::to_vec(&page)?.len() <= max_bytes {
                result = page;
                continue;
            }
        }
        if i > 0 {
            break;
        }
        // Only fragment a record that cannot fit by itself. Measure escaped
        // JSON and the real continuation, not the unescaped body length.
        let mut lo = offset;
        let mut hi = item.text.len().min(offset + max_bytes);
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let end = item.text.ceil_char_boundary(mid);
            let page = candidate(end)?;
            if serde_json::to_vec(&page)?.len() <= max_bytes {
                lo = end;
            } else {
                hi = mid - 1;
            }
        }
        ensure!(lo > offset, BUDGET);
        return candidate(lo);
    }
    Ok(result)
}

fn combine(a: Usage, b: Usage, op: fn(u64, u64) -> Option<u64>) -> Usage {
    let field = |x: Option<u64>, y: Option<u64>| op(x?, y?);
    Usage {
        input: field(a.input, b.input),
        output: field(a.output, b.output),
        cache_read: field(a.cache_read, b.cache_read),
        cache_write: field(a.cache_write, b.cache_write),
    }
}

fn delta(node: &Node) -> Usage {
    match node.usage {
        Some(Counters::Cumulative { baseline, current }) => {
            combine(current, baseline, u64::checked_sub)
        }
        Some(Counters::Delta(value)) => value,
        None => Usage::default(),
    }
}

fn put_usage(value: &mut Value, key: &str, usage: AcopUsage) {
    let mut fields = Object::new();
    for (name, n) in [
        ("input", usage.input),
        ("output", usage.output),
        ("cacheRead", usage.cache_read),
        ("cacheWrite", usage.cache_write),
    ] {
        if let Some(n) = n {
            fields.insert(name.into(), json!(n));
        }
    }
    if !fields.is_empty() {
        value[key] = Value::Object(fields);
    }
}

fn context_error(err: ContextError) -> anyhow::Error {
    anyhow!(match err {
        ContextError::Budget => BUDGET,
        _ => UNAVAILABLE,
    })
}

pub(crate) fn native_tree(scope: &RunReadScope<'_>, cursor: Option<&str>) -> Result<Value> {
    const PAGE: usize = 32;
    let fallback = || {
        ensure!(cursor.is_none(), STALE);
        Ok(json!({"coverage":"unavailable","revision":"unavailable","nodes":[]}))
    };
    let (ops, window) = match scope.source() {
        Ok(source) => source,
        Err(err) if err.to_string() == UNAVAILABLE => return fallback(),
        Err(err) => return Err(err),
    };
    let filter = json!("tree");
    let start = cursor
        .map(|raw| Position::decode(raw, scope, &filter))
        .transpose()?
        .map_or(0, |p| p.index);
    let snapshot = match ops.children(window, BOUNDS) {
        Err(OperatorError::Unavailable) => return fallback(),
        result => checked(window, result)?,
    };
    let mut by_session = BTreeMap::new();
    let mut members = Vec::with_capacity(snapshot.len());
    for node in snapshot {
        ensure!((node.id == 0) == node.parent.is_none(), UNAVAILABLE);
        let usage = delta(&node);
        let reading = if node.usage.is_some() {
            vec![ReportedTokens {
                input: usage.input,
                output: usage.output,
                cache_read: usage.cache_read,
                cache_write: usage.cache_write,
            }]
        } else {
            vec![ReportedTokens::default()]
        };
        let state = match node.state {
            NodeState::Running => AcopNodeState::Running,
            NodeState::Completed => AcopNodeState::Completed,
            NodeState::Failed => AcopNodeState::Failed,
            NodeState::Unknown => AcopNodeState::Unknown,
        };
        let coverage = match node.coverage {
            Coverage::Observed => NodeCoverage::Observed,
            Coverage::Unverified => NodeCoverage::Unverified,
            Coverage::Unsupported => NodeCoverage::Unsupported,
        };
        let session = format!("{:020}", node.id);
        members.push(LineageMember {
            page: ContextPage {
                session: session.clone(),
                revision: window.revision.clone(),
                parent: node.parent.map(|parent| ParentEdge {
                    parent: format!("{:020}", parent),
                    evidence: EdgeEvidence::SessionParent,
                }),
                records: Vec::new(),
                usage: reading,
                bytes_read: 0,
            },
            state,
            coverage,
            accounting: node.accounting,
        });
        by_session.insert(session, node);
    }
    let first = acop::context::tree(&members, None).map_err(context_error)?;
    let status = first.coverage;
    let rollup = first.rollup;
    let mut acop_nodes: Vec<TreeNode> = first.nodes;
    let mut next = first.next_cursor;
    while let Some(raw) = next {
        let page = acop::context::tree(&members, Some(raw.as_str())).map_err(context_error)?;
        acop_nodes.extend(page.nodes);
        next = page.next_cursor;
    }
    ensure!(!acop_nodes.is_empty(), UNAVAILABLE);
    let mut children_sessions: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for (session, node) in &by_session {
        if let Some(parent) = node.parent {
            children_sessions
                .entry(format!("{:020}", parent))
                .or_default()
                .push(session.as_str());
        }
    }
    let root_session = by_session
        .iter()
        .find(|(_, node)| node.parent.is_none())
        .map(|(session, _)| session.as_str())
        .ok_or_else(|| anyhow!(UNAVAILABLE))?;
    let mut child_positions: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
    for (index, node) in acop_nodes.iter().enumerate() {
        ensure!(node.id == index as u64, UNAVAILABLE);
        if let Some(parent) = node.parent_id {
            child_positions.entry(parent).or_default().push(index);
        }
    }
    let mut ordered_sessions: Vec<Option<&str>> = vec![None; acop_nodes.len()];
    ordered_sessions[0] = Some(root_session);
    for position in 0..acop_nodes.len() {
        let Some(session) = ordered_sessions[position] else {
            return Err(anyhow!(UNAVAILABLE));
        };
        let Some(positions) = child_positions.get(&(position as u64)) else {
            continue;
        };
        let sessions: &[&str] = children_sessions
            .get(session)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        ensure!(sessions.len() == positions.len(), UNAVAILABLE);
        for (index, child) in positions.iter().zip(sessions) {
            ordered_sessions[*index] = Some(*child);
        }
    }
    let details_map: BTreeMap<u64, ToolStepDetail> = if scope.unredacted {
        ops.node_details(window, BOUNDS)
            .unwrap_or_default()
            .into_iter()
            .collect()
    } else {
        BTreeMap::new()
    };
    ensure!(start < acop_nodes.len(), STALE);
    let mut page = Vec::new();
    let end = acop_nodes.len().min(start.saturating_add(PAGE));
    for position in start..end {
        let session = ordered_sessions[position].ok_or_else(|| anyhow!(UNAVAILABLE))?;
        let native = by_session
            .get(session)
            .ok_or_else(|| anyhow!(UNAVAILABLE))?;
        let tree_node = &acop_nodes[position];
        let detail = details_map.get(&native.id);
        let label = if scope.unredacted {
            detail
                .map(|d| d.title.trim().to_owned())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    native
                        .label
                        .as_deref()
                        .map(|t| t.trim().to_owned())
                        .filter(|t| !t.is_empty())
                })
                .unwrap_or_else(|| tree_node.label.to_owned())
        } else {
            native
                .label
                .as_deref()
                .map(|text| scrub(text.to_owned(), window))
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| tree_node.label.to_owned())
        };
        let mut item = json!({
            "id": scope.node_id(native.id)?,
            "state": tree_node.state,
            "coverage": tree_node.coverage,
            "label": label,
        });
        if let Some(parent) = native.parent {
            item["parentId"] = json!(scope.node_id(parent)?);
        }
        if let Some(usage) = tree_node.usage {
            put_usage(&mut item, "usage", usage);
        }
        if let Some(d) = detail {
            item["detail"] = json!({
                "kind": d.kind,
                "input": truncate_owner_field(&d.input, 12_000),
                "output": d.output.as_deref().map(|o| truncate_owner_field(o, 16_000)),
            });
        }
        page.push(item);
    }
    let mut result = json!({
        "coverage": status,
        "revision": scope.token("revision", &Value::Null)?,
        "nodes": page,
    });
    if let Some(rollup) = rollup {
        put_usage(&mut result, "rollup", rollup);
    }
    if scope.unredacted
        && cursor.is_none()
        && let Ok(root_rows) = checked(window, ops.read(window, 0, BOUNDS))
    {
        let mut records_json = Vec::new();
        let mut total_record_bytes = 0usize;
        for (index, row) in root_rows.into_iter().enumerate() {
            if total_record_bytes >= 64_000 || records_json.len() >= 120 {
                break;
            }
            let kind = match row.kind {
                BodyKind::User => "user",
                BodyKind::Assistant => "assistant",
                BodyKind::ToolCall => "tool-call",
                BodyKind::ToolResult => "tool-result",
            };
            let body = truncate_owner_field(&row.text, 8_000);
            total_record_bytes = total_record_bytes.saturating_add(body.len());
            records_json.push(json!({
                "index": index,
                "kind": kind,
                "text": body,
            }));
        }
        if !records_json.is_empty() {
            result["records"] = Value::Array(records_json);
        }
    }
    if end < acop_nodes.len() {
        let next = Position {
            start: 0,
            end: acop_nodes.len(),
            index: end,
            offset: 0,
        };
        result["nextCursor"] = json!(next.encode(scope, &filter)?);
    }
    let max_tree_bytes = if scope.unredacted { 262_144 } else { 32_768 };
    ensure!(serde_json::to_vec(&result)?.len() <= max_tree_bytes, BUDGET);
    Ok(result)
}

fn truncate_owner_field(raw: &str, max_bytes: usize) -> String {
    if raw.len() <= max_bytes {
        raw.to_owned()
    } else {
        let cut = raw.floor_char_boundary(max_bytes);
        format!("{}…", &raw[..cut])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Unseen {
        rows: Vec<(u64, BodyKind, String)>,
        nodes: Vec<Node>,
        bytes: usize,
    }
    impl Unseen {
        fn snapshot<T>(&self, window: &ArtifactScope, data: T) -> Snapshot<T> {
            Snapshot {
                scope: window.clone(),
                bytes_read: self.bytes,
                largest_row: 512,
                data,
            }
        }
        fn scope<'a>(&'a self, window: &'a ArtifactScope) -> RunReadScope<'a> {
            RunReadScope {
                ops: Some(self),
                window: Some(window),
                ..RunReadScope::new("member", "room", "run", "unseen")
            }
        }
    }
    impl ArtifactOps for Unseen {
        fn read(
            &self,
            window: &ArtifactScope,
            node: u64,
            bounds: ReadBounds,
        ) -> Result<Snapshot<Vec<Record>>, OperatorError> {
            assert_eq!(
                (bounds.bytes, bounds.row_bytes, bounds.records),
                (8388608, 262144, 2048)
            );
            if node != 0 {
                return Err(OperatorError::ScopeDenied);
            }
            Ok(self.snapshot(
                window,
                self.rows
                    .iter()
                    .map(|(position, kind, text)| Record {
                        position: *position,
                        kind: *kind,
                        text: text.clone(),
                    })
                    .collect(),
            ))
        }
        fn children(
            &self,
            window: &ArtifactScope,
            bounds: ReadBounds,
        ) -> Result<Snapshot<Vec<Node>>, OperatorError> {
            assert_eq!(bounds.nodes, 64);
            Ok(self.snapshot(window, self.nodes.clone()))
        }
    }
    fn fixture() -> (Unseen, ArtifactScope) {
        let window = ArtifactScope {
            session: "private-session".into(),
            turn: "private-turn".into(),
            revision: "private-revision".into(),
            start: 7,
            end: 10,
        };
        let rows = vec![
            (
                7,
                BodyKind::User,
                "Visible private-session /tmp/hidden\npassword=hidden-value".into(),
            ),
            (
                8,
                BodyKind::Assistant,
                format!("Visible {}\napi_key=hidden-value", "水\"\n".repeat(700)),
            ),
            (9, BodyKind::ToolResult, "Visible last".into()),
        ];
        let root = Node {
            id: 0,
            parent: None,
            label: None,
            state: NodeState::Completed,
            coverage: Coverage::Observed,
            usage: Some(Counters::Cumulative {
                baseline: Usage {
                    input: Some(30),
                    cache_read: Some(2),
                    ..Usage::default()
                },
                current: Usage {
                    input: Some(40),
                    cache_read: Some(5),
                    ..Usage::default()
                },
            }),
            accounting: Accounting::Unknown,
        };
        (
            Unseen {
                rows,
                nodes: vec![root],
                bytes: 8192,
            },
            window,
        )
    }
    fn request() -> Object {
        json!({"conversationId":"room","runId":"run","maxBytes":1024})
            .as_object()
            .unwrap()
            .clone()
    }

    #[test]
    fn missing_mapping_never_falls_back_to_full_history() {
        let scope = RunReadScope::new("member", "room", "run", "unseen");
        let mut object = request();
        assert_eq!(slice(&scope, &object).unwrap_err().to_string(), UNAVAILABLE);
        assert_eq!(
            native_tree(&scope, None).unwrap()["coverage"],
            "unavailable"
        );
        assert_eq!(
            native_tree(&scope, Some("forged")).unwrap_err().to_string(),
            STALE
        );
        object.insert("contextRefs".into(), json!(["acop://forged/index:2-3"]));
        assert!(validate_unmapped_refs(&object).is_err());
        assert!(validate_context_refs(&scope, &object).is_err());
    }

    #[test]
    fn scrub_first_then_search_and_bind_refs_to_actor_window_and_kind() {
        let (ops, window) = fixture();
        let scope = ops.scope(&window);
        let mut object = request();
        for hidden in ["hidden-value", "private-session", "/tmp/hidden", "visible"] {
            object.insert("query".into(), json!(hidden));
            assert_eq!(search(&scope, &object).unwrap()["hits"], json!([]));
        }
        object.insert("query".into(), json!("Visible"));
        object.insert("limit".into(), json!(1));
        let result = search(&scope, &object).unwrap();
        assert_eq!(result["hits"][0]["index"], 0);
        assert!(!result.to_string().contains("hidden"));
        assert!(serde_json::to_vec(&result).unwrap().len() <= 1024);
        object.insert("cursor".into(), result["nextCursor"].clone());
        assert_eq!(search(&scope, &object).unwrap()["hits"][0]["index"], 1);
        object.insert("query".into(), json!("different"));
        assert_eq!(search(&scope, &object).unwrap_err().to_string(), STALE);
        object.insert("query".into(), json!("Visible"));
        object.insert("contextRefs".into(), json!([result["hits"][0]["ref"]]));
        validate_context_refs(&scope, &object).unwrap();
        let other = RunReadScope {
            actor: "other",
            ..ops.scope(&window)
        };
        assert_eq!(
            validate_context_refs(&other, &object)
                .unwrap_err()
                .to_string(),
            DENIED
        );
        assert_eq!(search(&other, &object).unwrap_err().to_string(), STALE);
        let changed = ArtifactScope {
            revision: "changed".into(),
            ..window.clone()
        };
        assert_eq!(
            search(&ops.scope(&changed), &object)
                .unwrap_err()
                .to_string(),
            STALE
        );
        object.insert("kinds".into(), json!(["tool-call"]));
        assert_eq!(search(&scope, &object).unwrap_err().to_string(), STALE);
        let forged = result["hits"][0]["ref"]
            .as_str()
            .unwrap()
            .replace("kind=user", "kind=tool-call");
        object.insert("contextRefs".into(), json!([forged]));
        assert_eq!(
            validate_context_refs(&scope, &object)
                .unwrap_err()
                .to_string(),
            DENIED
        );
    }

    #[test]
    fn slice_preserves_indices_and_utf8_across_escaped_page_boundaries() {
        let (ops, window) = fixture();
        let scope = ops.scope(&window);
        let mut object = request();
        object.insert("kinds".into(), json!(["assistant", "tool-result"]));
        object.insert("endIndex".into(), json!(2));
        let mut body = String::new();
        let mut cursors = BTreeSet::new();
        loop {
            let result = slice(&scope, &object).unwrap();
            assert!(serde_json::to_vec(&result).unwrap().len() <= 1024);
            assert_eq!(result["records"].as_array().unwrap().len(), 1);
            assert_eq!(result["records"][0]["index"], 1);
            let text = result["records"][0]["text"].as_str().unwrap();
            assert!(!text.is_empty());
            body.push_str(text);
            let Some(next) = result.get("nextCursor") else {
                break;
            };
            assert!(cursors.insert(next.as_str().unwrap().to_owned()));
            object.remove("endIndex");
            object.insert("cursor".into(), next.clone());
        }
        assert!(cursors.len() > 1);
        assert_eq!(body, scrub(ops.rows[1].2.clone(), &window));
        assert!(!body.contains("hidden-value"));
    }

    #[test]
    fn reject_pre_run_or_unbounded_snapshot() {
        let (mut ops, window) = fixture();
        ops.bytes = BOUNDS.bytes + 1;
        assert_eq!(
            slice(&ops.scope(&window), &request())
                .unwrap_err()
                .to_string(),
            BUDGET
        );
        ops.bytes = 8192;
        ops.rows[0].0 = window.start - 1;
        assert_eq!(
            slice(&ops.scope(&window), &request())
                .unwrap_err()
                .to_string(),
            DENIED
        );
    }

    #[test]
    fn tree_deduplicates_paginates_and_never_invents_usage_or_parent_edges() {
        let (mut ops, window) = fixture();
        let root = ops.nodes[0].clone();
        let child = Node {
            id: 1,
            parent: Some(0),
            accounting: Accounting::Additional,
            ..root.clone()
        };
        ops.nodes.extend([child.clone(), child]);
        for id in 2..40 {
            ops.nodes.push(Node {
                id,
                parent: Some(id - 1),
                accounting: Accounting::Included,
                ..root.clone()
            });
        }
        let scope = ops.scope(&window);
        let page = native_tree(&scope, None).unwrap();
        assert_eq!(page["rollup"], json!({"input":20,"cacheRead":6}));
        assert_eq!(page["nodes"].as_array().unwrap().len(), 32);
        let second = native_tree(&scope, page["nextCursor"].as_str()).unwrap();
        assert_eq!(second["nodes"].as_array().unwrap().len(), 8);
        assert_eq!(second["nodes"][0]["parentId"], page["nodes"][31]["id"]);
        assert!(!page.to_string().contains("private-"));
        ops.nodes[3].accounting = Accounting::Unknown;
        let partial = native_tree(&ops.scope(&window), None).unwrap();
        assert!(partial.get("rollup").is_none());
        assert_eq!(partial["coverage"], "partial");
        ops.nodes[3].parent = Some(39);
        assert!(native_tree(&ops.scope(&window), None).is_err());
        ops.nodes[3].parent = Some(77);
        assert!(native_tree(&ops.scope(&window), None).is_err());
        ops.nodes[3].parent = Some(1);
        ops.nodes[2].parent = Some(3);
        assert!(native_tree(&ops.scope(&window), None).is_err());
    }

    #[test]
    fn native_tree_delegates_lineage_and_coverage_rollup_to_acop() {
        let (mut ops, window) = fixture();
        let root = ops.nodes[0].clone();
        ops.nodes.push(Node {
            id: 1,
            parent: Some(0),
            accounting: Accounting::Additional,
            usage: Some(Counters::Delta(Usage {
                input: Some(5),
                cache_read: Some(1),
                ..Usage::default()
            })),
            ..root.clone()
        });
        ops.nodes.push(Node {
            id: 2,
            parent: Some(0),
            accounting: Accounting::Included,
            usage: Some(Counters::Delta(Usage {
                input: Some(7),
                cache_read: Some(2),
                ..Usage::default()
            })),
            ..root.clone()
        });
        ops.nodes.push(Node {
            id: 10,
            parent: Some(0),
            accounting: Accounting::Included,
            usage: None,
            ..root
        });
        let page = native_tree(&ops.scope(&window), None).unwrap();
        assert_eq!(page["coverage"], "observed");
        // Additional child 1 is summed with the root delta; Included child 2
        // is already in the parent figure and must not be added again.
        assert_eq!(page["rollup"], json!({"input":15,"cacheRead":4}));
        assert_eq!(page["nodes"][2]["usage"], json!({"input":7,"cacheRead":2}));
        // Siblings sort numerically (2 before 10), not lexicographically.
        assert!(page["nodes"][2]["id"].as_str().unwrap().starts_with("2."));
        assert!(page["nodes"][3]["id"].as_str().unwrap().starts_with("10."));
        assert!(
            page["nodes"][3]["parentId"]
                .as_str()
                .unwrap()
                .starts_with("0.")
        );

        ops.nodes[2].accounting = Accounting::Unknown;
        let partial = native_tree(&ops.scope(&window), None).unwrap();
        assert_eq!(partial["coverage"], "partial");
        assert!(partial.get("rollup").is_none());

        // A non-root cycle is rejected by ACOP lineage validation.
        ops.nodes[1].parent = Some(2);
        ops.nodes[2].parent = Some(1);
        assert_eq!(
            native_tree(&ops.scope(&window), None)
                .unwrap_err()
                .to_string(),
            UNAVAILABLE
        );
    }
}
