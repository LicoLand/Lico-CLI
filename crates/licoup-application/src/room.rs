//! Shared capability definitions for synchronous room operations.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RoomOperation {
    Roster,
    Summon,
    Prepare,
    Inspect,
    Promote,
    Discard,
    BlackboardRead,
    BlackboardWrite,
}

use RoomOperation::*;

#[derive(Clone, Copy)]
enum Field {
    Text,
    BoardText,
    TextList,
    Flag,
    Posture,
    Timeout,
    VerifyCommand,
}

use Field::*;

impl Field {
    fn schema(self) -> Value {
        match self {
            Text => json!({"type":"string","minLength":1}),
            BoardText => {
                json!({"type":"string","maxLength":32768,"description":"Up to 32768 UTF-8 bytes. Empty text clears the board."})
            }
            TextList => json!({"type":"array","items":Text.schema()}),
            Flag => json!({"type":"boolean"}),
            Posture => json!({"type":"string","enum":["backstage","workcard","speech"]}),
            Timeout => json!({"type":"integer","minimum":0}),
            VerifyCommand => json!({"oneOf":[Text.schema(),TextList.schema()]}),
        }
    }

    fn accepts(self, value: &Value) -> bool {
        match self {
            Text => value
                .as_str()
                .is_some_and(|s| !s.trim().is_empty() && !s.contains('\0')),
            // The store checks UTF-8 bytes so every transport gets the same
            // blackboard_too_large error rather than a generic schema error.
            BoardText => value.as_str().is_some_and(|s| !s.contains('\0')),
            TextList => value
                .as_array()
                .is_some_and(|items| items.iter().all(|v| Text.accepts(v))),
            Flag => value.is_boolean(),
            Posture => self.schema()["enum"]
                .as_array()
                .is_some_and(|values| values.contains(value)),
            Timeout => value.is_u64(),
            VerifyCommand => Text.accepts(value) || TextList.accepts(value),
        }
    }
}

pub struct RoomCapability {
    pub operation: RoomOperation,
    pub action: &'static str,
    pub name: &'static str,
    pub effect: bool,
    description: &'static str,
    fields: &'static [(&'static str, Field)],
    required: &'static [&'static str],
}

pub const CAPABILITIES: &[RoomCapability] = &[
    RoomCapability {
        operation: Roster,
        action: "conversation.room.roster",
        name: "lico_prism_roster",
        effect: false,
        description: "Inspect local specialists, model tiers, reasoning efforts, cached quota and worktrees. Set refreshModels to query installed model lists.",
        fields: &[("conversationId", Text), ("refreshModels", Flag)],
        required: &[],
    },
    RoomCapability {
        operation: Summon,
        action: "conversation.room.summon",
        name: "lico_prism_summon",
        effect: true,
        description: "Ask a specialist for one turn. Choose backstage, workcard or speech, selected event IDs, native permission mode and an optional sandbox.",
        fields: &[
            ("conversationId", Text),
            ("agentId", Text),
            ("prompt", Text),
            ("model", Text),
            ("displayName", Text),
            ("reasoningEffort", Text),
            ("posture", Posture),
            ("sourceEventIds", TextList),
            ("sandboxId", Text),
            ("workingDirectory", Text),
            ("permissionMode", Text),
            ("readOnly", Flag),
            ("freshSession", Flag),
            ("timeoutMs", Timeout),
            ("dryRun", Flag),
        ],
        required: &["conversationId", "agentId", "prompt"],
    },
    RoomCapability {
        operation: Prepare,
        action: "conversation.room.sandbox.prepare",
        name: "lico_prism_sandbox_prepare",
        effect: true,
        description: "Snapshot a Git checkout including dirty files. Optionally fence promotion to source-relative allowedPaths.",
        fields: &[
            ("conversationId", Text),
            ("sourceDirectory", Text),
            ("specialist", Text),
            ("allowedPaths", TextList),
        ],
        required: &["sourceDirectory"],
    },
    RoomCapability {
        operation: Inspect,
        action: "conversation.room.sandbox.inspect",
        name: "lico_prism_sandbox_inspect",
        effect: true,
        description: "Inspect workspace changes and scope violations. Optional verifyArgs runs a trusted program and arguments without a shell.",
        fields: &[
            ("conversationId", Text),
            ("sandboxId", Text),
            ("verifyArgs", TextList),
            ("verifyCommand", VerifyCommand),
        ],
        required: &["sandboxId"],
    },
    RoomCapability {
        operation: Promote,
        action: "conversation.room.sandbox.promote",
        name: "lico_prism_sandbox_promote",
        effect: true,
        description: "Apply the checked, in-scope patch from a worktree to its original checkout.",
        fields: &[("conversationId", Text), ("sandboxId", Text)],
        required: &["sandboxId"],
    },
    RoomCapability {
        operation: Discard,
        action: "conversation.room.sandbox.discard",
        name: "lico_prism_sandbox_discard",
        effect: true,
        description: "Remove a private worktree without modifying its original checkout.",
        fields: &[("conversationId", Text), ("sandboxId", Text)],
        required: &["sandboxId"],
    },
    RoomCapability {
        operation: BlackboardRead,
        action: "conversation.room.blackboard.read",
        name: "lico_prism_blackboard_read",
        effect: false,
        description: "Read shared notes and their revision in the current conversation.",
        fields: &[("conversationId", Text)],
        required: &["conversationId"],
    },
    RoomCapability {
        operation: BlackboardWrite,
        action: "conversation.room.blackboard.write",
        name: "lico_prism_blackboard_write",
        effect: true,
        description: "Replace the current room's notes, or use clear:true to erase them. Pass expectedRevision to avoid conflicting writes.",
        fields: &[
            ("conversationId", Text),
            ("content", BoardText),
            ("clear", Flag),
            ("expectedRevision", Timeout),
            ("authorMembershipId", Text),
        ],
        required: &["conversationId"],
    },
];

impl RoomOperation {
    pub const fn capability(self) -> &'static RoomCapability {
        &CAPABILITIES[self as usize]
    }
}

/// Preserve the public constant name slices without a second room inventory.
pub const fn with_room_names<const N: usize>(base: &[&'static str]) -> [&'static str; N] {
    assert!(N == base.len() + CAPABILITIES.len());
    let mut names = [""; N];
    let mut i = 0;
    while i < N {
        names[i] = if i < base.len() {
            base[i]
        } else {
            CAPABILITIES[i - base.len()].name
        };
        i += 1;
    }
    names
}

impl RoomCapability {
    pub fn by_action(action: &str) -> Option<&'static Self> {
        CAPABILITIES.iter().find(|op| op.action == action)
    }

    pub fn by_name(name: &str) -> Option<&'static Self> {
        CAPABILITIES.iter().find(|op| op.name == name)
    }

    pub fn accepts(&self, args: &Map<String, Value>, with_action: bool) -> bool {
        self.required.iter().all(|key| args.contains_key(*key))
            && args.iter().all(|(key, value)| {
                if with_action && key == "action" {
                    return value == self.action;
                }
                self.fields
                    .iter()
                    .any(|(field, kind)| key == field && kind.accepts(value))
            })
    }

    pub fn tool(&self) -> Value {
        let properties: Map<_, _> = self
            .fields
            .iter()
            .map(|(name, kind)| ((*name).to_owned(), kind.schema()))
            .collect();
        json!({"name":self.name,"description":self.description,
            "inputSchema":{"type":"object","additionalProperties":false,"properties":properties,"required":self.required}})
    }
}

pub fn catalog() -> Value {
    let tools: Vec<_> = CAPABILITIES
        .iter()
        .map(|descriptor| {
            let mut tool = descriptor.tool();
            tool["effect"] = json!(descriptor.effect);
            tool["control"] = json!(false);
            tool
        })
        .collect();
    json!({"schema":"flr.catalog.v1","tools":tools})
}

/// The conversation host accepts only these stable room verdicts on either
/// side of its private transport, never raw Git, driver or filesystem errors.
pub fn error_code(code: &str) -> Option<&'static str> {
    const CODES: &[&str] = &[
        "blackboard_too_large",
        "blackboard_revision_conflict",
        "blackboard_write_forbidden",
        "invalid_verify_command",
        "sandbox_conversation_mismatch",
        "sandbox_unsafe_symlink",
        "conversation_event_not_found",
        "mention_event_mismatch",
        "subagent_caller_invalid",
        "sandbox_verification_failed",
        "sandbox_busy",
        "invalid_working_directory",
        "invalid_summon_posture",
        "invalid_allowed_paths",
        "invalid_sandbox_id",
        "sandbox_not_found",
        "sandbox_already_promoted",
        "sandbox_empty_diff",
        "sandbox_scope_violation",
        "sandbox_git_repository_required",
        "sandbox_source_directory_invalid",
        "sandbox_worktree_missing",
        "sandbox_manifest_corrupt",
        "sandbox_path_encoding_invalid",
        "sandbox_git_failed",
    ];
    CODES.iter().copied().find(|candidate| *candidate == code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_descriptors_round_trip_and_all_scope_checks_are_effectful() {
        for capability in CAPABILITIES {
            assert_eq!(capability.operation.capability().name, capability.name);
            assert_eq!(
                RoomCapability::by_action(capability.action)
                    .unwrap()
                    .operation,
                capability.operation
            );
            assert_eq!(
                RoomCapability::by_name(capability.name).unwrap().operation,
                capability.operation
            );
            assert_eq!(
                capability.effect,
                !matches!(capability.operation, Roster | BlackboardRead)
            );
            let args = capability
                .required
                .iter()
                .map(|k| ((*k).to_owned(), json!("fixture")))
                .collect::<Map<_, _>>();
            assert!(capability.accepts(&args, false));
            let mut invalid = args;
            invalid.insert("extra".to_owned(), json!(true));
            assert!(!capability.accepts(&invalid, false));
        }
    }
}
