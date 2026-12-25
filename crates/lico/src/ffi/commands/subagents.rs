//! The local Subagents surface: `licoup subagents catalog|execute`.
//!
//! `execute` is the lane the desktop, the agents and the independent MCP process
//! all reach delegated work through. It decodes one admitted tool invocation
//! into a [`lico_application`] command plus the caller claim it is made under,
//! and hands both to the shared facade. Nothing here reaches a domain owner:
//! there is one door, and this surface is one of the callers of it.
//!
//! The invocation envelope (`name`/`arguments`/`caller`) is this surface's own
//! wire shape, so it is decoded here and answered with the domain owner's own
//! receipt, or with the subagent error envelope when the facade refused.

use super::{AdmittedCommand, CliExecution};
use crate::domain::application_port;
use crate::domain::subagents::validate_tool_arguments;
use anyhow::{Result, anyhow};
use lico_application::{
    ActorClaim, ApplicationCommand, ApplicationFailure, AssistantCommand, CallbackDecision,
    CancelRequest, CommandResolution, DispatchRequest, SubagentCommand, TaskType,
};
use lico_public_gateway::{
    McpApplication, McpApplicationError, McpServerDefinition, McpServerEngine, McpToolCallContext,
    serve_stdio,
};
use serde_json::{Map, Value, json};
use std::io::{self, BufRead, Write};

use lico_public_gateway::tool_catalog;

const MCP_PROTOCOL_REVISION: &str = "2025-06-18";
const MCP_SERVER_NAME: &str = "lico-up-subagents";

/// Stable identifier of the error envelope this surface publishes.
const SUBAGENT_ERROR_SCHEMA: &str = "licoup.subagent.error.v1";

pub(super) fn handle_subagents_catalog(_: AdmittedCommand) -> Result<CliExecution> {
    Ok(CliExecution::Json(application_port::subagent_catalog()?))
}

pub(super) fn handle_subagents_execute(mut command: AdmittedCommand) -> Result<CliExecution> {
    let input = command
        .take_option_json("stdin-json")
        .ok_or_else(|| anyhow!("subagents_request_required"))?;
    Ok(CliExecution::Json(execute_invocation(input)?))
}

/// The lifecycle of the independent MCP process this surface supervises.
fn lifecycle(action: &str, binary: Option<&str>) -> Result<CliExecution> {
    let binary = binary.map(std::path::PathBuf::from);
    Ok(CliExecution::Json(
        crate::platform::mcp_service_process::execute(action, binary.as_deref())?,
    ))
}
pub(super) fn handle_mcp_start(command: AdmittedCommand) -> Result<CliExecution> {
    lifecycle("start", command.option_text("binary"))
}
pub(super) fn handle_mcp_stop(_: AdmittedCommand) -> Result<CliExecution> {
    lifecycle("stop", None)
}
pub(super) fn handle_mcp_reload(command: AdmittedCommand) -> Result<CliExecution> {
    lifecycle("reload", command.option_text("binary"))
}
pub(super) fn handle_mcp_status(_: AdmittedCommand) -> Result<CliExecution> {
    lifecycle("status", None)
}

pub(super) fn handle_mcp_stdio(command: AdmittedCommand) -> Result<CliExecution> {
    let caller_arg = command.option_text("caller");
    let env_caller = std::env::var("LICO_MCP_CALLER_PROVIDER")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| std::env::var("LICOUP_MCP_CALLER_PROVIDER").ok());
    let scope = CallerScopeEnv {
        conversation_id: read_nonempty_env("LICO_MCP_CONVERSATION_ID")
            .or_else(|| read_nonempty_env("LICOUP_MCP_CONVERSATION_ID")),
        membership_id: read_nonempty_env("LICO_MCP_MEMBERSHIP_ID")
            .or_else(|| read_nonempty_env("LICOUP_MCP_MEMBERSHIP_ID")),
        parent_dispatch_id: read_nonempty_env("LICO_MCP_PARENT_DISPATCH_ID")
            .or_else(|| read_nonempty_env("LICOUP_MCP_PARENT_DISPATCH_ID")),
        prism_run_lineage: std::env::var_os("PRISM_RUN_LINEAGE")
            .map(|value| {
                value
                    .into_string()
                    .map_err(|_| anyhow!("prism_scope_denied"))
            })
            .transpose()?
            .filter(|value| !value.is_empty()),
    };
    let _ = serve_mcp_stdio(
        caller_arg,
        env_caller.as_deref(),
        scope,
        io::stdin().lock(),
        io::stdout().lock(),
    )?;
    Ok(CliExecution::Streamed)
}

#[derive(Clone, Default)]
struct CallerScopeEnv {
    conversation_id: Option<String>,
    membership_id: Option<String>,
    parent_dispatch_id: Option<String>,
    prism_run_lineage: Option<String>,
}

fn read_nonempty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn resolve_mcp_caller_provider(
    caller_arg: Option<&str>,
    env_caller: Option<&str>,
) -> Result<String> {
    let arg = caller_arg.map(str::trim).filter(|value| !value.is_empty());
    let env = env_caller.map(str::trim).filter(|value| !value.is_empty());
    match (arg, env) {
        (Some(a), Some(e)) if a != e => Err(anyhow!("mcp_caller_conflict")),
        (Some(value), _) | (_, Some(value)) => Ok(value.to_owned()),
        (None, None) => Err(anyhow!("mcp_caller_required")),
    }
}

struct LocalMcpApplication {
    catalog: Vec<Value>,
}

impl LocalMcpApplication {
    fn from_catalog_value(catalog: &Value) -> Result<Self> {
        Ok(Self {
            catalog: tool_catalog::admitted_catalog(catalog)?,
        })
    }
}

impl McpApplication for LocalMcpApplication {
    type CallerContext = CallerScope;

    fn tool_catalog(&self) -> Vec<Value> {
        self.catalog.clone()
    }

    fn validate_tool_arguments(&self, name: &str, arguments: &Map<String, Value>) -> bool {
        self.catalog.iter().any(|tool| tool["name"] == name)
            && validate_tool_arguments(name, arguments)
    }

    fn call_tool(
        &self,
        context: McpToolCallContext<'_, CallerScope>,
        name: &str,
        arguments: &Map<String, Value>,
    ) -> std::result::Result<Value, McpApplicationError> {
        if !self.catalog.iter().any(|tool| tool["name"] == name) {
            return Err(McpApplicationError::permanent(
                "remote_operation_not_allowed",
                "admission",
            ));
        }
        let invocation = Invocation {
            name: name.to_owned(),
            arguments: arguments.clone(),
            caller: context.caller.clone(),
        };
        let command = invocation
            .command()
            .ok_or_else(|| McpApplicationError::permanent("subagents_request_invalid", "decode"))?;
        Ok(
            match application_port::execute_as(&invocation.caller.claim(), &command) {
                CommandResolution::Resolved(outcome) => outcome.payload,
                CommandResolution::Failed(failure) => failure_envelope(&failure),
            },
        )
    }
}

fn serve_mcp_stdio<R: BufRead, W: Write>(
    caller_arg: Option<&str>,
    env_caller: Option<&str>,
    scope: CallerScopeEnv,
    reader: R,
    writer: W,
) -> Result<W> {
    let provider_id = resolve_mcp_caller_provider(caller_arg, env_caller)?;
    let catalog =
        application_port::subagent_catalog().map_err(|failure| anyhow!("{}", failure.code))?;
    let admitted = catalog
        .get("callers")
        .and_then(Value::as_array)
        .is_some_and(|callers| {
            callers
                .iter()
                .any(|caller| caller.as_str() == Some(provider_id.as_str()))
        });
    if !admitted {
        return Err(anyhow!("mcp_caller_not_supported"));
    }
    let application = LocalMcpApplication::from_catalog_value(&catalog)?;
    let definition = McpServerDefinition {
        protocol_revision: MCP_PROTOCOL_REVISION,
        compatible_protocol_revisions: &["2025-11-25"],
        server_name: MCP_SERVER_NAME,
        server_version: env!("CARGO_PKG_VERSION"),
        max_message_bytes: lico_public_gateway::MAX_MCP_FRAME_BYTES,
    };
    let engine = McpServerEngine::new(definition, application)?;
    let caller = CallerScope {
        provider_id,
        conversation_id: scope.conversation_id,
        membership_id: scope.membership_id,
        parent_dispatch_id: scope.parent_dispatch_id,
        prism_run_lineage: scope.prism_run_lineage,
    };
    serve_stdio(&engine, &caller, reader, writer)
}

/// One admitted tool invocation, in the envelope both interfaces send.
///
/// The manual decoder below preserves the former `rename_all = "camelCase"`
/// wire contract without creating a second serde parser in the command layer.
struct Invocation {
    // The explicit wire keys below preserve `rename_all = "camelCase"`.
    name: String,
    arguments: Map<String, Value>,
    caller: CallerScope,
}

/// The scope the invoking adapter supplies for the call.
///
/// A conversation and a membership are present only when the adapter has them:
/// an inventory or a readiness probe carries neither. The domain owner decides
/// what an incomplete scope may do, and refuses it before any effect.
#[derive(Clone)]
struct CallerScope {
    provider_id: String,
    conversation_id: Option<String>,
    membership_id: Option<String>,
    parent_dispatch_id: Option<String>,
    prism_run_lineage: Option<String>,
}

fn optional_text(object: &Map<String, Value>, name: &str) -> Option<Option<String>> {
    match object.get(name) {
        None => Some(None),
        Some(Value::String(value)) => Some(Some(value.clone())),
        Some(_) => None,
    }
}

impl Invocation {
    fn decode(input: Value) -> Option<Self> {
        let object = input.as_object()?;
        if object
            .keys()
            .any(|key| !matches!(key.as_str(), "name" | "arguments" | "caller"))
        {
            return None;
        }
        Some(Self {
            name: object.get("name")?.as_str()?.to_owned(),
            arguments: object.get("arguments")?.as_object()?.clone(),
            caller: CallerScope::decode(object.get("caller")?)?,
        })
    }
}

impl CallerScope {
    fn decode(input: &Value) -> Option<Self> {
        let object = input.as_object()?;
        if object.keys().any(|key| {
            !matches!(
                key.as_str(),
                "providerId"
                    | "conversationId"
                    | "membershipId"
                    | "parentDispatchId"
                    | "prismRunLineage"
            )
        }) {
            return None;
        }
        Some(Self {
            provider_id: object.get("providerId")?.as_str()?.to_owned(),
            conversation_id: optional_text(object, "conversationId")?,
            membership_id: optional_text(object, "membershipId")?,
            parent_dispatch_id: optional_text(object, "parentDispatchId")?,
            prism_run_lineage: optional_text(object, "prismRunLineage")?,
        })
    }

    fn claim(&self) -> ActorClaim {
        ActorClaim::Membership {
            provider_id: self.provider_id.clone(),
            conversation_id: self.conversation_id.clone(),
            membership_id: self.membership_id.clone(),
            parent_dispatch_id: self.parent_dispatch_id.clone(),
            prism_run_lineage: self.prism_run_lineage.clone(),
        }
    }
}

/// Run one invocation through the shared facade and publish its result.
fn execute_invocation(input: Value) -> Result<Value> {
    let invocation =
        Invocation::decode(input).ok_or_else(|| anyhow!("subagents_request_invalid"))?;
    let command = invocation
        .command()
        .ok_or_else(|| anyhow!("subagents_request_invalid"))?;
    Ok(
        match application_port::execute_as(&invocation.caller.claim(), &command) {
            CommandResolution::Resolved(outcome) => outcome.payload,
            CommandResolution::Failed(failure) => failure_envelope(&failure),
        },
    )
}

impl Invocation {
    /// The typed command one admitted tool name asks for.
    ///
    /// Arguments are checked against the domain owner's own tool schema first,
    /// so a call the owner would not admit is refused before a command is built
    /// out of it.
    fn command(&self) -> Option<ApplicationCommand> {
        if !validate_tool_arguments(&self.name, &self.arguments) {
            return None;
        }
        if let Some(descriptor) = lico_application::room::RoomCapability::by_name(&self.name) {
            return Some(ApplicationCommand::Subagent(SubagentCommand::Room {
                operation: descriptor.operation,
                arguments: self.arguments.clone(),
            }));
        }
        Some(match self.name.as_str() {
            "lico_subagents_list" => ApplicationCommand::Subagent(SubagentCommand::List),
            "lico_subagent_probe" => ApplicationCommand::Subagent(SubagentCommand::Probe {
                agent_id: self.text("agentId")?,
            }),
            "lico_subagent_delegate" => {
                ApplicationCommand::Subagent(SubagentCommand::Delegate(self.dispatch()?))
            }
            "lico_subagent_continue" => {
                ApplicationCommand::Subagent(SubagentCommand::Continue(self.dispatch()?))
            }
            "lico_subagent_cancel" => {
                ApplicationCommand::Subagent(SubagentCommand::Cancel(CancelRequest {
                    conversation_id: self.text("conversationId"),
                    membership_id: self.text("membershipId"),
                    agent_id: self.text("agent"),
                }))
            }
            "lico_assistant_profiles" => {
                ApplicationCommand::Assistant(AssistantCommand::Profiles {
                    conversation_id: self.text("conversationId")?,
                    filters: self.arguments.get("filters").cloned(),
                })
            }
            "lico_assistant_workflow_execute" => {
                ApplicationCommand::Assistant(AssistantCommand::WorkflowExecute {
                    conversation_id: self.text("conversationId")?,
                    membership_id: self.text("membershipId")?,
                    workflow: self.arguments.get("workflow").cloned()?,
                    bindings: self.arguments.get("bindings").cloned()?,
                    filters: self
                        .arguments
                        .get("filters")
                        .cloned()
                        .unwrap_or(Value::Null),
                    input: self.arguments.get("input").cloned(),
                    idempotency_key: self.text("idempotencyKey")?,
                    decision: self.decision()?,
                })
            }
            "lico_assistant_workflow_inspect" => {
                ApplicationCommand::Assistant(AssistantCommand::WorkflowInspect {
                    run_id: self.text("runId")?,
                })
            }
            "lico_assistant_workflow_cancel" => {
                ApplicationCommand::Assistant(AssistantCommand::WorkflowCancel {
                    run_id: self.text("runId")?,
                })
            }
            _ => return None,
        })
    }

    fn text(&self, name: &str) -> Option<String> {
        self.arguments
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    fn number(&self, name: &str) -> Option<u64> {
        self.arguments.get(name).and_then(Value::as_u64)
    }

    fn dispatch(&self) -> Option<DispatchRequest> {
        Some(DispatchRequest {
            conversation_id: self.text("conversationId"),
            membership_id: self.text("membershipId"),
            agent_id: self.text("agent"),
            prompt: self.text("prompt")?,
            model: self.text("model"),
            reasoning_effort: self.text("reasoningEffort"),
            working_directory: self.text("workingDirectory"),
            task_type: self.task_type(),
            timeout_ms: self.number("timeoutMs"),
            // The schema admits both spellings of the same request, and the
            // owner reads either, so one of them is published back.
            timeout_unbounded: ["timeoutUnbounded", "unboundedTimeout"]
                .iter()
                .any(|key| self.arguments.get(*key).and_then(Value::as_bool) == Some(true)),
            max_stdout_bytes: self.number("maxStdoutBytes"),
            max_stderr_bytes: self.number("maxStderrBytes"),
        })
    }

    fn task_type(&self) -> Option<TaskType> {
        match self.text("taskType")?.as_str() {
            "frontend" => Some(TaskType::Frontend),
            "backend" => Some(TaskType::Backend),
            "retrieval" => Some(TaskType::Retrieval),
            "text" => Some(TaskType::Text),
            _ => None,
        }
    }

    /// The callback decision an execute call answers a parked wait with.
    ///
    /// The schema admits the decision and its state fields independently, so an
    /// incomplete answer is refused here rather than turned into a decision the
    /// caller never made.
    fn decision(&self) -> Option<Option<CallbackDecision>> {
        let Some(decision) = self.text("decision") else {
            return Some(None);
        };
        Some(Some(match decision.as_str() {
            "terminate" => CallbackDecision::Terminate,
            "advance" | "return" => {
                let state_id = self.text("callbackStateId")?;
                let state_visit = self
                    .number("callbackStateVisit")
                    .filter(|visit| *visit >= 1)?;
                if decision == "advance" {
                    CallbackDecision::Advance {
                        state_id,
                        state_visit,
                    }
                } else {
                    CallbackDecision::Return {
                        state_id,
                        state_visit,
                    }
                }
            }
            _ => return None,
        }))
    }
}

/// This surface's own envelope for a refusal.
///
/// The vocabulary is the one the surface already publishes, and the recovery is
/// the MCP projection of the neutral action, so a caller sees the same
/// `code`/`stage`/`retryable`/`recovery` it has always seen for the same cause.
fn failure_envelope(failure: &ApplicationFailure) -> Value {
    json!({
        "schemaVersion": SUBAGENT_ERROR_SCHEMA,
        "reasonCode": &failure.code,
        "stage": &failure.stage,
        "retryable": failure.retryable,
        "recovery": failure.recovery.mcp_wire(),
        "isError": true,
    })
}

#[cfg(test)]
mod tests {
    use super::super::{CliExecution, execute_cli};
    use super::*;
    use crate::domain::subagents::TOOL_NAMES;

    /// This surface decodes a request by tool name and the port names the work
    /// back to the owner by tool name. The two tables have to agree for every
    /// tool the owner publishes — not only for the ones a test happens to use.
    #[test]
    fn every_domain_tool_decodes_back_to_the_tool_it_was_asked_for() {
        for name in TOOL_NAMES {
            let invocation = decode(name, arguments_for(name));
            let command = invocation
                .command()
                .unwrap_or_else(|| panic!("{name} must decode"));
            let (translated, _) = match &command {
                ApplicationCommand::Subagent(command) => {
                    application_port::subagent_invocation(command)
                }
                ApplicationCommand::Assistant(command) => {
                    application_port::assistant_invocation(command)
                }
                ApplicationCommand::Conversation(_) | ApplicationCommand::Project(_) => {
                    panic!("{name} is not a tool")
                }
            };
            assert_eq!(translated, *name, "{name} decodes into another tool");
        }
        assert!(
            decode("lico_subagent_unknown", json!({}))
                .command()
                .is_none(),
            "a name the owner never published is not a command"
        );
    }

    #[test]
    fn a_call_that_breaks_the_owner_schema_is_refused() {
        let invocation = decode("lico_subagent_probe", json!({"agentId": "codex", "x": 1}));
        assert!(
            invocation.command().is_none(),
            "an argument the owner never admitted must not become a command"
        );
    }

    /// An adapter with no conversation for an inventory still calls it; the
    /// scope it does have is carried through unchanged.
    #[test]
    fn a_caller_scope_is_kept_exactly_as_the_adapter_supplied_it() {
        let bare = decode("lico_subagents_list", json!({}));
        assert_eq!(bare.caller.provider_id, "codex");
        assert_eq!(bare.caller.claim().conversation_id(), None);
        assert_eq!(bare.caller.claim().membership_id(), None);

        let scoped = decode_with(
            "lico_subagent_delegate",
            json!({"prompt": "work", "membershipId": "membership:worker"}),
            json!({
                "providerId": "codex",
                "conversationId": "conversation:one",
                "membershipId": "membership:worker",
                "parentDispatchId": "dispatch:parent",
            }),
        );
        let claim = scoped.caller.claim();
        assert_eq!(claim.conversation_id(), Some("conversation:one"));
        assert_eq!(claim.membership_id(), Some("membership:worker"));
        assert!(scoped.command().is_some());
    }

    #[test]
    fn only_a_bound_caller_can_carry_a_lineage_reference() {
        let name = "lico_prism_run_status";
        let args = json!({"conversationId":"room:one","runId":"summon:one"});
        let mut caller = json!({
            "providerId":"codex","conversationId":"room:one",
            "membershipId":"seat:one","prismRunLineage":"opaque:1"
        });
        let invocation = decode_with(name, args.clone(), caller.clone());
        let claim = invocation.caller.claim();
        assert!(claim.validate().is_ok());
        assert!(
            matches!(claim, ActorClaim::Membership{prism_run_lineage:Some(id),..} if id == "opaque:1")
        );
        let Some(ApplicationCommand::Subagent(command)) = invocation.command() else {
            panic!("expected a room command");
        };
        assert_eq!(
            application_port::subagent_invocation(&command).1,
            *args.as_object().unwrap()
        );
        let mut forged = args;
        forged["prismRunLineage"] = json!("opaque:1");
        assert!(decode(name, forged).command().is_none());
        for invalid in [json!(""), json!("a\nb"), json!("x".repeat(257))] {
            caller["prismRunLineage"] = invalid;
            let claim = CallerScope::decode(&caller).unwrap().claim();
            assert_eq!(claim.validate().unwrap_err().code(), "prism_scope_denied");
        }
        caller["prismRunLineage"] = Value::Null;
        assert!(CallerScope::decode(&caller).is_none());
        caller["prismRunLineage"] = json!("opaque:1");
        caller.as_object_mut().unwrap().remove("membershipId");
        assert!(
            CallerScope::decode(&caller)
                .unwrap()
                .claim()
                .validate()
                .is_err()
        );
    }

    #[test]
    fn mcp_inspect_does_not_admit_the_local_verification_alias() {
        for args in [
            json!({"sandboxId":"box:one","verifyArgs":["check"]}),
            json!({"sandboxId":"box:one","verifyCommand":"check"}),
        ] {
            assert!(
                decode("lico_prism_sandbox_inspect", args.clone())
                    .command()
                    .is_none()
            );
            assert!(
                decode("lico_prism_sandbox_verify", args)
                    .command()
                    .is_some()
            );
        }
    }

    /// A parked callback wait is answered with the state it answers; a terminal
    /// decision answers none. An incomplete answer is not a decision.
    #[test]
    fn only_a_complete_callback_decision_becomes_one() {
        let execute = |arguments| decode("lico_assistant_workflow_execute", arguments).command();
        let base = |decision: Value| {
            json!({
                "conversationId": "conversation:one",
                "membershipId": "membership:assistant",
                "workflow": {},
                "bindings": [],
                "idempotencyKey": "idem-1",
                "decision": decision,
            })
        };
        let mut advance = base(json!("advance"));
        advance["callbackStateId"] = json!("state:one");
        advance["callbackStateVisit"] = json!(2);
        assert!(execute(advance).is_some());

        let mut terminate = base(json!("terminate"));
        terminate["callbackStateId"] = json!("state:one");
        assert!(execute(terminate).is_some());

        assert!(
            execute(base(json!("advance"))).is_none(),
            "a parked decision without the state it answers is incomplete"
        );
        assert!(
            execute(base(json!("something-new"))).is_none(),
            "a decision the owner never published is not a decision"
        );
    }

    /// The invocation is this surface's own wire shape: a body with an extra
    /// field, or one missing its caller, is not a call the owner ever admitted.
    #[test]
    fn an_invocation_the_surface_never_published_is_refused_before_the_facade() {
        for input in [
            json!({"name": "lico_subagents_list", "arguments": {}}),
            json!({
                "name": "lico_subagents_list",
                "arguments": {},
                "caller": {"providerId": "codex", "authenticated": true},
            }),
            json!("not an object"),
        ] {
            assert_eq!(
                execute_invocation(input).unwrap_err().to_string(),
                "subagents_request_invalid"
            );
        }
    }

    /// The surface publishes the reason code it is given and the recovery the
    /// MCP vocabulary already uses, so a caller is told the same thing to do
    /// about the same cause.
    #[test]
    fn a_refusal_keeps_the_reason_code_and_projects_recovery() {
        for (failure, recovery) in [
            (
                ApplicationFailure::permanent("subagent_adapter_unavailable", "adapter/select"),
                "correct_request_and_retry",
            ),
            (
                ApplicationFailure::retryable(
                    "conversation_state_unavailable",
                    "conversation/store",
                ),
                "retry_after_recovery",
            ),
            (
                ApplicationFailure::uncertain(
                    "dispatch_reconciliation_required",
                    "dispatch/reconcile",
                ),
                "reconcile_before_retry",
            ),
        ] {
            let envelope = failure_envelope(&failure);
            assert_eq!(envelope["schemaVersion"], SUBAGENT_ERROR_SCHEMA);
            assert_eq!(envelope["reasonCode"], failure.code.as_str());
            assert_eq!(envelope["stage"], failure.stage.as_str());
            assert_eq!(envelope["retryable"], failure.retryable);
            assert_eq!(envelope["isError"], true);
            assert_eq!(envelope["recovery"], recovery);
        }
    }

    /// The whole surface, driven the way both interfaces drive it.
    ///
    /// The MCP process reaches delegated work by handing this exact argv to the
    /// CLI, so the argv is the cross-interface seam. A caller the mesh does not
    /// admit is refused by the facade's caller authority — before the domain
    /// owner is reached at all, and without a conversation host anywhere.
    #[test]
    fn the_admitted_cli_route_carries_an_invocation_to_the_facade() {
        let execution = execute_cli(vec![
            "subagents".to_owned(),
            "execute".to_owned(),
            "--stdin-json".to_owned(),
            json!({
                "name": "lico_subagent_delegate",
                "arguments": {"prompt": "work", "membershipId": "membership:worker"},
                "caller": {
                    "providerId": "not-a-provider",
                    "conversationId": "conversation:one",
                    "membershipId": "membership:worker",
                },
            })
            .to_string(),
        ])
        .expect("an admitted route answers with one JSON envelope");
        let CliExecution::Json(envelope) = execution else {
            panic!("subagents execute must print exactly one JSON envelope");
        };
        assert_eq!(envelope["schemaVersion"], SUBAGENT_ERROR_SCHEMA);
        assert_eq!(envelope["reasonCode"], "subagents_caller_invalid");
        assert_eq!(envelope["stage"], "caller/authorize");
        assert_eq!(envelope["retryable"], false);
        assert_eq!(envelope["isError"], true);
    }

    /// The catalog is the owner's published surface, not a second list kept by
    /// the interface.
    #[test]
    fn the_catalog_route_publishes_the_owners_own_tools() {
        let execution = execute_cli(vec!["subagents".to_owned(), "catalog".to_owned()])
            .expect("the catalog route is admitted without options");
        let CliExecution::Json(envelope) = execution else {
            panic!("subagents catalog must print exactly one JSON object");
        };
        let tools = envelope["tools"]
            .as_array()
            .expect("the catalog publishes a tool list");
        assert_eq!(tools.len(), TOOL_NAMES.len());
        assert!(
            envelope["callers"].is_array(),
            "the catalog publishes the admitted callers"
        );
    }

    /// One tool's minimum admissible arguments, as the owner's schema admits
    /// them.
    fn arguments_for(name: &str) -> Value {
        match name {
            "lico_prism_run_approve" => {
                return json!({"conversationId":"fixture","runId":"fixture","approvalId":"fixture","decision":"deny","reason":"fixture"});
            }
            "lico_prism_sandbox_verify" => {
                return json!({"sandboxId":"fixture","verifyArgs":["check"]});
            }
            "lico_prism_blackboard_patch" => {
                return json!({"conversationId":"fixture","key":"fixture","content":"note"});
            }
            "lico_prism_blackboard_write" => {
                return json!({"conversationId":"fixture","content":"note"});
            }
            _ => {}
        }
        if let Some(descriptor) = lico_application::room::RoomCapability::by_name(name) {
            return Value::Object(
                descriptor.tool()["inputSchema"]["required"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|key| (key.as_str().unwrap().to_owned(), json!("fixture")))
                    .collect(),
            );
        }
        match name {
            "lico_subagent_probe" => json!({"agentId": "codex"}),
            "lico_subagent_delegate" | "lico_subagent_continue" => {
                json!({"prompt": "work", "membershipId": "membership:worker"})
            }
            "lico_subagent_cancel" => json!({"membershipId": "membership:worker"}),
            "lico_assistant_profiles" => json!({"conversationId": "conversation:one"}),
            "lico_assistant_workflow_execute" => json!({
                "conversationId": "conversation:one",
                "membershipId": "membership:assistant",
                "workflow": {},
                "bindings": [],
                "idempotencyKey": "idem-1",
            }),
            "lico_assistant_workflow_inspect" | "lico_assistant_workflow_cancel" => {
                json!({"runId": "run:one"})
            }
            _ => json!({}),
        }
    }

    fn decode(name: &str, arguments: Value) -> Invocation {
        decode_with(name, arguments, json!({"providerId": "codex"}))
    }

    fn decode_with(name: &str, arguments: Value, caller: Value) -> Invocation {
        Invocation::decode(json!({
            "name": name,
            "arguments": arguments,
            "caller": caller,
        }))
        .expect("this surface's own envelope decodes")
    }

    #[test]
    fn mcp_stdio_rejects_missing_conflicting_and_unsupported_callers() {
        assert_eq!(
            resolve_mcp_caller_provider(None, None)
                .unwrap_err()
                .to_string(),
            "mcp_caller_required"
        );
        assert_eq!(
            resolve_mcp_caller_provider(Some("codex"), Some("claude-code"))
                .unwrap_err()
                .to_string(),
            "mcp_caller_conflict"
        );
        assert_eq!(
            resolve_mcp_caller_provider(Some("codex"), Some("codex")).unwrap(),
            "codex"
        );
        let unsupported = serve_mcp_stdio(
            Some("not-a-provider"),
            None,
            CallerScopeEnv::default(),
            std::io::Cursor::new(Vec::<u8>::new()),
            Vec::<u8>::new(),
        )
        .unwrap_err();
        assert_eq!(unsupported.to_string(), "mcp_caller_not_supported");
    }

    #[test]
    fn mcp_stdio_serves_initialize_tools_list_and_scoped_tool_call() {
        let requests = [
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": MCP_PROTOCOL_REVISION,
                    "capabilities": {},
                    "clientInfo": {"name": "licoup-test", "version": "0.1.0"}
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list"
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "lico_subagent_delegate",
                    "arguments": {"prompt": "work", "membershipId": "membership:worker"}
                }
            }),
        ]
        .into_iter()
        .map(|frame| frame.to_string())
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";

        let output = serve_mcp_stdio(
            Some("codex"),
            None,
            CallerScopeEnv::default(),
            std::io::Cursor::new(requests.into_bytes()),
            Vec::<u8>::new(),
        )
        .expect("mcp stdio serves framed requests");
        let lines = String::from_utf8(output)
            .expect("valid UTF-8 MCP frames")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("JSON-RPC frame"))
            .collect::<Vec<_>>();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["result"]["serverInfo"]["name"], MCP_SERVER_NAME);
        assert_eq!(lines[0]["result"]["protocolVersion"], MCP_PROTOCOL_REVISION);

        let tools = lines[1]["result"]["tools"]
            .as_array()
            .expect("tools/list array");
        let names = tools
            .iter()
            .map(|tool| tool["name"].as_str().expect("tool name"))
            .collect::<Vec<_>>();
        assert_eq!(names, tool_catalog::REMOTE_TOOL_NAMES);

        // Caller lacks a bound conversation, so the domain facade refuses
        // cleanly inside the MCP result envelope without spawning anything.
        assert_eq!(lines[2]["id"], 3);
        assert!(lines[2]["result"].is_object());
    }
}
