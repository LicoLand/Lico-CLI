mod composition;
mod continuity;
mod errors;
mod events;
mod interaction;
mod io;
mod model;
mod params;
mod probe;
mod protocol;
mod settings;
mod stdio_transport;
mod supervision;
mod support;

use super::errors::ProtocolFailure;
use super::errors::failure_from_response;
use super::events::{ACP_EVENT_CHANNEL_CAPACITY, read_protocol_messages};
use super::io::drain_stderr;
use super::model::{AcpDriverSpec, CapabilityProbe};
use super::params::{ProtocolConfig, RequestedSettings};
use super::probe::probe_acp;
use super::protocol::{
    AcpProtocol, FIRST_CONFIG_REQUEST_ID, INITIALIZE_REQUEST_ID, PROMPT_REQUEST_ID, ProtocolEffect,
    ProtocolPhase, SESSION_REQUEST_ID,
};
use super::session_plan::{AcpSessionPlan, reconcile_acp_session_id};
use super::settings::{
    ConfigChange, ConfigValue, plan_setting, requested_setting_stages, setting_applied,
};
use super::supervision::LaunchSpec;
use licoup_foundation::core::acp;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use support::*;

/// Plan every requested stage against one option snapshot — the same loop the
/// protocol runs per stage, so snapshot-level expectations exercise exactly
/// what the live turn runs.
fn plan_stages(
    settings: &RequestedSettings,
    options: &[Value],
    session_id: Option<&str>,
) -> Result<VecDeque<ConfigChange>, ProtocolFailure> {
    let mut changes = VecDeque::new();
    for stage in requested_setting_stages(settings) {
        if let Some(change) = plan_setting(&stage, options, session_id)? {
            changes.push_back(change);
        }
    }
    Ok(changes)
}
