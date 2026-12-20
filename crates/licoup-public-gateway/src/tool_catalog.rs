use anyhow::{Result, anyhow, ensure};
use licoup_application::room::{CAPABILITIES, RoomCapability};
use serde_json::Value;

pub const SUBAGENT_NAMES: &[&str] = &[
    "lico_subagents_list",
    "lico_subagent_probe",
    "lico_subagent_delegate",
    "lico_subagent_continue",
    "lico_subagent_cancel",
];

pub const REMOTE_TOOL_NAMES: &[&str] = &licoup_application::room::with_room_names::<
    { SUBAGENT_NAMES.len() + CAPABILITIES.len() },
>(SUBAGENT_NAMES);

pub fn admitted_catalog(value: &Value) -> Result<Vec<Value>> {
    let tools = value["tools"]
        .as_array()
        .ok_or_else(|| anyhow!("mcp_cli_catalog_invalid"))?;
    // A separately installed gateway can serve an older CLI. Once the CLI
    // advertises any room tool, require the complete matching capability set.
    let room_count = tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .filter(|name| name.starts_with("lico_prism_"))
        .count();
    let expected = if room_count > 0 {
        ensure!(room_count == CAPABILITIES.len(), "mcp_cli_catalog_invalid");
        REMOTE_TOOL_NAMES
    } else {
        SUBAGENT_NAMES
    };
    expected
        .iter()
        .copied()
        .map(|name| {
            let mut matches = tools.iter().filter(|tool| tool["name"] == name);
            let tool = matches
                .next()
                .ok_or_else(|| anyhow!("mcp_cli_catalog_invalid"))?;
            let schema = &tool["inputSchema"];
            ensure!(
                matches.next().is_none()
                    && schema["type"] == "object"
                    && schema["additionalProperties"] == false
                    && schema["properties"].is_object(),
                "mcp_cli_catalog_invalid"
            );
            if let Some(descriptor) = RoomCapability::by_name(name) {
                ensure!(
                    descriptor.tool()["inputSchema"] == *schema
                        && tool
                            .get("effect")
                            .is_none_or(|flag| flag.as_bool() == Some(descriptor.effect))
                        && tool
                            .get("control")
                            .is_none_or(|flag| flag.as_bool() == Some(false)),
                    "mcp_cli_catalog_invalid"
                );
            }
            Ok(tool.clone())
        })
        .collect()
}
