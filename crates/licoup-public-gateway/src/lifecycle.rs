//! The product binding for Registrar's single-binary service lifecycle.
use crate::{
    McpApplication,
    application::{SubagentMcpApplication, production_application, server_definition},
    private_state,
};
use anyhow::{Result, ensure};
use fairliny_registrar::{
    ContextField, lifecycle::EmbeddedLifecycleConfig, transport::EmbeddedServiceSpec,
};
use serde_json::{Value, json};

fn service_spec() -> Result<EmbeddedServiceSpec<SubagentMcpApplication>> {
    private_state::configure_writer()?;
    let app = production_application()?;
    let callers = app.caller_providers();
    let room_effects = licoup_application::room::CAPABILITIES
        .iter()
        .filter(|descriptor| descriptor.effect && app.has_tool(descriptor.name))
        .map(|descriptor| descriptor.name.to_owned())
        .collect::<Vec<_>>();
    let mut spec = EmbeddedServiceSpec::new(app, server_definition(), callers);
    spec.context_headers = vec![
        ContextField::new(
            "conversationId",
            "x-licoup-conversation-id",
            "LICOUP_MCP_CONVERSATION_ID",
        )?,
        ContextField::new(
            "membershipId",
            "x-licoup-membership-id",
            "LICOUP_MCP_MEMBERSHIP_ID",
        )?,
        ContextField::new(
            "parentDispatchId",
            "x-licoup-parent-dispatch-id",
            "LICOUP_MCP_PARENT_DISPATCH_ID",
        )?,
        ContextField::new(
            "prismRunLineage",
            "x-licoup-prism-run-lineage",
            "PRISM_RUN_LINEAGE",
        )?,
    ];
    // Cancellation both changes native state (never replay it) and has a
    // reserved control slot independent of ordinary tool admissions.
    spec.effect_tools = [
        "lico_subagent_delegate",
        "lico_subagent_continue",
        "lico_subagent_cancel",
    ]
    .map(String::from)
    .into();
    spec.effect_tools.extend(room_effects);
    spec.control_tools.push("lico_subagent_cancel".into());
    Ok(spec)
}

pub fn execute(action: &str) -> Result<Value> {
    private_state::configure_reader()?;
    let result = EmbeddedLifecycleConfig {
        approved_digest_env: "LICOUP_MCP_APPROVED_DIGEST",
        serve_args: vec!["service".into(), "serve".into()],
    }
    .execute(action, service_spec)?;
    // A successor with an unverified lease is not proof that the data home
    // drained. Do not convert this Registrar-only detail into a clean stop.
    ensure!(result.get("handoff").is_none(), "mcp_stop_unconfirmed");
    Ok(json!({"service": "subagents", "state": result["status"]}))
}
