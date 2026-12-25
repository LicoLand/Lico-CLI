//! The product binding for Registrar's single-binary service lifecycle.
use crate::{
    McpApplication,
    application::{SubagentMcpApplication, production_application, server_definition},
    private_state,
};
use anyhow::{Context, Result, ensure};
use fairliny_registrar::{
    ContextField, lifecycle::EmbeddedLifecycleConfig, transport::EmbeddedServiceSpec,
};
use lico_foundation::platform::{launch, paths};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Read;

fn service_spec() -> Result<EmbeddedServiceSpec<SubagentMcpApplication>> {
    private_state::configure_writer()?;
    let app = production_application()?;
    let callers = app.caller_providers();
    let room_effects = lico_application::room::CAPABILITIES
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

fn verify_payload(expected: &str) -> Result<()> {
    let mut file = std::fs::File::open(std::env::current_exe()?)?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    ensure!(
        format!("sha256:{:x}", hash.finalize()) == expected,
        "mcp_payload_digest_mismatch"
    );
    Ok(())
}

pub fn execute(action: &str) -> Result<Value> {
    let mut serve_args = vec!["service".into(), "serve".into()];
    if matches!(action, "start" | "reload" | "serve") {
        let options = launch::options();
        if let Some(digest) = &options.approved_digest {
            verify_payload(digest)?;
            serve_args.extend(["--approved-digest".into(), digest.clone()]);
        }
        let cli = options
            .cli_path
            .as_ref()
            .context("mcp_cli_binary_required")?;
        let root = paths::portable_data_dir_read_only()?;
        serve_args.extend([
            "--data-home".into(),
            root.to_str().context("mcp_data_home_invalid")?.to_owned(),
            "--cli-path".into(),
            cli.to_str().context("mcp_cli_path_invalid")?.to_owned(),
        ]);
    }
    private_state::configure_reader()?;
    let result = EmbeddedLifecycleConfig {
        // Registrar pins its own re-exec independently of the host's payload approval.
        approved_digest_env: "FLR_APPROVED_DIGEST",
        serve_args,
    }
    .execute(action, service_spec)?;
    // A successor with an unverified lease is not proof that the data home
    // drained. Do not convert this Registrar-only detail into a clean stop.
    ensure!(result.get("handoff").is_none(), "mcp_stop_unconfirmed");
    Ok(json!({"service": "subagents", "state": result["status"]}))
}
