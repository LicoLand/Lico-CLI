//! Port for a pinned, bounded A4AA snapshot and its canonical ACOP projection.

use crate::OperatorError;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Node {
    /// Snapshot-local identity, deduplicated by codec/store/session or task. Root is 0.
    pub id: u64,
    pub parent: Option<u64>,
    pub state: NodeState,
    pub coverage: Coverage,
    pub usage: Option<Counters>,
    pub accounting: Accounting,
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
}

pub fn artifacts_for(agent_id: &str) -> Option<&'static dyn ArtifactOps> {
    let _dialect = crate::dialect_for(agent_id)?;
    // The pinned dialect exposes no bounded snapshot operator. A store card
    // alone does not establish an exact run window or bound a decoder.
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
            kind: match record.kind {
                a4aa::artifact::ArtifactKind::User => BodyKind::User,
                a4aa::artifact::ArtifactKind::Assistant => BodyKind::Assistant,
                a4aa::artifact::ArtifactKind::ToolCall => BodyKind::ToolCall,
                a4aa::artifact::ArtifactKind::ToolResult => BodyKind::ToolResult,
            },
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

fn map_artifact_error(error: a4aa::artifact::ArtifactError) -> OperatorError {
    match error {
        a4aa::artifact::ArtifactError::Budget => OperatorError::Budget,
        a4aa::artifact::ArtifactError::Identity => OperatorError::ScopeDenied,
        a4aa::artifact::ArtifactError::Unavailable | a4aa::artifact::ArtifactError::Unsupported => {
            OperatorError::Unavailable
        }
    }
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
        nodes: 4,
    };

    fn claude_transcript() -> Vec<u8> {
        [
            r#"{"sessionId":"sess-1","type":"user","message":{"role":"user","content":"hello"}}"#,
            r#"{"sessionId":"sess-1","type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"hi"},{"type":"tool_use","name":"Read","input":{"file_path":"/tmp/x"}}]}}"#,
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
    fn upstream_artifact_ops_resolve_cards_and_keep_unmapped_absent() {
        let claude = upstream_artifact_ops("claude-code").expect("claude card");
        assert_eq!(claude.card().id, "claude");
        let devin = upstream_artifact_ops("devin").expect("devin card");
        assert_eq!(devin.card().id, "devin");
        for absent in ["code", "unseen", "kiro", "cursor"] {
            assert!(upstream_artifact_ops(absent).is_none(), "{absent}");
        }
        assert!(artifacts_for("claude-code").is_none());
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
}
