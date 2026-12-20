//! Shared lightweight command types and bulkhead helpers for LicoUp CLI domains.
//!
//! This crate intentionally has zero heavy dependencies (only `serde` and
//! `serde_json`) and zero dependencies on any domain command crate or runtime
//! library so every `licoup-cmd-*` crate stays isolated and independently
//! testable.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// The 8 orthogonal top-level CLI domains ("先找入口，再选通道").
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DomainId {
    Targets,
    Statistics,
    Gateway,
    Network,
    Extensions,
    Conversation,
    Migrate,
    System,
}

impl DomainId {
    /// All canonical top-level domains in display/catalog order.
    pub const ALL: [Self; 8] = [
        Self::Targets,
        Self::Statistics,
        Self::Gateway,
        Self::Network,
        Self::Extensions,
        Self::Conversation,
        Self::Migrate,
        Self::System,
    ];

    /// Canonical `argv[1]` prefix string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Targets => "targets",
            Self::Statistics => "statistics",
            Self::Gateway => "gateway",
            Self::Network => "network",
            Self::Extensions => "extensions",
            Self::Conversation => "conversation",
            Self::Migrate => "migrate",
            Self::System => "system",
        }
    }

    /// Resolve a canonical top-level domain from `argv[1]`.
    pub fn from_prefix(arg: &str) -> Option<Self> {
        match arg {
            "targets" => Some(Self::Targets),
            "statistics" => Some(Self::Statistics),
            "gateway" => Some(Self::Gateway),
            "network" => Some(Self::Network),
            "extensions" => Some(Self::Extensions),
            "conversation" => Some(Self::Conversation),
            "migrate" => Some(Self::Migrate),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

impl fmt::Display for DomainId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Execution channel used by a domain.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DomainChannel {
    /// Short-lived isolated OS process invocation with zero shared RPC pipe.
    OneShot,
    /// Dedicated bidirectional stdio JSON-RPC 2.0 stream (`conversation serve --stdio`).
    StdioRpc,
}

/// Data-home locking policy for a domain or route.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockPolicy {
    /// Zero global file lock at dispatch time.
    None,
    /// Exclusive data-home relocation/backup barrier acquired only for the mutation.
    ExclusiveDataHome,
}

/// One canonical domain command route and its legacy admitted argv target.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteSpec {
    /// Full canonical path including the top-level domain prefix.
    pub path: &'static [&'static str],
    /// Existing admitted path in `licoup::ffi::commands` (empty for process-mode
    /// entries or pluggable bridge hooks like `migrate`).
    pub legacy_path: &'static [&'static str],
    /// Whether this specific route requires the exclusive data-home barrier.
    pub lock_policy: LockPolicy,
    /// Concise human-readable description.
    pub summary: &'static str,
}

/// Declarative descriptor published in `licoup commands --json`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DomainDescriptor {
    pub id: DomainId,
    pub prefix: &'static str,
    pub channel: DomainChannel,
    pub default_lock_policy: LockPolicy,
    pub summary: &'static str,
    pub routes: &'static [RouteSpec],
}

/// Incoming command invocation envelope passed to a domain crate.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandRequest {
    pub domain: DomainId,
    /// Arguments after the top-level domain prefix (without trailing `--json`).
    pub args: Vec<String>,
    pub json_output: bool,
}

/// Structured, fail-closed domain error returned across bulkhead boundaries.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandError {
    pub code: String,
    pub domain: String,
    pub message: String,
}

impl CommandError {
    pub fn new(domain: DomainId, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            domain: domain.as_str().to_owned(),
            message: message.into(),
        }
    }

    pub fn unknown_command(domain: DomainId, sub_args: &[String]) -> Self {
        let joined = if sub_args.is_empty() {
            "<none>".to_owned()
        } else {
            sub_args.join(" ")
        };
        Self::new(
            domain,
            "cli_command_unknown",
            format!("unknown {} subcommand: {joined}", domain.as_str()),
        )
    }

    pub fn panicked(domain: DomainId) -> Self {
        Self::new(
            domain,
            "domain_panicked",
            format!(
                "{} domain execution panicked and was contained",
                domain.as_str()
            ),
        )
    }

    /// Standard JSON envelope for `--json` CLI failures.
    pub fn to_error_json(&self) -> Value {
        json!({
            "ok": false,
            "error": {
                "code": self.code,
                "domain": self.domain,
                "message": self.message,
            }
        })
    }
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}:{}] {}", self.domain, self.code, self.message)
    }
}

impl std::error::Error for CommandError {}

/// Successful outcome of a domain command execution.
#[derive(Clone, Debug, PartialEq)]
pub enum CommandResponse {
    Json(Value),
    Usage(Value),
    Streamed,
}

/// Result of resolving canonical domain arguments to a route and legacy argv.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RouteResolution {
    pub domain: DomainId,
    pub canonical_args: Vec<String>,
    pub legacy_args: Vec<String>,
    pub lock_policy: LockPolicy,
}

/// Run a domain operation inside a `catch_unwind` bulkhead so an unexpected
/// panic becomes a structured [`CommandError`] instead of crashing the caller.
pub fn run_with_bulkhead<T, F>(domain: DomainId, f: F) -> Result<T, CommandError>
where
    F: FnOnce() -> Result<T, CommandError>,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(result) => result,
        Err(_) => Err(CommandError::panicked(domain)),
    }
}

/// Strip a trailing `--json` output flag without modifying routing tokens.
pub fn strip_trailing_json(args: &[String]) -> (&[String], bool) {
    if args.last().is_some_and(|arg| arg == "--json") {
        (&args[..args.len() - 1], true)
    } else {
        (args, false)
    }
}

/// Match the longest canonical route whose sub-path (after the domain prefix)
/// matches the start of `sub_args`.
pub fn match_longest_route<'a>(
    routes: &'a [RouteSpec],
    sub_args: &[String],
) -> Option<&'a RouteSpec> {
    let mut best: Option<&RouteSpec> = None;
    let mut best_len = 0_usize;
    for route in routes {
        let sub_path = route.path.get(1..).unwrap_or(&[]);
        if sub_args.len() < sub_path.len() {
            continue;
        }
        let matches = sub_path
            .iter()
            .zip(sub_args.iter())
            .all(|(expected, actual)| *expected == actual.as_str());
        if matches && sub_path.len() >= best_len {
            best_len = sub_path.len();
            best = Some(route);
        }
    }
    best
}

/// Resolve `sub_args` (arguments after `<domain>`) against `descriptor`.
pub fn validate_domain_args(
    descriptor: &DomainDescriptor,
    sub_args: &[String],
) -> Result<RouteResolution, CommandError> {
    let (trimmed, _json) = strip_trailing_json(sub_args);
    let route = match_longest_route(descriptor.routes, trimmed)
        .ok_or_else(|| CommandError::unknown_command(descriptor.id, trimmed))?;
    let sub_path_len = route.path.len().saturating_sub(1);
    let tail = &trimmed[sub_path_len..];

    let mut canonical_args = Vec::with_capacity(route.path.len() + tail.len());
    canonical_args.extend(route.path.iter().map(|s| (*s).to_owned()));
    canonical_args.extend(tail.iter().cloned());

    let mut legacy_args = Vec::with_capacity(route.legacy_path.len() + tail.len());
    legacy_args.extend(route.legacy_path.iter().map(|s| (*s).to_owned()));
    legacy_args.extend(tail.iter().cloned());

    Ok(RouteResolution {
        domain: descriptor.id,
        canonical_args,
        legacy_args,
        lock_policy: route.lock_policy,
    })
}

/// If `args` starts with one of the descriptor's `legacy_path` prefixes, return
/// the corresponding canonical argv with remaining arguments preserved.
pub fn map_legacy_by_routes(routes: &[RouteSpec], args: &[String]) -> Option<Vec<String>> {
    let (trimmed, has_json) = strip_trailing_json(args);
    let mut best: Option<&RouteSpec> = None;
    let mut best_len = 0_usize;
    for route in routes {
        if route.legacy_path.is_empty() || trimmed.len() < route.legacy_path.len() {
            continue;
        }
        let matches = route
            .legacy_path
            .iter()
            .zip(trimmed.iter())
            .all(|(expected, actual)| *expected == actual.as_str());
        if matches && route.legacy_path.len() >= best_len {
            best_len = route.legacy_path.len();
            best = Some(route);
        }
    }
    let route = best?;
    let tail = &trimmed[route.legacy_path.len()..];
    let mut out = Vec::with_capacity(route.path.len() + tail.len() + usize::from(has_json));
    out.extend(route.path.iter().map(|s| (*s).to_owned()));
    out.extend(tail.iter().cloned());
    if has_json {
        out.push("--json".to_owned());
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bulkhead_contains_panics_as_structured_error() {
        let result: Result<(), CommandError> = run_with_bulkhead(DomainId::Targets, || {
            panic!("synthetic domain panic");
        });
        let err = result.expect_err("panic must be caught by bulkhead");
        assert_eq!(err.code, "domain_panicked");
        assert_eq!(err.domain, "targets");
        let payload = err.to_error_json();
        assert_eq!(payload["ok"], false);
        assert_eq!(payload["error"]["code"], "domain_panicked");
    }

    #[test]
    fn domain_id_round_trips_all_eight_prefixes() {
        assert_eq!(DomainId::ALL.len(), 8);
        for id in DomainId::ALL {
            assert_eq!(DomainId::from_prefix(id.as_str()), Some(id));
        }
        assert_eq!(DomainId::from_prefix("unknown"), None);
    }
}
