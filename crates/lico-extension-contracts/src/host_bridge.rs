//! C14 (`host-bridge`): typed DTOs and bounded validators for bidirectional
//! plugin-host communication and `licoup.ui.page-resource.v1` page documents.
//!
//! Every payload crossing the bridge is pure bounded data: no executable code,
//! no script handlers, no secret values, and no domain-specific presets.

use std::collections::{BTreeMap, BTreeSet};

use lico_application::{ApplicationFailure, is_namespaced};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::refusal;
use crate::ui::PAGE_RESOURCE_V1;

const STAGE: &str = "extension/host-bridge";

/// Maximum serialized UTF-8 size of one `licoup.ui.page-resource.v1` document.
pub const MAX_PAGE_RESOURCE_BYTES: usize = 64 * 1024;
/// Maximum raw secret payload size crossing `host.custody.*`.
pub const MAX_CUSTODY_SECRET_BYTES: usize = 16 * 1024;
/// Maximum base64url-encoded secret payload length crossing `host.custody.*`.
pub const MAX_CUSTODY_BASE64_BYTES: usize = (MAX_CUSTODY_SECRET_BYTES * 4) / 3 + 4;
pub const MAX_PAGE_SECTIONS: usize = 32;
pub const MAX_PAGE_ACTIONS: usize = 16;
pub const MAX_PAGE_ITEMS: usize = 128;
pub const MAX_PAGE_COLUMNS: usize = 16;
pub const MAX_PAGE_ROWS: usize = 200;
pub const MAX_PAGE_STEPS: usize = 32;
pub const MAX_PAGE_FIELDS: usize = 64;
pub const MAX_PAGE_OPTIONS: usize = 64;
pub const MAX_TITLE_BYTES: usize = 200;
pub const MAX_DETAIL_BYTES: usize = 600;
pub const MAX_ID_BYTES: usize = 160;
pub const MAX_LABEL_BYTES: usize = 160;

pub const MAX_COLLAB_NODES: usize = 512;
pub const MAX_COLLAB_EDGES: usize = 2048;

/// Visual tone for banners, badges, summary values, and notifications.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PageTone {
    #[default]
    Neutral,
    Info,
    Success,
    Warning,
    Danger,
}

/// Visual emphasis for a declarative action button.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PageActionStyle {
    Primary,
    #[default]
    Secondary,
    Danger,
}

/// One opaque action trigger rendered by the host and routed back via `ui.action`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PageAction {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub style: PageActionStyle,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
}

impl PageAction {
    pub fn validate(&self, field: &str) -> Result<(), ApplicationFailure> {
        if !is_bounded_token(&self.id, MAX_ID_BYTES) {
            return Err(invalid_page(field));
        }
        if !is_bounded_text(&self.label, MAX_LABEL_BYTES) {
            return Err(invalid_page(field));
        }
        if self
            .target_id
            .as_deref()
            .is_some_and(|target| !is_bounded_token(target, MAX_ID_BYTES))
        {
            return Err(invalid_page(field));
        }
        Ok(())
    }
}

/// Top-of-page status banner.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PageBanner {
    #[serde(default)]
    pub tone: PageTone,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub actions: Vec<PageAction>,
}

impl PageBanner {
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if !is_bounded_text(&self.title, MAX_TITLE_BYTES) {
            return Err(invalid_page("banner.title"));
        }
        if self
            .detail
            .as_deref()
            .is_some_and(|detail| !is_bounded_text(detail, MAX_DETAIL_BYTES))
        {
            return Err(invalid_page("banner.detail"));
        }
        if self.actions.len() > MAX_PAGE_ACTIONS {
            return Err(invalid_page("banner.actions"));
        }
        for action in &self.actions {
            action.validate("banner.actions")?;
        }
        Ok(())
    }
}

/// One key-value summary item inside a `summary` section.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PageSummaryItem {
    pub label: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<PageTone>,
}

impl PageSummaryItem {
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if !is_bounded_text(&self.label, MAX_LABEL_BYTES) || self.value.len() > MAX_DETAIL_BYTES {
            return Err(invalid_page("sections.items"));
        }
        Ok(())
    }
}

/// Status badge rendered on a table row.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PageBadge {
    pub label: String,
    #[serde(default)]
    pub tone: PageTone,
}

impl PageBadge {
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if !is_bounded_text(&self.label, MAX_LABEL_BYTES) {
            return Err(invalid_page("sections.rows.badge"));
        }
        Ok(())
    }
}

/// One column header inside a `table` section.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PageTableColumn {
    pub key: String,
    pub label: String,
}

impl PageTableColumn {
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if !is_bounded_token(&self.key, MAX_ID_BYTES)
            || !is_bounded_text(&self.label, MAX_LABEL_BYTES)
        {
            return Err(invalid_page("sections.columns"));
        }
        Ok(())
    }
}

/// One row inside a `table` section, with optional status badge, detail text, and row actions.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PageTableRow {
    pub id: String,
    pub cells: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<PageBadge>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub actions: Vec<PageAction>,
}

impl PageTableRow {
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if !is_bounded_token(&self.id, MAX_ID_BYTES) {
            return Err(invalid_page("sections.rows.id"));
        }
        if self.cells.len() > MAX_PAGE_COLUMNS {
            return Err(invalid_page("sections.rows.cells"));
        }
        for (key, value) in &self.cells {
            if !is_bounded_token(key, MAX_ID_BYTES) || value.len() > MAX_DETAIL_BYTES {
                return Err(invalid_page("sections.rows.cells"));
            }
        }
        if let Some(badge) = &self.badge {
            badge.validate()?;
        }
        if self
            .detail
            .as_deref()
            .is_some_and(|detail| !is_bounded_text(detail, MAX_DETAIL_BYTES))
        {
            return Err(invalid_page("sections.rows.detail"));
        }
        if self.actions.len() > MAX_PAGE_ACTIONS {
            return Err(invalid_page("sections.rows.actions"));
        }
        for action in &self.actions {
            action.validate("sections.rows.actions")?;
        }
        Ok(())
    }
}

/// Status of one step in a `progress` section.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PageStepStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
    Skipped,
    Blocked,
    Cancelled,
}

/// One step in a `progress` section.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PageProgressStep {
    pub id: String,
    pub label: String,
    pub status: PageStepStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl PageProgressStep {
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if !is_bounded_token(&self.id, MAX_ID_BYTES)
            || !is_bounded_text(&self.label, MAX_LABEL_BYTES)
        {
            return Err(invalid_page("sections.steps"));
        }
        if self
            .detail
            .as_deref()
            .is_some_and(|detail| !is_bounded_text(detail, MAX_DETAIL_BYTES))
        {
            return Err(invalid_page("sections.steps.detail"));
        }
        Ok(())
    }
}

/// Supported isolated plugin setting field types.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PageSettingFieldType {
    Boolean,
    Text,
    Number,
    Select,
}

/// One option for a `select` setting field.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PageSelectOption {
    pub value: String,
    pub label: String,
}

impl PageSelectOption {
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if !is_bounded_token(&self.value, MAX_ID_BYTES)
            || !is_bounded_text(&self.label, MAX_LABEL_BYTES)
        {
            return Err(invalid_page("sections.fields.options"));
        }
        Ok(())
    }
}

/// One isolated plugin settings field inside a `settings` section.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PageSettingField {
    pub id: String,
    pub label: String,
    #[serde(rename = "type")]
    pub kind: PageSettingFieldType,
    #[serde(default)]
    pub value: Value,
    #[serde(default)]
    pub options: Vec<PageSelectOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_id: Option<String>,
}

impl PageSettingField {
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if !is_bounded_token(&self.id, MAX_ID_BYTES)
            || !is_bounded_text(&self.label, MAX_LABEL_BYTES)
        {
            return Err(invalid_page("sections.fields"));
        }
        if self
            .description
            .as_deref()
            .is_some_and(|description| !is_bounded_text(description, MAX_DETAIL_BYTES))
        {
            return Err(invalid_page("sections.fields.description"));
        }
        if self
            .action_id
            .as_deref()
            .is_some_and(|action_id| !is_bounded_token(action_id, MAX_ID_BYTES))
        {
            return Err(invalid_page("sections.fields.actionId"));
        }
        if self.options.len() > MAX_PAGE_OPTIONS {
            return Err(invalid_page("sections.fields.options"));
        }
        for option in &self.options {
            option.validate()?;
        }
        let value_ok = match self.kind {
            PageSettingFieldType::Boolean => self.value.is_null() || self.value.is_boolean(),
            PageSettingFieldType::Text => {
                self.value.is_null()
                    || self
                        .value
                        .as_str()
                        .is_some_and(|text| text.len() <= MAX_DETAIL_BYTES)
            }
            PageSettingFieldType::Number => self.value.is_null() || self.value.is_number(),
            PageSettingFieldType::Select => {
                !self.options.is_empty()
                    && (self.value.is_null()
                        || self.value.as_str().is_some_and(|selected| {
                            self.options.iter().any(|o| o.value == selected)
                        }))
            }
        };
        if !value_ok {
            return Err(invalid_page("sections.fields.value"));
        }
        Ok(())
    }
}

/// One typed content section inside a `licoup.ui.page-resource.v1` document.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum PageSection {
    Summary {
        id: String,
        title: String,
        #[serde(default)]
        items: Vec<PageSummaryItem>,
        #[serde(default)]
        actions: Vec<PageAction>,
    },
    Table {
        id: String,
        title: String,
        columns: Vec<PageTableColumn>,
        #[serde(default)]
        rows: Vec<PageTableRow>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            rename = "emptyLabel"
        )]
        empty_label: Option<String>,
        #[serde(default)]
        actions: Vec<PageAction>,
    },
    Progress {
        id: String,
        title: String,
        steps: Vec<PageProgressStep>,
        #[serde(default)]
        actions: Vec<PageAction>,
    },
    Settings {
        id: String,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        fields: Vec<PageSettingField>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            rename = "submitActionId"
        )]
        submit_action_id: Option<String>,
        #[serde(default)]
        actions: Vec<PageAction>,
    },
    Actions {
        id: String,
        title: String,
        actions: Vec<PageAction>,
    },
}

impl PageSection {
    pub fn id(&self) -> &str {
        match self {
            Self::Summary { id, .. }
            | Self::Table { id, .. }
            | Self::Progress { id, .. }
            | Self::Settings { id, .. }
            | Self::Actions { id, .. } => id,
        }
    }

    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        match self {
            Self::Summary {
                id,
                title,
                items,
                actions,
            } => {
                validate_section_header(id, title)?;
                if items.len() > MAX_PAGE_ITEMS {
                    return Err(invalid_page("sections.items"));
                }
                for item in items {
                    item.validate()?;
                }
                validate_actions(actions, "sections.actions")
            }
            Self::Table {
                id,
                title,
                columns,
                rows,
                empty_label,
                actions,
            } => {
                validate_section_header(id, title)?;
                if columns.is_empty() || columns.len() > MAX_PAGE_COLUMNS {
                    return Err(invalid_page("sections.columns"));
                }
                if rows.len() > MAX_PAGE_ROWS {
                    return Err(invalid_page("sections.rows"));
                }
                let mut column_keys = BTreeSet::new();
                for column in columns {
                    column.validate()?;
                    if !column_keys.insert(column.key.as_str()) {
                        return Err(invalid_page("sections.columns"));
                    }
                }
                let mut row_ids = BTreeSet::new();
                for row in rows {
                    row.validate()?;
                    if !row_ids.insert(row.id.as_str()) {
                        return Err(invalid_page("sections.rows.id"));
                    }
                }
                if empty_label
                    .as_deref()
                    .is_some_and(|label| !is_bounded_text(label, MAX_LABEL_BYTES))
                {
                    return Err(invalid_page("sections.emptyLabel"));
                }
                validate_actions(actions, "sections.actions")
            }
            Self::Progress {
                id,
                title,
                steps,
                actions,
            } => {
                validate_section_header(id, title)?;
                if steps.is_empty() || steps.len() > MAX_PAGE_STEPS {
                    return Err(invalid_page("sections.steps"));
                }
                let mut step_ids = BTreeSet::new();
                for step in steps {
                    step.validate()?;
                    if !step_ids.insert(step.id.as_str()) {
                        return Err(invalid_page("sections.steps"));
                    }
                }
                validate_actions(actions, "sections.actions")
            }
            Self::Settings {
                id,
                title,
                description,
                fields,
                submit_action_id,
                actions,
            } => {
                validate_section_header(id, title)?;
                if description
                    .as_deref()
                    .is_some_and(|text| !is_bounded_text(text, MAX_DETAIL_BYTES))
                {
                    return Err(invalid_page("sections.description"));
                }
                if fields.is_empty() || fields.len() > MAX_PAGE_FIELDS {
                    return Err(invalid_page("sections.fields"));
                }
                let mut field_ids = BTreeSet::new();
                for field in fields {
                    field.validate()?;
                    if !field_ids.insert(field.id.as_str()) {
                        return Err(invalid_page("sections.fields"));
                    }
                }
                if submit_action_id
                    .as_deref()
                    .is_some_and(|action_id| !is_bounded_token(action_id, MAX_ID_BYTES))
                {
                    return Err(invalid_page("sections.submitActionId"));
                }
                validate_actions(actions, "sections.actions")
            }
            Self::Actions { id, title, actions } => {
                validate_section_header(id, title)?;
                if actions.is_empty() {
                    return Err(invalid_page("sections.actions"));
                }
                validate_actions(actions, "sections.actions")
            }
        }
    }
}

/// A validated `licoup.ui.page-resource.v1` top-level plugin page document.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PageResourceDocument {
    pub schema: String,
    pub plugin_id: String,
    pub generation: u64,
    pub title: String,
    #[serde(default)]
    pub badge_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banner: Option<PageBanner>,
    #[serde(default)]
    pub sections: Vec<PageSection>,
    #[serde(default)]
    pub actions: Vec<PageAction>,
}

impl PageResourceDocument {
    /// Parse and validate a `licoup.ui.page-resource.v1` document from JSON.
    pub fn from_value(value: Value) -> Result<Self, ApplicationFailure> {
        let serialized = serde_json::to_vec(&value).map_err(|_| invalid_page("document"))?;
        if serialized.len() > MAX_PAGE_RESOURCE_BYTES {
            return Err(refusal::new("plugin_bridge_payload_too_large", STAGE).with_field("page"));
        }
        let document: Self = serde_json::from_value(value).map_err(|_| invalid_page("document"))?;
        document.validate()?;
        Ok(document)
    }

    /// Structural and size validation of one `PageResourceDocument`.
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if self.schema != PAGE_RESOURCE_V1 {
            return Err(invalid_page("schema"));
        }
        if !is_namespaced(&self.plugin_id) || self.plugin_id.len() > MAX_ID_BYTES {
            return Err(invalid_page("pluginId"));
        }
        if !is_bounded_text(&self.title, MAX_TITLE_BYTES) {
            return Err(invalid_page("title"));
        }
        if let Some(banner) = &self.banner {
            banner.validate()?;
        }
        if self.sections.len() > MAX_PAGE_SECTIONS {
            return Err(invalid_page("sections"));
        }
        let mut section_ids = BTreeSet::new();
        for section in &self.sections {
            section.validate()?;
            if !section_ids.insert(section.id()) {
                return Err(invalid_page("sections.id"));
            }
        }
        validate_actions(&self.actions, "actions")?;
        let serialized = serde_json::to_vec(self).map_err(|_| invalid_page("document"))?;
        if serialized.len() > MAX_PAGE_RESOURCE_BYTES {
            return Err(refusal::new("plugin_bridge_payload_too_large", STAGE).with_field("page"));
        }
        Ok(())
    }
}

/// Request sent to an extension's `ui.action` RPC method.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiActionRequest {
    pub action_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    #[serde(default)]
    pub values: BTreeMap<String, Value>,
}

impl UiActionRequest {
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if !is_bounded_token(&self.action_id, MAX_ID_BYTES) {
            return Err(refusal::new("ui_action_invalid", STAGE).with_field("actionId"));
        }
        if self
            .target_id
            .as_deref()
            .is_some_and(|target| !is_bounded_token(target, MAX_ID_BYTES))
        {
            return Err(refusal::new("ui_action_invalid", STAGE).with_field("targetId"));
        }
        let bytes = serde_json::to_vec(self)
            .map_err(|_| refusal::new("ui_action_invalid", STAGE).with_field("values"))?;
        if bytes.len() > MAX_PAGE_RESOURCE_BYTES {
            return Err(refusal::new("plugin_bridge_payload_too_large", STAGE).with_field("values"));
        }
        Ok(())
    }
}

/// Sandbox posture requested by an extension on `host.agent.execute`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostSandboxMode {
    ReadOnly,
    #[default]
    WorkspaceWrite,
    FullAccess,
}

/// Parameters for `host.agent.execute` (Extension -> Host).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostAgentExecuteRequest {
    pub workspace_path: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_profile: Option<String>,
    #[serde(default)]
    pub sandbox_mode: HostSandboxMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_s0: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telos_s_star: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

impl HostAgentExecuteRequest {
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if self.workspace_path.trim().is_empty() || self.workspace_path.contains('\0') {
            return Err(
                refusal::new("host_agent_execute_invalid", STAGE).with_field("workspacePath")
            );
        }
        if self.prompt.trim().is_empty() {
            return Err(refusal::new("host_agent_execute_invalid", STAGE).with_field("prompt"));
        }
        if self
            .role_profile
            .as_deref()
            .is_some_and(|role| role.trim().is_empty() || role.len() > MAX_ID_BYTES)
        {
            return Err(refusal::new("host_agent_execute_invalid", STAGE).with_field("roleProfile"));
        }
        if let Some(timeout_ms) = self.timeout_ms
            && (timeout_ms == 0 || timeout_ms > 3_600_000)
        {
            return Err(refusal::new("host_agent_execute_invalid", STAGE).with_field("timeoutMs"));
        }
        Ok(())
    }
}

/// Structured execution receipt returned by `host.agent.execute`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostAgentExecuteResult {
    pub session_id: String,
    pub exit_code: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_sha: Option<String>,
    pub output_summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_from_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_to_agent: Option<String>,
}

/// Parameters for `host.agent.cancel` (Extension -> Host).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostAgentCancelRequest {
    pub session_id: String,
}

impl HostAgentCancelRequest {
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if !is_bounded_token(&self.session_id, MAX_ID_BYTES) {
            return Err(refusal::new("host_agent_cancel_invalid", STAGE).with_field("sessionId"));
        }
        Ok(())
    }
}

/// Parameters for `host.notify.post` (Extension -> Host).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostNotifyPostRequest {
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub tone: PageTone,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_plugin_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_run_id: Option<String>,
}

impl HostNotifyPostRequest {
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if !is_bounded_text(&self.title, MAX_TITLE_BYTES) {
            return Err(refusal::new("host_notify_invalid", STAGE).with_field("title"));
        }
        if !is_bounded_text(&self.body, MAX_DETAIL_BYTES) {
            return Err(refusal::new("host_notify_invalid", STAGE).with_field("body"));
        }
        if self
            .target_plugin_id
            .as_deref()
            .is_some_and(|id| !is_namespaced(id))
        {
            return Err(refusal::new("host_notify_invalid", STAGE).with_field("targetPluginId"));
        }
        if self
            .target_run_id
            .as_deref()
            .is_some_and(|id| !is_bounded_token(id, MAX_ID_BYTES))
        {
            return Err(refusal::new("host_notify_invalid", STAGE).with_field("targetRunId"));
        }
        Ok(())
    }
}

/// Validate an opaque custody ref name matching `^[a-z0-9][a-z0-9._-]{0,127}$`.
pub fn is_valid_custody_ref(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 128
        && raw
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && raw.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

fn is_bounded_base64url(raw: &str) -> bool {
    raw.len() <= MAX_CUSTODY_BASE64_BYTES
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'='))
}

/// Parameters for `host.custody.get` and `host.custody.delete`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostCustodyRefRequest {
    #[serde(rename = "ref")]
    pub ref_name: String,
}

impl HostCustodyRefRequest {
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if !is_valid_custody_ref(&self.ref_name) {
            return Err(refusal::new("host_custody_ref_invalid", STAGE).with_field("ref"));
        }
        Ok(())
    }
}

/// Parameters for `host.custody.set` and `host.custody.setIfAbsent`.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostCustodySetRequest {
    #[serde(rename = "ref")]
    pub ref_name: String,
    pub secret_base64: String,
}

impl std::fmt::Debug for HostCustodySetRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostCustodySetRequest")
            .field("ref_name", &self.ref_name)
            .field("secret_base64", &"<redacted>")
            .finish()
    }
}

impl HostCustodySetRequest {
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if !is_valid_custody_ref(&self.ref_name) {
            return Err(refusal::new("host_custody_ref_invalid", STAGE).with_field("ref"));
        }
        if !is_bounded_base64url(&self.secret_base64) {
            return Err(
                refusal::new("host_custody_payload_invalid", STAGE).with_field("secretBase64")
            );
        }
        Ok(())
    }
}

/// Parameters for `host.custody.deleteIfMatches`.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostCustodyDeleteIfMatchesRequest {
    #[serde(rename = "ref")]
    pub ref_name: String,
    pub expected_base64: String,
}

impl std::fmt::Debug for HostCustodyDeleteIfMatchesRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostCustodyDeleteIfMatchesRequest")
            .field("ref_name", &self.ref_name)
            .field("expected_base64", &"<redacted>")
            .finish()
    }
}

impl HostCustodyDeleteIfMatchesRequest {
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if !is_valid_custody_ref(&self.ref_name) {
            return Err(refusal::new("host_custody_ref_invalid", STAGE).with_field("ref"));
        }
        if !is_bounded_base64url(&self.expected_base64) {
            return Err(
                refusal::new("host_custody_payload_invalid", STAGE).with_field("expectedBase64")
            );
        }
        Ok(())
    }
}

/// Allowed carrier owner values on `host.peer.*`.
pub fn is_valid_carrier_owner(owner: &str) -> bool {
    matches!(owner, "standalone" | "licoup-plugin" | "none")
}

/// Parameters for `host.peer.syncCoordination`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostPeerSyncCoordinationRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_takeover_by_licoup: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_forward_to_licoup: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_by: Option<String>,
}

impl HostPeerSyncCoordinationRequest {
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if self
            .updated_by
            .as_deref()
            .is_some_and(|peer| !is_valid_carrier_owner(peer))
        {
            return Err(refusal::new("host_peer_request_invalid", STAGE).with_field("updatedBy"));
        }
        Ok(())
    }
}

/// Parameters for `host.peer.requestHandoff`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostPeerHandoffRequest {
    pub target_owner: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
    #[serde(default)]
    pub drain: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<String>,
}

impl HostPeerHandoffRequest {
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if !is_valid_carrier_owner(&self.target_owner) {
            return Err(refusal::new("host_peer_request_invalid", STAGE).with_field("targetOwner"));
        }
        if self
            .requested_by
            .as_deref()
            .is_some_and(|peer| !is_valid_carrier_owner(peer))
        {
            return Err(refusal::new("host_peer_request_invalid", STAGE).with_field("requestedBy"));
        }
        Ok(())
    }
}

/// Parameters for `host.collaboration.upsert` (Extension -> Host).
///
/// Wraps a `CollaborationRunSnapshot`-compatible JSON payload and validates all
/// structural and graph-integrity invariants before persisting.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostCollaborationUpsertRequest {
    pub snapshot: Value,
}

impl HostCollaborationUpsertRequest {
    /// Accept either `{ "snapshot": { ... } }` or a direct `CollaborationRunSnapshot` object.
    pub fn from_params(value: Value) -> Result<Self, ApplicationFailure> {
        let snapshot = if let Some(inner) = value.get("snapshot") {
            inner.clone()
        } else {
            value
        };
        let req = Self { snapshot };
        req.validate()?;
        Ok(req)
    }

    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        validate_collaboration_snapshot(&self.snapshot)
    }
}

/// Validate a `CollaborationRunSnapshot` JSON document against the wire contract.
pub fn validate_collaboration_snapshot(value: &Value) -> Result<(), ApplicationFailure> {
    let serialized = serde_json::to_vec(value).map_err(|_| {
        refusal::new("collaboration_run_payload_invalid", STAGE).with_field("snapshot")
    })?;
    if serialized.len() > 512 * 1024 {
        return Err(refusal::new("plugin_bridge_payload_too_large", STAGE).with_field("snapshot"));
    }
    let obj = value
        .as_object()
        .ok_or_else(|| collab_invalid("snapshot"))?;
    let run_id = req_nonempty_str(obj, "runId", "runId")?;
    let conversation_id = req_nonempty_str(obj, "conversationId", "conversationId")?;
    if !is_safe_storage_id(run_id) {
        return Err(collab_invalid("runId"));
    }
    if !is_safe_storage_id(conversation_id) {
        return Err(collab_invalid("conversationId"));
    }
    let status = req_nonempty_str(obj, "status", "status")?;
    if !matches!(
        status,
        "running" | "waiting" | "completed" | "failed" | "blocked" | "cancelled"
    ) {
        return Err(collab_invalid("status"));
    }
    if !obj.get("startedAt").is_some_and(Value::is_i64)
        || !obj.get("updatedAt").is_some_and(Value::is_i64)
        || !obj.get("head").is_some_and(Value::is_i64)
    {
        return Err(collab_invalid("timestamps_or_head"));
    }
    let policy = obj
        .get("policy")
        .and_then(Value::as_object)
        .ok_or_else(|| collab_invalid("policy"))?;
    let plan_change = req_nonempty_str(policy, "planChange", "policy.planChange")?;
    let gate_review = req_nonempty_str(policy, "gateReview", "policy.gateReview")?;
    if !matches!(plan_change, "auto" | "ask") || !matches!(gate_review, "assistant" | "user") {
        return Err(collab_invalid("policy"));
    }
    let revisions = obj
        .get("revisions")
        .and_then(Value::as_array)
        .ok_or_else(|| collab_invalid("revisions"))?;
    for revision in revisions {
        let rev = revision
            .as_object()
            .ok_or_else(|| collab_invalid("revisions"))?;
        if !rev.get("number").is_some_and(Value::is_i64)
            || !rev.get("authoredAt").is_some_and(Value::is_i64)
        {
            return Err(collab_invalid("revisions"));
        }
        let _ = req_nonempty_str(rev, "digest", "revisions.digest")?;
        let _ = req_nonempty_str(rev, "reason", "revisions.reason")?;
        let author = req_nonempty_str(rev, "author", "revisions.author")?;
        let approval = req_nonempty_str(rev, "approval", "revisions.approval")?;
        if !matches!(author, "assistant" | "user")
            || !matches!(
                approval,
                "auto_applied" | "approved" | "pending" | "rejected"
            )
        {
            return Err(collab_invalid("revisions"));
        }
        let stats = rev
            .get("stats")
            .and_then(Value::as_object)
            .ok_or_else(|| collab_invalid("revisions.stats"))?;
        if !stats.get("added").is_some_and(Value::is_i64)
            || !stats.get("removed").is_some_and(Value::is_i64)
            || !stats.get("changed").is_some_and(Value::is_i64)
        {
            return Err(collab_invalid("revisions.stats"));
        }
    }

    let graph = obj
        .get("graph")
        .and_then(Value::as_object)
        .ok_or_else(|| collab_invalid("graph"))?;
    let node_ids = validate_collaboration_graph_object(graph)?;

    let node_states = obj
        .get("nodeStates")
        .and_then(Value::as_object)
        .ok_or_else(|| collab_invalid("nodeStates"))?;
    for (node_id, state_val) in node_states {
        if !node_ids.contains(node_id.as_str()) {
            return Err(collab_invalid("nodeStates"));
        }
        let state = state_val
            .as_object()
            .ok_or_else(|| collab_invalid("nodeStates"))?;
        let node_status = req_nonempty_str(state, "status", "nodeStates.status")?;
        if !matches!(
            node_status,
            "pending"
                | "running"
                | "waiting_user"
                | "waiting_assistant"
                | "succeeded"
                | "failed"
                | "retrying"
                | "cancelled"
                | "held_for_plan"
        ) {
            return Err(collab_invalid("nodeStates.status"));
        }
    }
    Ok(())
}

fn validate_collaboration_graph_object(
    graph: &serde_json::Map<String, Value>,
) -> Result<BTreeSet<String>, ApplicationFailure> {
    let nodes = graph
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| collab_invalid("graph.nodes"))?;
    let edges = graph
        .get("edges")
        .and_then(Value::as_array)
        .ok_or_else(|| collab_invalid("graph.edges"))?;
    if nodes.len() > MAX_COLLAB_NODES || edges.len() > MAX_COLLAB_EDGES {
        return Err(collab_invalid("graph"));
    }
    let initial = req_nonempty_str(graph, "initial", "graph.initial")?;
    let mut node_ids = BTreeSet::new();
    for node in nodes {
        let node_obj = node
            .as_object()
            .ok_or_else(|| collab_invalid("graph.nodes"))?;
        let id = req_nonempty_str(node_obj, "id", "graph.nodes.id")?;
        let kind = req_nonempty_str(node_obj, "kind", "graph.nodes.kind")?;
        let _ = req_nonempty_str(node_obj, "label", "graph.nodes.label")?;
        if !matches!(
            kind,
            "actor"
                | "workset"
                | "script"
                | "authorization"
                | "choice"
                | "fork"
                | "join"
                | "pass"
                | "terminal"
        ) {
            return Err(collab_invalid("graph.nodes.kind"));
        }
        if !node_ids.insert(id.to_owned()) {
            return Err(collab_invalid("graph.nodes.id"));
        }
    }
    if !node_ids.contains(initial) {
        return Err(collab_invalid("graph.initial"));
    }
    for edge in edges {
        let edge_obj = edge
            .as_object()
            .ok_or_else(|| collab_invalid("graph.edges"))?;
        let from = req_nonempty_str(edge_obj, "from", "graph.edges.from")?;
        let to = req_nonempty_str(edge_obj, "to", "graph.edges.to")?;
        let event = req_nonempty_str(edge_obj, "event", "graph.edges.event")?;
        if !node_ids.contains(from) || !node_ids.contains(to) {
            return Err(collab_invalid("graph.edges"));
        }
        if !matches!(event, "complete" | "success" | "failure") {
            return Err(collab_invalid("graph.edges.event"));
        }
        if let Some(mode) = edge_obj.get("mode").and_then(Value::as_str)
            && !matches!(mode, "flow" | "callback")
        {
            return Err(collab_invalid("graph.edges.mode"));
        }
    }
    Ok(node_ids)
}

/// Check that a storage identifier is safe for single-component path joining.
pub fn is_safe_storage_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && !id.contains('/')
        && !id.contains('\\')
        && !id.contains("..")
        && !id.contains('\0')
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':'))
}

fn req_nonempty_str<'a>(
    obj: &'a serde_json::Map<String, Value>,
    key: &str,
    field: &str,
) -> Result<&'a str, ApplicationFailure> {
    obj.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| collab_invalid(field))
}

fn collab_invalid(field: &str) -> ApplicationFailure {
    refusal::new("collaboration_run_payload_invalid", STAGE).with_field(field)
}

fn invalid_page(field: &str) -> ApplicationFailure {
    refusal::new("plugin_page_payload_invalid", STAGE).with_field(field)
}

fn validate_section_header(id: &str, title: &str) -> Result<(), ApplicationFailure> {
    if !is_bounded_token(id, MAX_ID_BYTES) {
        return Err(invalid_page("sections.id"));
    }
    if !is_bounded_text(title, MAX_TITLE_BYTES) {
        return Err(invalid_page("sections.title"));
    }
    Ok(())
}

fn validate_actions(actions: &[PageAction], field: &str) -> Result<(), ApplicationFailure> {
    if actions.len() > MAX_PAGE_ACTIONS {
        return Err(invalid_page(field));
    }
    for action in actions {
        action.validate(field)?;
    }
    Ok(())
}

fn is_bounded_token(value: &str, max_bytes: usize) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() && value.len() <= max_bytes && !value.chars().any(char::is_control)
}

fn is_bounded_text(value: &str, max_bytes: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max_bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_page() -> PageResourceDocument {
        PageResourceDocument {
            schema: PAGE_RESOURCE_V1.to_owned(),
            plugin_id: "example.plugin.workflow".to_owned(),
            generation: 1,
            title: "Workflow Runner".to_owned(),
            badge_count: 2,
            banner: Some(PageBanner {
                tone: PageTone::Info,
                title: "Connected".to_owned(),
                detail: Some("Ready for dispatched steps".to_owned()),
                actions: vec![PageAction {
                    id: "refresh".to_owned(),
                    label: "Refresh".to_owned(),
                    style: PageActionStyle::Secondary,
                    disabled: false,
                    target_id: None,
                }],
            }),
            sections: vec![
                PageSection::Summary {
                    id: "overview".to_owned(),
                    title: "Overview".to_owned(),
                    items: vec![PageSummaryItem {
                        label: "Status".to_owned(),
                        value: "Idle".to_owned(),
                        tone: Some(PageTone::Success),
                    }],
                    actions: Vec::new(),
                },
                PageSection::Table {
                    id: "queue".to_owned(),
                    title: "Queue".to_owned(),
                    columns: vec![
                        PageTableColumn {
                            key: "task".to_owned(),
                            label: "Task".to_owned(),
                        },
                        PageTableColumn {
                            key: "state".to_owned(),
                            label: "State".to_owned(),
                        },
                    ],
                    rows: vec![PageTableRow {
                        id: "item-1".to_owned(),
                        cells: BTreeMap::from([
                            ("task".to_owned(), "Verify build".to_owned()),
                            ("state".to_owned(), "Pending".to_owned()),
                        ]),
                        badge: Some(PageBadge {
                            label: "Queued".to_owned(),
                            tone: PageTone::Warning,
                        }),
                        detail: Some("Queued for execution".to_owned()),
                        actions: vec![PageAction {
                            id: "run-item".to_owned(),
                            label: "Run".to_owned(),
                            style: PageActionStyle::Primary,
                            disabled: false,
                            target_id: Some("item-1".to_owned()),
                        }],
                    }],
                    empty_label: Some("No items".to_owned()),
                    actions: Vec::new(),
                },
                PageSection::Progress {
                    id: "pipeline".to_owned(),
                    title: "Pipeline".to_owned(),
                    steps: vec![PageProgressStep {
                        id: "step-1".to_owned(),
                        label: "Prepare".to_owned(),
                        status: PageStepStatus::Succeeded,
                        detail: None,
                    }],
                    actions: Vec::new(),
                },
                PageSection::Settings {
                    id: "prefs".to_owned(),
                    title: "Plugin Settings".to_owned(),
                    description: Some("Isolated to this plugin".to_owned()),
                    fields: vec![
                        PageSettingField {
                            id: "autoRun".to_owned(),
                            label: "Auto run".to_owned(),
                            kind: PageSettingFieldType::Boolean,
                            value: json!(true),
                            options: Vec::new(),
                            description: None,
                            disabled: false,
                            action_id: Some("toggle-auto".to_owned()),
                        },
                        PageSettingField {
                            id: "mode".to_owned(),
                            label: "Mode".to_owned(),
                            kind: PageSettingFieldType::Select,
                            value: json!("fast"),
                            options: vec![
                                PageSelectOption {
                                    value: "fast".to_owned(),
                                    label: "Fast".to_owned(),
                                },
                                PageSelectOption {
                                    value: "strict".to_owned(),
                                    label: "Strict".to_owned(),
                                },
                            ],
                            description: None,
                            disabled: false,
                            action_id: None,
                        },
                    ],
                    submit_action_id: Some("save-settings".to_owned()),
                    actions: Vec::new(),
                },
            ],
            actions: Vec::new(),
        }
    }

    #[test]
    fn valid_page_resource_round_trips_and_forbids_unknown_fields() {
        let doc = sample_page();
        doc.validate().expect("valid page");
        let wire = serde_json::to_value(&doc).expect("serialize");
        let parsed = PageResourceDocument::from_value(wire.clone()).expect("parse");
        assert_eq!(parsed, doc);

        let mut bad = wire;
        bad.as_object_mut()
            .unwrap()
            .insert("script".to_owned(), json!("alert(1)"));
        let err = PageResourceDocument::from_value(bad).expect_err("script forbidden");
        assert_eq!(err.code, "plugin_page_payload_invalid");
    }

    #[test]
    fn collaboration_snapshot_validator_checks_graph_integrity() {
        let valid = json!({
            "runId": "run-1",
            "conversationId": "conv-1",
            "status": "running",
            "startedAt": 1000,
            "updatedAt": 2000,
            "policy": { "planChange": "auto", "gateReview": "user" },
            "head": 1,
            "revisions": [{
                "number": 1,
                "digest": "abcdef123456",
                "author": "assistant",
                "authoredAt": 1000,
                "reason": "initial",
                "stats": { "added": 1, "removed": 0, "changed": 0 },
                "approval": "auto_applied"
            }],
            "graph": {
                "initial": "step-1",
                "nodes": [{ "id": "step-1", "kind": "actor", "label": "Worker" }],
                "edges": []
            },
            "nodeStates": {
                "step-1": { "status": "running" }
            }
        });
        assert!(HostCollaborationUpsertRequest::from_params(valid.clone()).is_ok());

        let mut broken = valid;
        broken["graph"]["initial"] = json!("missing");
        assert_eq!(
            HostCollaborationUpsertRequest::from_params(broken)
                .unwrap_err()
                .code,
            "collaboration_run_payload_invalid"
        );
    }
}
