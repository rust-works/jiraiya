//! JIRA Cloud workflows and screens (read-only):
//! - `GET /rest/api/3/workflows/search` (paginated workflow listing/search)
//! - `POST /rest/api/3/workflows` (full workflow graph: statuses, transitions
//!   and rules; also returned as Jira sent it, to export a workflow)
//! - `GET /rest/api/3/workflows/capabilities` (the rules a workflow may use)
//! - `GET /rest/api/3/screens` (paginated screen listing/search)
//! - `GET /rest/api/3/screens/{screenId}/tabs` (tabs on a screen)
//! - `GET /rest/api/3/screens/{screenId}/tabs/{tabId}/fields` (fields on a tab)
//!
//! Server and Data Center are not supported; every method refuses a personal
//! access token before sending anything.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{bail, Context, Result};
use reqwest::StatusCode;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::request_url::query_value;

/// Workflows requested per page of `GET /rest/api/3/workflows/search`.
const WORKFLOW_PAGE_SIZE: u32 = 50;

/// Screens requested per page of `GET /rest/api/3/screens`.
const SCREEN_PAGE_SIZE: u32 = 100;

/// Helper for `#[serde(skip_serializing_if = "is_false")]`.
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_false(value: &bool) -> bool {
    !*value
}

/// Scope filter for `GET /rest/api/3/workflows/search`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowScopeFilter {
    /// Company-managed (`GLOBAL`) workflows.
    Global,
    /// Team-managed (`PROJECT`) workflows.
    Project,
}

impl WorkflowScopeFilter {
    /// Wire value accepted by Jira's `scope` query parameter.
    #[must_use]
    pub const fn as_api_str(self) -> &'static str {
        match self {
            Self::Global => "GLOBAL",
            Self::Project => "PROJECT",
        }
    }
}

/// Filter and pagination options for [`AtlassianClient::list_jira_workflows`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowListOptions {
    /// Case-insensitive substring filter on workflow name (`queryString`).
    pub query: Option<String>,
    /// Filter to workflows associated with this project (key or numeric ID).
    pub project: Option<String>,
    /// Filter by workflow scope (`GLOBAL` or `PROJECT`).
    pub scope: Option<WorkflowScopeFilter>,
    /// Filter by active (`Some(true)`) or inactive (`Some(false)`) workflows.
    pub is_active: Option<bool>,
    /// Expand transitions (`expand=values.transitions`).
    pub include_transitions: bool,
    /// Maximum number of workflows to return (`0` for unlimited).
    pub limit: u32,
}

impl Default for WorkflowListOptions {
    fn default() -> Self {
        Self {
            query: None,
            project: None,
            scope: None,
            is_active: None,
            include_transitions: false,
            limit: 50,
        }
    }
}

/// Identifies a single workflow to fetch via `POST /rest/api/3/workflows`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkflowSelector {
    /// Workflow name or entity UUID.
    NameOrId(String),
    /// Project (key or numeric ID) and issue type (ID or name).
    ProjectAndIssueType {
        /// Project key or numeric ID.
        project: String,
        /// Issue type ID or case-insensitive name.
        issue_type: String,
    },
}

/// A status referenced in a JIRA Cloud workflow, resolved against the response's
/// status definitions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraWorkflowStatus {
    /// Status ID, when returned by Jira.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Status display name (falls back to `status_reference` if unresolved).
    pub name: String,
    /// Status category (`TODO`, `IN_PROGRESS`, `DONE`), when provided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_category: Option<String>,
    /// Status description, when non-empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Status reference token linking workflow references to definitions.
    pub status_reference: String,
    /// Whether the status is marked deprecated in this workflow.
    #[serde(skip_serializing_if = "is_false")]
    pub deprecated: bool,
    /// Workflow properties attached to this status, when non-empty.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub properties: BTreeMap<String, String>,
}

/// A resolved status endpoint referenced by a workflow transition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraWorkflowTransitionEndpoint {
    /// Status ID, when resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Status display name (or reference fallback if unresolved).
    pub name: String,
}

/// One rule on a workflow transition: a condition, validator, post-function,
/// trigger or screen rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraWorkflowRule {
    /// Rule ID, when returned by Jira.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The kind of rule (e.g. `system:validate-field-value`).
    pub rule_key: String,
    /// What the rule is configured with, by parameter name.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub parameters: BTreeMap<String, String>,
}

/// Conditions of a transition, as the tree Jira evaluates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraWorkflowConditionGroup {
    /// `ALL` if every condition and nested group must pass, `ANY` if one is
    /// enough.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    /// The conditions directly in this group.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<JiraWorkflowRule>,
    /// Groups nested in this one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub condition_groups: Vec<Self>,
}

/// A transition in a JIRA Cloud workflow graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraWorkflowTransition {
    /// Transition ID.
    pub id: String,
    /// Transition name.
    pub name: String,
    /// Transition description, when non-empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Transition type (`INITIAL`, `GLOBAL`, or `DIRECTED`).
    pub transition_type: String,
    /// Source statuses for `DIRECTED` transitions (empty for `INITIAL` and `GLOBAL`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub from_statuses: Vec<JiraWorkflowTransitionEndpoint>,
    /// Destination status, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_status: Option<JiraWorkflowTransitionEndpoint>,
    /// Screen ID displayed by this transition, when configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen_id: Option<String>,
    /// The screen rule of the transition, which names the screen or asks for
    /// fields to be updated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen: Option<JiraWorkflowRule>,
    /// Transition conditions, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conditions: Option<JiraWorkflowConditionGroup>,
    /// Transition validators, when present.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub validators: Vec<JiraWorkflowRule>,
    /// Transition post-functions (`actions`), when present.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<JiraWorkflowRule>,
    /// Transition triggers, when present.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<JiraWorkflowRule>,
    /// Workflow properties of the transition, when non-empty.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub properties: BTreeMap<String, String>,
    /// ID of the issue event the transition fires, when a custom one is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_issue_event_id: Option<String>,
}

/// A JIRA Cloud workflow with its statuses and (when loaded) transitions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraWorkflow {
    /// Workflow entity ID (UUID).
    pub id: String,
    /// Workflow name.
    pub name: String,
    /// Workflow description, when non-empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Scope type (`GLOBAL` or `PROJECT`), when provided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_type: Option<String>,
    /// Project ID of a project-scoped workflow, when provided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_project_id: Option<String>,
    /// Whether the workflow can be edited, when provided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_editable: Option<bool>,
    /// Current workflow version number, when provided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_number: Option<i64>,
    /// Current workflow version ID, when provided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
    /// Creation timestamp, when provided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
    /// Last updated timestamp, when provided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<String>,
    /// Statuses referenced by the workflow.
    pub statuses: Vec<JiraWorkflowStatus>,
    /// Transitions of the workflow (`None` when not expanded in `list_jira_workflows`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transitions: Option<Vec<JiraWorkflowTransition>>,
}

/// Paginated list of JIRA Cloud workflows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraWorkflowList {
    /// Workflows returned.
    pub workflows: Vec<JiraWorkflow>,
    /// Number of workflows returned.
    pub total: u32,
    /// Whether more workflows exist beyond the returned slice.
    pub has_more: bool,
}

/// The rules a workflow may use, as `GET /rest/api/3/workflows/capabilities`
/// returned them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct JiraWorkflowCapabilities(pub Value);

/// One rule of [`JiraWorkflowCapabilities`], or one type of a trigger rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JiraWorkflowCapabilityRule {
    /// The rule key a workflow names the rule by.
    pub rule_key: String,
    /// `Condition`, `Validator`, `Function`, `Screen` or `Trigger`.
    pub rule_type: String,
    /// Who provides the rule: `system`, `connect` or `forge`.
    pub source: &'static str,
    /// Whether an initial transition may have the rule, when Jira says.
    pub initial_transition: Option<bool>,
    /// Display name.
    pub name: String,
    /// The trigger type, for a trigger.
    pub trigger_type: Option<String>,
    /// Keys of the rules it cannot be combined with.
    pub incompatible_rule_keys: Vec<String>,
    /// What the rule does.
    pub description: String,
}

impl JiraWorkflowCapabilities {
    /// The rules, one for each system, Connect and Forge rule and one for
    /// each type of a trigger rule.
    pub fn rules(&self) -> Result<Vec<JiraWorkflowCapabilityRule>> {
        let wire = WorkflowCapabilitiesWire::deserialize(&self.0)
            .context("Failed to parse Jira workflow capabilities response")?;
        let provided = [
            ("system", wire.system_rules),
            ("connect", wire.connect_rules),
            ("forge", wire.forge_rules),
        ];
        let mut rules: Vec<JiraWorkflowCapabilityRule> = provided
            .into_iter()
            .flat_map(|(source, rules)| {
                rules.into_iter().map(move |r| JiraWorkflowCapabilityRule {
                    rule_key: r.rule_key,
                    rule_type: r.rule_type,
                    source,
                    initial_transition: r.is_available_for_initial_transition,
                    name: r.name,
                    trigger_type: None,
                    incompatible_rule_keys: r.incompatible_rule_keys,
                    description: r.description,
                })
            })
            .collect();
        for trigger in wire.trigger_rules {
            for kind in trigger.available_types {
                rules.push(JiraWorkflowCapabilityRule {
                    rule_key: trigger.rule_key.clone(),
                    rule_type: "Trigger".to_string(),
                    source: "system",
                    initial_transition: None,
                    name: kind.name,
                    trigger_type: Some(kind.kind),
                    incompatible_rule_keys: Vec::new(),
                    description: kind.description,
                });
            }
        }
        Ok(rules)
    }
}

/// An exported workflow as the text of a JSON document.
pub fn workflow_export_json(export: &Value) -> Result<String> {
    let mut text =
        serde_json::to_string_pretty(export).context("Failed to serialize the Jira workflow")?;
    text.push('\n');
    Ok(text)
}

/// Scope filter for `GET /rest/api/3/screens`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenScopeFilter {
    /// Global screens (`GLOBAL`).
    Global,
    /// Project-scoped screens (`PROJECT`).
    Project,
    /// Template-scoped screens (`TEMPLATE`).
    Template,
}

impl ScreenScopeFilter {
    /// Wire value accepted by Jira's `scope` query parameter.
    #[must_use]
    pub const fn as_api_str(self) -> &'static str {
        match self {
            Self::Global => "GLOBAL",
            Self::Project => "PROJECT",
            Self::Template => "TEMPLATE",
        }
    }
}

/// Filter and pagination options for [`AtlassianClient::list_jira_screens`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenListOptions {
    /// Case-insensitive substring filter on screen name (`queryString`).
    pub query: Option<String>,
    /// Filter by screen scope (`GLOBAL`, `PROJECT`, or `TEMPLATE`).
    pub scope: Option<ScreenScopeFilter>,
    /// Maximum number of screens to return (`0` for unlimited).
    pub limit: u32,
}

impl Default for ScreenListOptions {
    fn default() -> Self {
        Self {
            query: None,
            scope: None,
            limit: 50,
        }
    }
}

/// Summary of a JIRA Cloud screen from `GET /rest/api/3/screens`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraScreen {
    /// Numeric screen ID.
    pub id: u64,
    /// Screen name.
    pub name: String,
    /// Screen description, when non-empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Scope type (`GLOBAL`, `PROJECT`, `TEMPLATE`), when provided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_type: Option<String>,
    /// Project key or ID of the scope, when project-scoped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_project: Option<String>,
}

/// Paginated list of JIRA Cloud screens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraScreenList {
    /// Screens returned.
    pub screens: Vec<JiraScreen>,
    /// Number of screens returned.
    pub total: u32,
    /// Whether more screens exist beyond the returned slice.
    pub has_more: bool,
}

/// A field placed on a JIRA Cloud screen tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraScreenField {
    /// Field ID (e.g. `summary`, `customfield_10016`).
    pub id: String,
    /// Display name of the field.
    pub name: String,
}

/// A tab on a JIRA Cloud screen together with its ordered fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraScreenTab {
    /// Numeric tab ID.
    pub id: u64,
    /// Tab display name.
    pub name: String,
    /// Ordered fields present on this tab.
    pub fields: Vec<JiraScreenField>,
}

/// Full definition of a JIRA Cloud screen with its tabs and fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraScreenDetails {
    /// Numeric screen ID.
    pub id: u64,
    /// Screen name, when screen metadata was accessible.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Screen description, when non-empty and accessible.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Scope type, when accessible and provided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_type: Option<String>,
    /// Project key or ID of the scope, when project-scoped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_project: Option<String>,
    /// Tabs on the screen (or the single filtered tab), each with its fields.
    pub tabs: Vec<JiraScreenTab>,
}

/// Wire shape of `GET /rest/api/3/workflows/search`.
#[derive(Deserialize)]
struct WorkflowSearchResponseWire {
    #[serde(default)]
    values: Vec<JiraWorkflowWire>,
    #[serde(default)]
    statuses: Vec<JiraWorkflowStatusDefWire>,
    #[serde(default)]
    total: u64,
    #[serde(rename = "isLast", default)]
    is_last: bool,
}

/// Wire shape of `POST /rest/api/3/workflows` request body.
#[derive(Serialize)]
struct WorkflowReadRequestWire {
    #[serde(rename = "workflowIds", skip_serializing_if = "Vec::is_empty")]
    workflow_ids: Vec<String>,
    #[serde(rename = "workflowNames", skip_serializing_if = "Vec::is_empty")]
    workflow_names: Vec<String>,
    #[serde(rename = "projectAndIssueTypes", skip_serializing_if = "Vec::is_empty")]
    project_and_issue_types: Vec<ProjectAndIssueTypeWire>,
}

/// Wire shape of one `(projectId, issueTypeId)` pair in `POST /rest/api/3/workflows`.
#[derive(Serialize)]
struct ProjectAndIssueTypeWire {
    #[serde(rename = "projectId")]
    project_id: String,
    #[serde(rename = "issueTypeId")]
    issue_type_id: String,
}

/// Wire shape of `POST /rest/api/3/workflows` response body.
#[derive(Deserialize)]
struct WorkflowReadResponseWire {
    #[serde(default)]
    workflows: Vec<JiraWorkflowWire>,
    #[serde(default)]
    statuses: Vec<JiraWorkflowStatusDefWire>,
}

/// Wire shape of one workflow in `WorkflowSearchResponse` or `WorkflowReadResponse`.
#[derive(Deserialize)]
struct JiraWorkflowWire {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    scope: Option<WorkflowScopeWire>,
    #[serde(rename = "isEditable", default)]
    is_editable: Option<bool>,
    #[serde(default)]
    version: Option<DocumentVersionWire>,
    #[serde(default)]
    created: Option<String>,
    #[serde(default)]
    updated: Option<String>,
    #[serde(default)]
    statuses: Vec<WorkflowReferenceStatusWire>,
    #[serde(default)]
    transitions: Option<Vec<WorkflowTransitionWire>>,
}

/// Wire shape of `JiraWorkflow.scope`.
#[derive(Deserialize)]
struct WorkflowScopeWire {
    #[serde(rename = "type", default)]
    scope_type: Option<String>,
    #[serde(default)]
    project: Option<WorkflowProjectIdWire>,
}

/// Wire shape of `WorkflowScope.project`.
#[derive(Deserialize)]
struct WorkflowProjectIdWire {
    #[serde(default)]
    id: Option<String>,
}

/// Wire shape of `JiraWorkflow.version`.
#[derive(Deserialize)]
struct DocumentVersionWire {
    #[serde(default)]
    id: Option<String>,
    #[serde(rename = "versionNumber", default)]
    version_number: Option<i64>,
}

/// Wire shape of a status definition in the root `statuses[]` array.
#[derive(Deserialize)]
struct JiraWorkflowStatusDefWire {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(rename = "statusCategory", default)]
    status_category: Option<String>,
    #[serde(rename = "statusReference", default)]
    status_reference: String,
}

/// Wire shape of a status reference inside a workflow.
#[derive(Deserialize)]
struct WorkflowReferenceStatusWire {
    #[serde(rename = "statusReference", default)]
    status_reference: String,
    #[serde(default)]
    deprecated: bool,
    #[serde(default)]
    properties: Option<BTreeMap<String, String>>,
}

/// Wire shape of a transition inside a workflow.
#[derive(Deserialize)]
struct WorkflowTransitionWire {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(rename = "type", default)]
    transition_type: String,
    #[serde(default)]
    links: Vec<WorkflowTransitionLinkWire>,
    #[serde(rename = "toStatusReference", default)]
    to_status_reference: Option<String>,
    #[serde(rename = "transitionScreen", default)]
    transition_screen: Option<WorkflowRuleWire>,
    #[serde(default)]
    conditions: Option<ConditionGroupWire>,
    #[serde(default)]
    validators: Vec<WorkflowRuleWire>,
    #[serde(default)]
    actions: Vec<WorkflowRuleWire>,
    #[serde(default)]
    triggers: Vec<WorkflowRuleWire>,
    #[serde(default)]
    properties: Option<BTreeMap<String, String>>,
    #[serde(rename = "customIssueEventId", default)]
    custom_issue_event_id: Option<String>,
}

/// Wire shape of a transition's `links[]` item.
#[derive(Deserialize)]
struct WorkflowTransitionLinkWire {
    #[serde(rename = "fromStatusReference", default)]
    from_status_reference: Option<String>,
}

/// Wire shape of `WorkflowRuleConfiguration` / `WorkflowTrigger`.
#[derive(Deserialize)]
struct WorkflowRuleWire {
    #[serde(default)]
    id: Option<String>,
    #[serde(rename = "ruleKey", default)]
    rule_key: String,
    #[serde(default)]
    parameters: Option<BTreeMap<String, String>>,
}

/// Wire shape of `ConditionGroupConfiguration`.
#[derive(Deserialize)]
struct ConditionGroupWire {
    #[serde(default)]
    operation: Option<String>,
    #[serde(default)]
    conditions: Vec<WorkflowRuleWire>,
    #[serde(rename = "conditionGroups", default)]
    condition_groups: Vec<Self>,
}

/// Reads a `null` as the field's default, which `#[serde(default)]` alone does
/// only for a field that is left out.
fn null_as_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// Wire shape of `GET /rest/api/3/workflows/capabilities`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowCapabilitiesWire {
    #[serde(default, deserialize_with = "null_as_default")]
    system_rules: Vec<CapabilityRuleWire>,
    #[serde(default, deserialize_with = "null_as_default")]
    connect_rules: Vec<CapabilityRuleWire>,
    #[serde(default, deserialize_with = "null_as_default")]
    forge_rules: Vec<CapabilityRuleWire>,
    #[serde(default, deserialize_with = "null_as_default")]
    trigger_rules: Vec<CapabilityTriggerWire>,
}

/// Wire shape of a system, Connect or Forge rule in the capabilities.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CapabilityRuleWire {
    #[serde(default, deserialize_with = "null_as_default")]
    rule_key: String,
    #[serde(default, deserialize_with = "null_as_default")]
    rule_type: String,
    #[serde(default, deserialize_with = "null_as_default")]
    name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    description: String,
    #[serde(default)]
    is_available_for_initial_transition: Option<bool>,
    #[serde(default, deserialize_with = "null_as_default")]
    incompatible_rule_keys: Vec<String>,
}

/// Wire shape of `AvailableWorkflowTriggers`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CapabilityTriggerWire {
    #[serde(default, deserialize_with = "null_as_default")]
    rule_key: String,
    #[serde(default, deserialize_with = "null_as_default")]
    available_types: Vec<CapabilityTriggerTypeWire>,
}

/// Wire shape of `AvailableWorkflowTriggerTypes`.
#[derive(Deserialize)]
struct CapabilityTriggerTypeWire {
    #[serde(rename = "type", default, deserialize_with = "null_as_default")]
    kind: String,
    #[serde(default, deserialize_with = "null_as_default")]
    name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    description: String,
}

/// Wire shape of `GET /rest/api/3/screens`.
#[derive(Deserialize)]
struct ScreenPageWire {
    #[serde(default)]
    values: Vec<ScreenWire>,
    #[serde(default)]
    total: u64,
    #[serde(rename = "isLast", default)]
    is_last: bool,
}

/// Wire shape of one screen in `GET /rest/api/3/screens`.
#[derive(Deserialize)]
struct ScreenWire {
    id: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    scope: Option<ScreenScopeWire>,
}

/// Wire shape of `Screen.scope`.
#[derive(Deserialize)]
struct ScreenScopeWire {
    #[serde(rename = "type", default)]
    scope_type: Option<String>,
    #[serde(default)]
    project: Option<ScreenScopeProjectWire>,
}

/// Wire shape of `Screen.scope.project`.
#[derive(Deserialize)]
struct ScreenScopeProjectWire {
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    id: Option<String>,
}

/// Wire shape of `GET /rest/api/3/screens/{screenId}/tabs`.
#[derive(Deserialize)]
struct ScreenTabWire {
    id: u64,
    #[serde(default)]
    name: String,
}

/// Wire shape of `GET /rest/api/3/screens/{screenId}/tabs/{tabId}/fields`.
#[derive(Deserialize)]
struct ScreenFieldWire {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
}

impl From<ScreenWire> for JiraScreen {
    fn from(wire: ScreenWire) -> Self {
        let description = clean_optional(wire.description);
        let (scope_type, scope_project) = wire.scope.map_or((None, None), |s| {
            let proj = s.project.and_then(|p| p.key.or(p.id));
            (s.scope_type, proj)
        });
        Self {
            id: wire.id,
            name: wire.name,
            description,
            scope_type,
            scope_project,
        }
    }
}

/// Trims an optional string, turning blank strings into `None`.
fn clean_optional(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Returns true when `value` has the canonical 8-4-4-4-12 hexadecimal UUID shape.
fn looks_like_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(i, b)| {
        if matches!(i, 8 | 13 | 18 | 23) {
            *b == b'-'
        } else {
            b.is_ascii_hexdigit()
        }
    })
}

/// Converts a wire rule, keeping its ID and parameters.
fn convert_rule(wire: WorkflowRuleWire) -> JiraWorkflowRule {
    JiraWorkflowRule {
        id: wire.id,
        rule_key: wire.rule_key,
        parameters: wire.parameters.unwrap_or_default(),
    }
}

/// Converts wire rules in order.
fn convert_rules(wire: Vec<WorkflowRuleWire>) -> Vec<JiraWorkflowRule> {
    wire.into_iter().map(convert_rule).collect()
}

/// Converts a condition group and those nested in it.
fn convert_condition_group(wire: ConditionGroupWire) -> JiraWorkflowConditionGroup {
    JiraWorkflowConditionGroup {
        operation: wire.operation,
        conditions: convert_rules(wire.conditions),
        condition_groups: wire
            .condition_groups
            .into_iter()
            .map(convert_condition_group)
            .collect(),
    }
}

/// Extracts a screen ID from a transition's `transitionScreen` rule configuration.
fn extract_transition_screen_id(rule: Option<&WorkflowRuleWire>) -> Option<String> {
    let parameters = rule?.parameters.as_ref()?;
    parameters
        .get("screenId")
        .or_else(|| parameters.get("screen"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Whether a `POST /rest/api/3/workflows` response holds a workflow.
fn has_workflow(response: &Value) -> bool {
    response["workflows"]
        .as_array()
        .is_some_and(|workflows| !workflows.is_empty())
}

/// Resolves a `statusReference` against the response's root status definitions.
fn resolve_status_endpoint(
    status_ref: &str,
    status_map: &HashMap<&str, &JiraWorkflowStatusDefWire>,
) -> JiraWorkflowTransitionEndpoint {
    if let Some(def) = status_map.get(status_ref) {
        let name = if def.name.is_empty() {
            status_ref.to_string()
        } else {
            def.name.clone()
        };
        JiraWorkflowTransitionEndpoint {
            id: def.id.clone(),
            name,
        }
    } else {
        JiraWorkflowTransitionEndpoint {
            id: None,
            name: status_ref.to_string(),
        }
    }
}

/// Converts a wire workflow into [`JiraWorkflow`], resolving status references
/// against `status_map`.
fn convert_workflow(
    wire: JiraWorkflowWire,
    status_map: &HashMap<&str, &JiraWorkflowStatusDefWire>,
    include_transitions: bool,
) -> JiraWorkflow {
    let (scope_type, scope_project_id) = wire.scope.map_or((None, None), |s| {
        (s.scope_type, s.project.and_then(|p| p.id))
    });

    let statuses = wire
        .statuses
        .into_iter()
        .map(|st| {
            let def = status_map.get(st.status_reference.as_str()).copied();
            let name = def
                .map(|d| d.name.as_str())
                .filter(|n| !n.is_empty())
                .unwrap_or(&st.status_reference)
                .to_string();
            JiraWorkflowStatus {
                id: def.and_then(|d| d.id.clone()),
                name,
                status_category: def.and_then(|d| d.status_category.clone()),
                description: def.and_then(|d| clean_optional(d.description.clone())),
                status_reference: st.status_reference,
                deprecated: st.deprecated,
                properties: st.properties.unwrap_or_default(),
            }
        })
        .collect();

    let transitions = if include_transitions {
        let converted = wire
            .transitions
            .unwrap_or_default()
            .into_iter()
            .map(|tr| {
                let mut seen_from = HashSet::new();
                let mut from_statuses = Vec::new();
                for link in &tr.links {
                    if let Some(from_ref) = link
                        .from_status_reference
                        .as_deref()
                        .filter(|s| !s.is_empty())
                    {
                        if seen_from.insert(from_ref.to_string()) {
                            from_statuses.push(resolve_status_endpoint(from_ref, status_map));
                        }
                    }
                }
                let to_status = tr
                    .to_status_reference
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|to_ref| resolve_status_endpoint(to_ref, status_map));
                let screen_id = extract_transition_screen_id(tr.transition_screen.as_ref());
                JiraWorkflowTransition {
                    id: tr.id,
                    name: tr.name,
                    description: clean_optional(tr.description),
                    transition_type: tr.transition_type,
                    from_statuses,
                    to_status,
                    screen_id,
                    screen: tr.transition_screen.map(convert_rule),
                    conditions: tr
                        .conditions
                        .filter(|g| !g.conditions.is_empty() || !g.condition_groups.is_empty())
                        .map(convert_condition_group),
                    validators: convert_rules(tr.validators),
                    actions: convert_rules(tr.actions),
                    triggers: convert_rules(tr.triggers),
                    properties: tr.properties.unwrap_or_default(),
                    custom_issue_event_id: clean_optional(tr.custom_issue_event_id),
                }
            })
            .collect();
        Some(converted)
    } else {
        None
    };

    JiraWorkflow {
        id: wire.id,
        name: wire.name,
        description: clean_optional(wire.description),
        scope_type,
        scope_project_id,
        is_editable: wire.is_editable,
        version_number: wire.version.as_ref().and_then(|v| v.version_number),
        version_id: wire.version.and_then(|v| v.id),
        created: clean_optional(wire.created),
        updated: clean_optional(wire.updated),
        statuses,
        transitions,
    }
}

/// Builds a lookup table from `statusReference` to its status definition.
fn build_status_map(
    statuses: &[JiraWorkflowStatusDefWire],
) -> HashMap<&str, &JiraWorkflowStatusDefWire> {
    statuses
        .iter()
        .filter(|s| !s.status_reference.is_empty())
        .map(|s| (s.status_reference.as_str(), s))
        .collect()
}

impl AtlassianClient {
    /// Resolves a project key or numeric ID to its numeric project ID string.
    async fn resolve_numeric_project_id(&self, project: &str) -> Result<String> {
        let trimmed = project.trim();
        if trimmed.is_empty() {
            bail!("Project key or ID must not be empty.");
        }
        if trimmed.parse::<u64>().is_ok() {
            return Ok(trimmed.to_string());
        }
        let details = self.get_project(trimmed).await?;
        Ok(details.id)
    }

    /// Searches or lists JIRA Cloud workflows via `GET /rest/api/3/workflows/search`.
    ///
    /// Paginates until `options.limit` workflows are collected (`0` for
    /// unlimited) or the last page is reached. When `options.project` is a
    /// project key rather than a numeric ID, resolves it via `get_project`.
    pub async fn list_jira_workflows(
        &self,
        options: &WorkflowListOptions,
    ) -> Result<JiraWorkflowList> {
        Ok(self.list_jira_workflows_counted(options).await?.0)
    }

    /// [`Self::list_jira_workflows`], also giving the total Jira counts where
    /// it ended the listing short of it, so that a caller which needs every
    /// workflow can tell that it has not got them.
    pub(crate) async fn list_jira_workflows_counted(
        &self,
        options: &WorkflowListOptions,
    ) -> Result<(JiraWorkflowList, Option<u64>)> {
        self.require_jira_cloud("Listing Jira workflows", ServerDcGap::CloudOnly)?;

        let project_id = match options.project.as_deref() {
            Some(p) => Some(self.resolve_numeric_project_id(p).await?),
            None => None,
        };

        let effective_limit = if options.limit == 0 {
            u32::MAX
        } else {
            options.limit
        };
        let mut workflows = Vec::new();
        let mut start_at: u64 = 0;
        let mut has_more = false;
        let mut ended_short = None;

        loop {
            let remaining = effective_limit.saturating_sub(workflows.len() as u32);
            if remaining == 0 {
                break;
            }
            let page_size = remaining.min(WORKFLOW_PAGE_SIZE);
            let mut params = vec![
                format!("startAt={start_at}"),
                format!("maxResults={page_size}"),
            ];
            if options.include_transitions {
                params.push("expand=values.transitions".to_string());
            }
            if let Some(q) = options
                .query
                .as_deref()
                .map(str::trim)
                .filter(|q| !q.is_empty())
            {
                params.push(format!("queryString={}", query_value(q)));
            }
            if let Some(scope) = options.scope {
                params.push(format!("scope={}", scope.as_api_str()));
            }
            if let Some(active) = options.is_active {
                params.push(format!("isActive={active}"));
            }
            if let Some(pid) = &project_id {
                params.push(format!("projectId={}", query_value(pid)));
            }

            let url = format!(
                "{}/rest/api/3/workflows/search?{}",
                self.instance_url(),
                params.join("&")
            );
            let response = self.get_json(&url).await?;
            let page: WorkflowSearchResponseWire = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse Jira workflows search response",
            )
            .await?;

            let page_count = page.values.len() as u64;
            let status_map = build_status_map(&page.statuses);
            workflows.extend(
                page.values
                    .into_iter()
                    .map(|w| convert_workflow(w, &status_map, options.include_transitions)),
            );
            start_at += page_count;

            let more_in_jira = !page.is_last && (page.total == 0 || start_at < page.total);
            if page_count == 0 || !more_in_jira {
                ended_short = (page.total > start_at).then_some(page.total);
                has_more = false;
                break;
            }
            if workflows.len() >= effective_limit as usize {
                has_more = true;
                break;
            }
        }

        if workflows.len() > effective_limit as usize {
            has_more = true;
            workflows.truncate(effective_limit as usize);
        }
        let total = workflows.len() as u32;
        let list = JiraWorkflowList {
            workflows,
            total,
            has_more,
        };
        Ok((list, ended_short))
    }

    /// Posts a `POST /rest/api/3/workflows` bulk-get request and returns the
    /// response as Jira sent it.
    ///
    /// Jira Cloud answers `404` when it finds none of the workflows asked for,
    /// which reads here as a response holding none.
    async fn bulk_get_workflows(&self, body: &WorkflowReadRequestWire) -> Result<Value> {
        let url = format!("{}/rest/api/3/workflows", self.instance_url());
        let response = self.post_json(&url, body).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(serde_json::json!({"statuses": [], "workflows": []}));
        }
        Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse Jira workflow response",
        )
        .await
    }

    /// Resolves a project (key or numeric ID) and an issue type (ID or name)
    /// to their IDs.
    async fn resolve_project_issue_type(
        &self,
        project: &str,
        issue_type: &str,
    ) -> Result<ProjectAndIssueTypeWire> {
        let project_trimmed = project.trim();
        let issue_type_trimmed = issue_type.trim();
        if project_trimmed.is_empty() {
            bail!("Project key or ID must not be empty.");
        }
        if issue_type_trimmed.is_empty() {
            bail!("Issue type ID or name must not be empty.");
        }
        let details = self.get_project(project_trimmed).await?;
        let matched_type = details
            .issue_types
            .iter()
            .find(|it| {
                it.id == issue_type_trimmed || it.name.eq_ignore_ascii_case(issue_type_trimmed)
            })
            .map(|it| it.id.clone());
        let issue_type_id = match matched_type {
            Some(id) => id,
            None if issue_type_trimmed.parse::<u64>().is_ok() => issue_type_trimmed.to_string(),
            None => {
                let available: Vec<&str> = details
                    .issue_types
                    .iter()
                    .map(|t| t.name.as_str())
                    .collect();
                if available.is_empty() {
                    bail!(
                        "Issue type {issue_type_trimmed:?} was not found in project \
                         {project_trimmed}."
                    );
                }
                bail!(
                    "Issue type {issue_type_trimmed:?} was not found in project \
                     {project_trimmed}. Available issue types: {}",
                    available.join(", ")
                );
            }
        };
        Ok(ProjectAndIssueTypeWire {
            project_id: details.id,
            issue_type_id,
        })
    }

    /// Reads the workflow `selector` names: the whole response of
    /// `POST /rest/api/3/workflows`, which holds at least one workflow.
    async fn read_workflow(&self, selector: &WorkflowSelector) -> Result<Value> {
        self.require_jira_cloud("Reading a Jira workflow", ServerDcGap::CloudOnly)?;

        match selector {
            WorkflowSelector::NameOrId(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    bail!("Workflow name or ID must not be empty.");
                }
                if looks_like_uuid(trimmed) {
                    let by_id = self
                        .bulk_get_workflows(&WorkflowReadRequestWire {
                            workflow_ids: vec![trimmed.to_string()],
                            workflow_names: Vec::new(),
                            project_and_issue_types: Vec::new(),
                        })
                        .await?;
                    if has_workflow(&by_id) {
                        return Ok(by_id);
                    }
                }
                let by_name = self
                    .bulk_get_workflows(&WorkflowReadRequestWire {
                        workflow_ids: Vec::new(),
                        workflow_names: vec![trimmed.to_string()],
                        project_and_issue_types: Vec::new(),
                    })
                    .await?;
                if has_workflow(&by_name) {
                    return Ok(by_name);
                }
                bail!("Workflow {trimmed:?} was not found.")
            }
            WorkflowSelector::ProjectAndIssueType {
                project,
                issue_type,
            } => {
                let pair = self.resolve_project_issue_type(project, issue_type).await?;
                let response = self
                    .bulk_get_workflows(&WorkflowReadRequestWire {
                        workflow_ids: Vec::new(),
                        workflow_names: Vec::new(),
                        project_and_issue_types: vec![pair],
                    })
                    .await?;
                if has_workflow(&response) {
                    return Ok(response);
                }
                bail!(
                    "No workflow found for project {} and issue type {:?}.",
                    project.trim(),
                    issue_type.trim()
                )
            }
        }
    }

    /// Reads one JIRA Cloud workflow with its full statuses and transitions via
    /// `POST /rest/api/3/workflows`.
    pub async fn get_jira_workflow(&self, selector: &WorkflowSelector) -> Result<JiraWorkflow> {
        let response = self.read_workflow(selector).await?;
        let parsed = WorkflowReadResponseWire::deserialize(response)
            .context("Failed to parse Jira workflow response")?;
        let status_map = build_status_map(&parsed.statuses);
        parsed
            .workflows
            .into_iter()
            .next()
            .map(|w| convert_workflow(w, &status_map, true))
            .context("Jira returned no workflow.")
    }

    /// Exports one JIRA Cloud workflow: the response of
    /// `POST /rest/api/3/workflows` (`statuses` and `workflows`) with every
    /// field Jira sent, including those jiraiya does not read.
    pub async fn export_jira_workflow(&self, selector: &WorkflowSelector) -> Result<Value> {
        self.read_workflow(selector).await
    }

    /// The read of the workflow called `name`, or `None` when Jira has none.
    /// Unlike a [`WorkflowSelector`], `name` is never taken for an ID, and a
    /// read that fails is an error, not an absence.
    pub(crate) async fn jira_workflow_named(&self, name: &str) -> Result<Option<Value>> {
        let response = self
            .bulk_get_workflows(&WorkflowReadRequestWire {
                workflow_ids: Vec::new(),
                workflow_names: vec![name.trim().to_string()],
                project_and_issue_types: Vec::new(),
            })
            .await?;
        response["workflows"]
            .as_array()
            .context("Jira's answer has no `workflows` list")?;
        Ok(has_workflow(&response).then_some(response))
    }

    /// Lists the rules the workflow `selector` names may use, via
    /// `GET /rest/api/3/workflows/capabilities`.
    ///
    /// The endpoint takes a workflow ID, so a workflow name is resolved by
    /// reading the workflow first.
    pub async fn get_jira_workflow_capabilities(
        &self,
        selector: &WorkflowSelector,
    ) -> Result<JiraWorkflowCapabilities> {
        self.require_jira_cloud("Listing Jira workflow capabilities", ServerDcGap::CloudOnly)?;

        let query = match selector {
            WorkflowSelector::NameOrId(_) => {
                let response = self.read_workflow(selector).await?;
                let id = response["workflows"][0]["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .context("Jira returned a workflow without an ID.")?;
                format!("workflowId={}", query_value(id))
            }
            WorkflowSelector::ProjectAndIssueType {
                project,
                issue_type,
            } => {
                let pair = self.resolve_project_issue_type(project, issue_type).await?;
                format!(
                    "projectId={}&issueTypeId={}",
                    query_value(&pair.project_id),
                    query_value(&pair.issue_type_id)
                )
            }
        };
        let url = format!(
            "{}/rest/api/3/workflows/capabilities?{query}",
            self.instance_url()
        );
        let response = self.get_json(&url).await?;
        let value = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse Jira workflow capabilities response",
        )
        .await?;
        Ok(JiraWorkflowCapabilities(value))
    }

    /// Searches or lists JIRA Cloud screens via `GET /rest/api/3/screens`.
    ///
    /// Paginates until `options.limit` screens are collected (`0` for
    /// unlimited) or the last page is reached.
    pub async fn list_jira_screens(&self, options: &ScreenListOptions) -> Result<JiraScreenList> {
        self.require_jira_cloud("Listing Jira screens", ServerDcGap::CloudOnly)?;

        let effective_limit = if options.limit == 0 {
            u32::MAX
        } else {
            options.limit
        };
        let mut screens = Vec::new();
        let mut start_at: u64 = 0;
        let mut has_more = false;

        loop {
            let remaining = effective_limit.saturating_sub(screens.len() as u32);
            if remaining == 0 {
                break;
            }
            let page_size = remaining.min(SCREEN_PAGE_SIZE);
            let mut params = vec![
                format!("startAt={start_at}"),
                format!("maxResults={page_size}"),
            ];
            if let Some(q) = options
                .query
                .as_deref()
                .map(str::trim)
                .filter(|q| !q.is_empty())
            {
                params.push(format!("queryString={}", query_value(q)));
            }
            if let Some(scope) = options.scope {
                params.push(format!("scope={}", scope.as_api_str()));
            }
            let url = format!(
                "{}/rest/api/3/screens?{}",
                self.instance_url(),
                params.join("&")
            );
            let response = self.get_json(&url).await?;
            let page: ScreenPageWire = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse Jira screens response",
            )
            .await?;

            let page_count = page.values.len() as u64;
            screens.extend(page.values.into_iter().map(JiraScreen::from));
            start_at += page_count;

            let more_in_jira = !page.is_last && (page.total == 0 || start_at < page.total);
            if page_count == 0 || !more_in_jira {
                has_more = false;
                break;
            }
            if screens.len() >= effective_limit as usize {
                has_more = true;
                break;
            }
        }

        if screens.len() > effective_limit as usize {
            has_more = true;
            screens.truncate(effective_limit as usize);
        }
        let total = screens.len() as u32;
        Ok(JiraScreenList {
            screens,
            total,
            has_more,
        })
    }

    /// Reads one JIRA Cloud screen with its tabs and each tab's fields via:
    /// - `GET /rest/api/3/screens/{screenId}/tabs`
    /// - `GET /rest/api/3/screens/{screenId}/tabs/{tabId}/fields`
    /// - `GET /rest/api/3/screens?id={screenId}` (best-effort metadata lookup;
    ///   a `403` is ignored so project admins passing `project` still receive
    ///   tabs and fields).
    pub async fn get_jira_screen(
        &self,
        screen_id: u64,
        project: Option<&str>,
        tab: Option<&str>,
    ) -> Result<JiraScreenDetails> {
        self.require_jira_cloud("Reading a Jira screen", ServerDcGap::CloudOnly)?;

        let project_key = project.map(str::trim).filter(|p| !p.is_empty());
        let tab_filter = match tab {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    bail!("Tab ID or name must not be empty.");
                }
                Some(trimmed)
            }
            None => None,
        };

        let project_suffix = project_key
            .map(|p| format!("?projectKey={}", query_value(p)))
            .unwrap_or_default();

        let tabs_url = format!(
            "{}/rest/api/3/screens/{screen_id}/tabs{project_suffix}",
            self.instance_url()
        );
        let tabs_resp = self.get_json(&tabs_url).await?;
        let wire_tabs: Vec<ScreenTabWire> = Self::parse_json(
            Self::ensure_success(tabs_resp).await?,
            "Failed to parse Jira screen tabs response",
        )
        .await?;

        let selected_tabs: Vec<ScreenTabWire> = if let Some(filter) = tab_filter {
            let filter_id = filter.parse::<u64>().ok();
            let matched: Vec<ScreenTabWire> = wire_tabs
                .iter()
                .filter(|t| filter_id == Some(t.id) || t.name.eq_ignore_ascii_case(filter))
                .map(|t| ScreenTabWire {
                    id: t.id,
                    name: t.name.clone(),
                })
                .collect();
            if matched.is_empty() {
                let available: Vec<&str> = wire_tabs.iter().map(|t| t.name.as_str()).collect();
                if available.is_empty() {
                    bail!(
                        "Tab {filter:?} was not found on screen {screen_id} (screen has no tabs)."
                    );
                }
                bail!(
                    "Tab {filter:?} was not found on screen {screen_id}. Available tabs: {}",
                    available.join(", ")
                );
            }
            matched
        } else {
            wire_tabs
        };

        let mut tabs = Vec::with_capacity(selected_tabs.len());
        for wire_tab in selected_tabs {
            let fields_url = format!(
                "{}/rest/api/3/screens/{screen_id}/tabs/{}/fields{project_suffix}",
                self.instance_url(),
                wire_tab.id
            );
            let fields_resp = self.get_json(&fields_url).await?;
            let wire_fields: Vec<ScreenFieldWire> = Self::parse_json(
                Self::ensure_success(fields_resp).await?,
                "Failed to parse Jira screen tab fields response",
            )
            .await?;
            tabs.push(JiraScreenTab {
                id: wire_tab.id,
                name: wire_tab.name,
                fields: wire_fields
                    .into_iter()
                    .map(|f| JiraScreenField {
                        id: f.id,
                        name: f.name,
                    })
                    .collect(),
            });
        }

        let metadata = self.fetch_screen_metadata_best_effort(screen_id).await?;
        let (name, description, scope_type, scope_project) = match metadata {
            Some(screen) => (
                Some(screen.name),
                screen.description,
                screen.scope_type,
                screen.scope_project,
            ),
            None => (None, None, None, None),
        };

        Ok(JiraScreenDetails {
            id: screen_id,
            name,
            description,
            scope_type,
            scope_project,
            tabs,
        })
    }

    /// Fetches a single screen's summary metadata via `GET /rest/api/3/screens?id={screen_id}`,
    /// returning `Ok(None)` when the caller lacks global *Administer Jira* permission (`403`).
    async fn fetch_screen_metadata_best_effort(
        &self,
        screen_id: u64,
    ) -> Result<Option<JiraScreen>> {
        let url = format!("{}/rest/api/3/screens?id={screen_id}", self.instance_url());
        let response = self.get_json(&url).await?;
        if response.status() == StatusCode::FORBIDDEN {
            return Ok(None);
        }
        let page: ScreenPageWire = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse Jira screen metadata response",
        )
        .await?;
        Ok(page
            .values
            .into_iter()
            .find(|s| s.id == screen_id)
            .map(JiraScreen::from))
    }
}

#[cfg(test)]
pub(crate) mod test_fixtures {
    /// A `POST /rest/api/3/workflows` response with every property of the
    /// published `WorkflowReadResponse` schema, in the shapes a live site sends,
    /// and some properties no schema names (`future...`).
    pub(crate) const WORKFLOW_READ_RESPONSE: &str = r#"{
  "statuses": [
    {"id": "3", "statusReference": "3", "name": "In Progress", "statusCategory": "IN_PROGRESS",
     "scope": {"type": "GLOBAL"}, "description": "", "futureStatusField": null},
    {"id": "10017", "statusReference": "10017", "name": "Done", "statusCategory": "DONE",
     "scope": {"type": "PROJECT", "project": {"id": "10042"}}, "description": "Finished"}
  ],
  "workflows": [{
    "id": "1f686f68-ef60-427a-8cba-efc7bf339c9e",
    "name": "Gate Workflow",
    "description": "Gates Done",
    "scope": {"type": "PROJECT", "project": {"id": "10042"}},
    "isEditable": true,
    "taskId": "10100",
    "created": "2025-01-01T00:00:00Z",
    "updated": "2025-02-01T00:00:00Z",
    "version": {"id": "f010ac1b-3dd3-43a3-aa66-0ee8a447f76e", "versionNumber": 4},
    "startPointLayout": {"x": -100.00030899047852, "y": -153.00020599365234},
    "loopedTransitionContainerLayout": {"x": 317.0000915527344, "y": 114.99993896484375},
    "statuses": [
      {"statusReference": "3", "deprecated": false, "layout": {"x": 621.7734375, "y": -16.0},
       "properties": {"jira.issue.editable": "false"},
       "approvalConfiguration": {
         "active": "true", "conditionType": "number", "conditionValue": "1",
         "exclude": ["assignee"], "fieldId": "customfield_10003",
         "prePopulatedFieldId": "customfield_10004",
         "transitionApproved": "41", "transitionRejected": "11"}},
      {"statusReference": "10017", "deprecated": false, "layout": {"x": 807.5078125, "y": -16.0},
       "properties": {}}
    ],
    "transitions": [{
      "id": "41",
      "type": "DIRECTED",
      "name": "Done",
      "description": "  Sign off  ",
      "toStatusReference": "10017",
      "links": [{"fromStatusReference": "3", "fromPort": 7, "toPort": 3}],
      "customIssueEventId": "12",
      "properties": {"jira.i18n.title": "gh.workflow.preset.done", "opsbar-sequence": "0"},
      "transitionScreen": {"id": "b52095ad-a5b6-4ff6-afec-93ec5d2794b8",
        "ruleKey": "system:transition-screen", "parameters": {"screenId": "10021"}},
      "conditions": {
        "operation": "ALL",
        "conditions": [{"id": "c1", "ruleKey": "system:restrict-issue-transition",
          "parameters": {"accountIds": "allow-assignee", "roleIds": ""}}],
        "conditionGroups": [{
          "operation": "ANY",
          "conditions": [
            {"id": "c2", "ruleKey": "system:restrict-from-all-users",
             "parameters": {"restrictMode": "users"}},
            {"id": "c3", "ruleKey": "system:block-in-progress-approval", "parameters": {}}
          ],
          "conditionGroups": [{
            "operation": "ALL",
            "conditions": [{"ruleKey": "system:separation-of-duties",
              "parameters": {"fromStatusId": "3", "toStatusId": "10017"}}],
            "conditionGroups": []
          }]
        }]
      },
      "validators": [{"id": "e98cb75e-28e9-4f25-8fe6-1bafce920b7a",
        "ruleKey": "system:validate-field-value",
        "parameters": {"ruleType": "fieldMatchesRegularExpression", "regexp": "^Approved$",
          "fieldKey": "customfield_10918", "errorMessage": "Sign off \"first\"\nthen retry"},
        "futureRuleField": [1, null, true, {}]}],
      "actions": [{"id": "a1", "ruleKey": "system:update-field",
        "parameters": {"field": "resolution", "value": "10000", "mode": "replace"}}],
      "triggers": [{"id": "t1", "ruleKey": "system:development-triggers",
        "parameters": {"enabledTriggers": "branch-created-trigger"}}],
      "futureTransitionField": {"nested": {"deeper": []}}
    }],
    "futureWorkflowField": "kept"
  }],
  "futureTopLevelField": 9007199254740993
}"#;
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn cloud_client(uri: &str) -> AtlassianClient {
        AtlassianClient::new(uri, "u@example.com", "tok").unwrap()
    }

    fn pat_client(uri: &str) -> AtlassianClient {
        AtlassianClient::with_auth(
            uri,
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    #[test]
    fn uuid_detection_accepts_canonical_and_rejects_other_strings() {
        assert!(looks_like_uuid("f010ac1b-3dd3-43a3-aa66-0ee8a447f76e"));
        assert!(looks_like_uuid("F010AC1B-3DD3-43A3-AA66-0EE8A447F76E"));
        assert!(!looks_like_uuid("Software Simplified Workflow"));
        assert!(!looks_like_uuid("f010ac1b_3dd3_43a3_aa66_0ee8a447f76e"));
        assert!(!looks_like_uuid("f010ac1b-3dd3-43a3-aa66-0ee8a447f76z"));
    }

    #[tokio::test]
    async fn list_jira_workflows_paginates_filters_and_resolves_statuses() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10042",
                "key": "PROJ",
                "name": "Project",
                "projectTypeKey": "software",
                "issueTypes": []
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/workflows/search"))
            .and(query_param("startAt", "0"))
            .and(query_param("maxResults", "50"))
            .and(query_param("queryString", "soft"))
            .and(query_param("scope", "GLOBAL"))
            .and(query_param("isActive", "true"))
            .and(query_param("projectId", "10042"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 1,
                "total": 2,
                "isLast": false,
                "statuses": [{
                    "id": "10000",
                    "name": "To Do",
                    "description": "Open work",
                    "statusCategory": "TODO",
                    "statusReference": "ref-todo"
                }],
                "values": [{
                    "id": "wf-1",
                    "name": "Software Workflow",
                    "description": "  Main workflow  ",
                    "scope": { "type": "GLOBAL" },
                    "isEditable": true,
                    "version": { "versionNumber": 3 },
                    "statuses": [{
                        "statusReference": "ref-todo",
                        "deprecated": false,
                        "properties": { "jira.issue.editable": "true" }
                    }]
                }]
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/workflows/search"))
            .and(query_param("startAt", "1"))
            .and(query_param("maxResults", "50"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 1,
                "maxResults": 1,
                "total": 2,
                "isLast": true,
                "statuses": [{
                    "id": "10001",
                    "name": "Done",
                    "statusCategory": "DONE",
                    "statusReference": "ref-done"
                }],
                "values": [{
                    "id": "wf-2",
                    "name": "Software Subtask Workflow",
                    "description": "   ",
                    "scope": { "type": "PROJECT", "project": { "id": "10042" } },
                    "statuses": [
                        { "statusReference": "ref-done", "deprecated": true },
                        { "statusReference": "ref-unknown" }
                    ]
                }]
            })))
            .mount(&server)
            .await;

        let res = cloud_client(&server.uri())
            .list_jira_workflows(&WorkflowListOptions {
                query: Some(" soft ".to_string()),
                project: Some("PROJ".to_string()),
                scope: Some(WorkflowScopeFilter::Global),
                is_active: Some(true),
                include_transitions: false,
                limit: 0,
            })
            .await
            .unwrap();

        assert_eq!(res.total, 2);
        assert!(!res.has_more);
        assert_eq!(res.workflows[0].name, "Software Workflow");
        assert_eq!(
            res.workflows[0].description.as_deref(),
            Some("Main workflow")
        );
        assert_eq!(res.workflows[0].version_number, Some(3));
        assert_eq!(res.workflows[0].transitions, None);
        assert_eq!(res.workflows[0].statuses[0].name, "To Do");
        assert_eq!(res.workflows[0].statuses[0].id.as_deref(), Some("10000"));
        assert_eq!(
            res.workflows[0].statuses[0]
                .properties
                .get("jira.issue.editable")
                .map(String::as_str),
            Some("true")
        );

        assert_eq!(res.workflows[1].description, None);
        assert_eq!(res.workflows[1].scope_project_id.as_deref(), Some("10042"));
        assert!(res.workflows[1].statuses[0].deprecated);
        assert_eq!(res.workflows[1].statuses[1].name, "ref-unknown");
        assert_eq!(res.workflows[1].statuses[1].id, None);
    }

    #[tokio::test]
    async fn list_jira_workflows_expands_transitions_and_marks_has_more_on_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/workflows/search"))
            .and(query_param("expand", "values.transitions"))
            .and(query_param("projectId", "10099"))
            .and(query_param("scope", "PROJECT"))
            .and(query_param("isActive", "false"))
            .and(query_param("maxResults", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 1,
                "total": 3,
                "isLast": false,
                "statuses": [
                    { "id": "1", "name": "To Do", "statusCategory": "TODO", "statusReference": "s1" },
                    { "id": "2", "name": "Done", "statusCategory": "DONE", "statusReference": "s2" }
                ],
                "values": [{
                    "id": "wf-1",
                    "name": "Team Workflow",
                    "statuses": [{ "statusReference": "s1" }, { "statusReference": "s2" }],
                    "transitions": [{
                        "id": "11",
                        "name": "Finish",
                        "type": "DIRECTED",
                        "links": [
                            { "fromStatusReference": "s1" },
                            { "fromStatusReference": "s1" }
                        ],
                        "toStatusReference": "s2",
                        "transitionScreen": {
                            "ruleKey": "system:transition-screen",
                            "parameters": { "screenId": "10005" }
                        }
                    }]
                }]
            })))
            .mount(&server)
            .await;

        let res = cloud_client(&server.uri())
            .list_jira_workflows(&WorkflowListOptions {
                query: None,
                project: Some("10099".to_string()),
                scope: Some(WorkflowScopeFilter::Project),
                is_active: Some(false),
                include_transitions: true,
                limit: 1,
            })
            .await
            .unwrap();

        assert_eq!(res.total, 1);
        assert!(res.has_more);
        let transitions = res.workflows[0].transitions.as_ref().unwrap();
        assert_eq!(transitions.len(), 1);
        assert_eq!(transitions[0].from_statuses.len(), 1);
        assert_eq!(transitions[0].from_statuses[0].name, "To Do");
        assert_eq!(transitions[0].to_status.as_ref().unwrap().name, "Done");
        assert_eq!(transitions[0].screen_id.as_deref(), Some("10005"));
    }

    #[tokio::test]
    async fn list_jira_workflows_truncates_oversized_last_page_and_sets_has_more() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/workflows/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 1,
                "total": 2,
                "isLast": true,
                "statuses": [],
                "values": [
                    { "id": "wf-1", "name": "One" },
                    { "id": "wf-2", "name": "Two" }
                ]
            })))
            .mount(&server)
            .await;

        let res = cloud_client(&server.uri())
            .list_jira_workflows(&WorkflowListOptions {
                limit: 1,
                ..WorkflowListOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(res.total, 1);
        assert!(res.has_more);
    }

    #[tokio::test]
    async fn list_jira_workflows_rejects_blank_project() {
        let client = cloud_client("https://example.atlassian.net");
        let err = client
            .list_jira_workflows(&WorkflowListOptions {
                project: Some("  ".to_string()),
                ..WorkflowListOptions::default()
            })
            .await
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("Project key or ID must not be empty"));
    }

    #[tokio::test]
    async fn get_jira_workflow_by_uuid_and_fallback_to_name() {
        let server = MockServer::start().await;
        let uuid = "f010ac1b-3dd3-43a3-aa66-0ee8a447f76e";
        Mock::given(method("POST"))
            .and(path("/rest/api/3/workflows"))
            .and(body_json(serde_json::json!({ "workflowIds": [uuid] })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "statuses": [
                    { "id": "1", "name": "Open", "statusCategory": "TODO", "statusReference": "ref-1" },
                    { "id": "3", "name": "", "statusCategory": "IN_PROGRESS", "statusReference": "ref-3" }
                ],
                "workflows": [{
                    "id": uuid,
                    "name": "Default Workflow",
                    "description": "System default",
                    "scope": { "type": "GLOBAL" },
                    "isEditable": false,
                    "version": { "versionNumber": 1 },
                    "created": "2025-01-01T00:00:00Z",
                    "updated": "2025-02-01T00:00:00Z",
                    "statuses": [
                        { "statusReference": "ref-1" },
                        { "statusReference": "ref-3" }
                    ],
                    "transitions": [
                        {
                            "id": "1",
                            "name": "Create",
                            "type": "INITIAL",
                            "links": [],
                            "toStatusReference": "ref-1"
                        },
                        {
                            "id": "2",
                            "name": "Start",
                            "description": "Begin work",
                            "type": "DIRECTED",
                            "links": [{ "fromStatusReference": "ref-1" }],
                            "toStatusReference": "ref-3",
                            "transitionScreen": {
                                "ruleKey": "system:screen",
                                "parameters": { "screen": "10010" }
                            },
                            "conditions": {
                                "operation": "ALL",
                                "conditions": [{ "ruleKey": "system:restrict-from-all-users" }],
                                "conditionGroups": [{
                                    "operation": "ANY",
                                    "conditions": [{ "ruleKey": "system:only-assignee" }]
                                }]
                            },
                            "validators": [{ "ruleKey": "system:field-required" }],
                            "actions": [{ "ruleKey": "system:update-issue-field" }],
                            "triggers": [{ "ruleKey": "system:pr-merged" }]
                        }
                    ]
                }]
            })))
            .mount(&server)
            .await;

        let wf = cloud_client(&server.uri())
            .get_jira_workflow(&WorkflowSelector::NameOrId(uuid.to_string()))
            .await
            .unwrap();
        assert_eq!(wf.id, uuid);
        assert_eq!(wf.name, "Default Workflow");
        assert_eq!(wf.statuses[1].name, "ref-3");
        let transitions = wf.transitions.unwrap();
        assert_eq!(transitions.len(), 2);
        assert_eq!(transitions[0].transition_type, "INITIAL");
        assert_eq!(transitions[1].screen_id.as_deref(), Some("10010"));
        let keys = |rules: &[JiraWorkflowRule]| -> Vec<String> {
            rules.iter().map(|r| r.rule_key.clone()).collect()
        };
        let conditions = transitions[1].conditions.as_ref().unwrap();
        assert_eq!(
            keys(&conditions.conditions),
            vec!["system:restrict-from-all-users"]
        );
        assert_eq!(
            keys(&conditions.condition_groups[0].conditions),
            vec!["system:only-assignee"]
        );
        assert_eq!(
            keys(&transitions[1].validators),
            vec!["system:field-required"]
        );
        assert_eq!(
            keys(&transitions[1].actions),
            vec!["system:update-issue-field"]
        );
        assert_eq!(keys(&transitions[1].triggers), vec!["system:pr-merged"]);
    }

    /// Answers every `POST /rest/api/3/workflows` with `body`, byte for byte.
    async fn serve_workflows(body: &str) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/workflows"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;
        server
    }

    fn named(workflow: &str) -> WorkflowSelector {
        WorkflowSelector::NameOrId(workflow.to_string())
    }

    #[tokio::test]
    async fn export_jira_workflow_keeps_every_field_jira_sent() {
        let server = serve_workflows(test_fixtures::WORKFLOW_READ_RESPONSE).await;

        let export = cloud_client(&server.uri())
            .export_jira_workflow(&named("Gate Workflow"))
            .await
            .unwrap();
        let text = workflow_export_json(&export).unwrap();

        let sent: Value = serde_json::from_str(test_fixtures::WORKFLOW_READ_RESPONSE).unwrap();
        let written: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(written, sent);
        // Both sides above are read by the same parser, so the numbers, which a
        // parser can round, are compared as text too.
        for number in [
            "-100.00030899047852",
            "-153.00020599365234",
            "317.0000915527344",
            "114.99993896484375",
            "621.7734375",
            "807.5078125",
            "-16.0",
            "9007199254740993",
        ] {
            assert!(text.contains(number), "{number} was not kept:\n{text}");
        }
        assert!(text.ends_with("}\n"));
    }

    #[tokio::test]
    async fn get_jira_workflow_keeps_rule_parameters_and_the_condition_tree() {
        let server = serve_workflows(test_fixtures::WORKFLOW_READ_RESPONSE).await;

        let workflow = cloud_client(&server.uri())
            .get_jira_workflow(&named("Gate Workflow"))
            .await
            .unwrap();

        assert_eq!(
            workflow.version_id.as_deref(),
            Some("f010ac1b-3dd3-43a3-aa66-0ee8a447f76e")
        );
        assert_eq!(workflow.version_number, Some(4));
        let transition = &workflow.transitions.as_ref().unwrap()[0];
        assert_eq!(transition.custom_issue_event_id.as_deref(), Some("12"));
        assert_eq!(transition.properties["opsbar-sequence"], "0");
        assert_eq!(transition.screen_id.as_deref(), Some("10021"));
        let screen = transition.screen.as_ref().unwrap();
        assert_eq!(screen.rule_key, "system:transition-screen");
        assert_eq!(screen.parameters["screenId"], "10021");

        let validator = &transition.validators[0];
        assert_eq!(
            validator.id.as_deref(),
            Some("e98cb75e-28e9-4f25-8fe6-1bafce920b7a")
        );
        assert_eq!(validator.parameters["fieldKey"], "customfield_10918");
        assert_eq!(
            validator.parameters["errorMessage"],
            "Sign off \"first\"\nthen retry"
        );
        assert_eq!(transition.actions[0].parameters["mode"], "replace");
        assert_eq!(
            transition.triggers[0].parameters["enabledTriggers"],
            "branch-created-trigger"
        );

        let all = transition.conditions.as_ref().unwrap();
        assert_eq!(all.operation.as_deref(), Some("ALL"));
        assert_eq!(all.conditions[0].parameters["roleIds"], "");
        let any = &all.condition_groups[0];
        assert_eq!(any.operation.as_deref(), Some("ANY"));
        assert_eq!(any.conditions.len(), 2);
        let inner = &any.condition_groups[0];
        assert_eq!(inner.operation.as_deref(), Some("ALL"));
        assert_eq!(inner.conditions[0].id, None);
        assert_eq!(inner.conditions[0].parameters["toStatusId"], "10017");
    }

    #[tokio::test]
    async fn get_jira_workflow_tolerates_nulls_and_an_empty_condition_group() {
        let server = serve_workflows(
            r#"{"statuses": [], "workflows": [{"id": "w", "name": "w", "transitions": [{
                "id": "1", "name": "t", "type": "GLOBAL", "properties": null,
                "customIssueEventId": null,
                "conditions": {"operation": "ALL", "conditions": [], "conditionGroups": []},
                "validators": [{"ruleKey": "system:x", "parameters": null}]
            }]}]}"#,
        )
        .await;

        let workflow = cloud_client(&server.uri())
            .get_jira_workflow(&named("w"))
            .await
            .unwrap();
        let transition = &workflow.transitions.as_ref().unwrap()[0];
        assert_eq!(transition.conditions, None);
        assert!(transition.validators[0].parameters.is_empty());
        assert!(transition.properties.is_empty());
    }

    /// Capabilities with a rule of each source and two trigger types.
    fn capabilities_body() -> Value {
        serde_json::json!({
            "editorScope": "GLOBAL",
            "projectTypes": ["software"],
            "systemRules": [{
                "ruleKey": "system:validate-field-value",
                "ruleType": "Validator",
                "name": "Validate a field",
                "description": "Checks a field",
                "isVisible": true,
                "isAvailableForInitialTransition": true,
                "incompatibleRuleKeys": ["system:other"]
            }],
            "connectRules": [{ "ruleKey": "connect:expression-validator", "ruleType": "Validator",
                               "name": "Connect", "addonKey": "app" }],
            "forgeRules": [{ "ruleKey": "forge:expression-condition", "ruleType": "Condition",
                             "name": "Forge", "id": "ari:x" }],
            "triggerRules": [{ "ruleKey": "system:development-triggers", "availableTypes": [
                { "type": "branch-created-trigger", "name": "Branch created", "description": "b" },
                { "type": "commit-created-trigger", "name": "Commit created" }
            ]}],
            "futureField": true
        })
    }

    #[tokio::test]
    async fn get_jira_workflow_capabilities_resolves_a_workflow_name_to_its_id() {
        let server = serve_workflows(
            r#"{"statuses": [], "workflows": [{"id": "wf id&1", "name": "Named"}]}"#,
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/workflows/capabilities"))
            .and(query_param("workflowId", "wf id&1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(capabilities_body()))
            .expect(1)
            .mount(&server)
            .await;

        let capabilities = cloud_client(&server.uri())
            .get_jira_workflow_capabilities(&named("Named"))
            .await
            .unwrap();
        assert_eq!(capabilities.0, capabilities_body());

        let rules = capabilities.rules().unwrap();
        let listed: Vec<(&str, &str)> = rules
            .iter()
            .map(|r| (r.source, r.rule_key.as_str()))
            .collect();
        assert_eq!(
            listed,
            [
                ("system", "system:validate-field-value"),
                ("connect", "connect:expression-validator"),
                ("forge", "forge:expression-condition"),
                ("system", "system:development-triggers"),
                ("system", "system:development-triggers"),
            ]
        );
        assert_eq!(rules[0].initial_transition, Some(true));
        assert_eq!(rules[0].incompatible_rule_keys, ["system:other"]);
        assert_eq!(rules[1].initial_transition, None);
        assert_eq!(rules[3].rule_type, "Trigger");
        assert_eq!(
            rules[3].trigger_type.as_deref(),
            Some("branch-created-trigger")
        );
    }

    #[test]
    fn capability_rules_read_a_null_as_absent() {
        let rules = JiraWorkflowCapabilities(serde_json::json!({
            "systemRules": null,
            "connectRules": [{ "ruleKey": "connect:expression-validator", "ruleType": null,
                               "name": null, "description": null,
                               "isAvailableForInitialTransition": null,
                               "incompatibleRuleKeys": null }],
            "forgeRules": [{ "ruleKey": null, "description": null }],
            "triggerRules": [
                { "ruleKey": null, "availableTypes": null },
                { "ruleKey": "system:development-triggers",
                  "availableTypes": [{ "type": null, "name": null, "description": null }] }
            ]
        }))
        .rules()
        .unwrap();

        let keys: Vec<&str> = rules.iter().map(|r| r.rule_key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "connect:expression-validator",
                "",
                "system:development-triggers"
            ]
        );
        assert!(rules.iter().all(|r| r.description.is_empty()));
        assert_eq!(rules[0].initial_transition, None);
        assert_eq!(rules[2].trigger_type.as_deref(), Some(""));
    }

    #[tokio::test]
    async fn get_jira_workflow_capabilities_by_project_and_issue_type() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10010",
                "key": "PROJ",
                "name": "Project",
                "projectTypeKey": "software",
                "issueTypes": [{ "id": "10001", "name": "Task", "subtask": false }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/workflows/capabilities"))
            .and(query_param("projectId", "10010"))
            .and(query_param("issueTypeId", "10001"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let capabilities = cloud_client(&server.uri())
            .get_jira_workflow_capabilities(&WorkflowSelector::ProjectAndIssueType {
                project: "PROJ".to_string(),
                issue_type: "task".to_string(),
            })
            .await
            .unwrap();
        assert!(capabilities.rules().unwrap().is_empty());
    }

    #[tokio::test]
    async fn get_jira_workflow_capabilities_reports_failures() {
        let server = serve_workflows(r#"{"workflows": [{"name": "No ID"}]}"#).await;
        let client = cloud_client(&server.uri());
        let err = client
            .get_jira_workflow_capabilities(&named("No ID"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("without an ID"), "{err}");

        let server = serve_workflows(r#"{"workflows": [{"id": "w"}]}"#).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/workflows/capabilities"))
            .respond_with(ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;
        let err = cloud_client(&server.uri())
            .get_jira_workflow_capabilities(&named("w"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"), "{err}");

        assert!(
            JiraWorkflowCapabilities(serde_json::json!({ "systemRules": 1 }))
                .rules()
                .is_err()
        );
    }

    #[tokio::test]
    async fn get_jira_workflow_falls_back_from_uuid_to_name_and_errors_when_missing() {
        let server = MockServer::start().await;
        let uuid = "11111111-2222-3333-4444-555555555555";
        Mock::given(method("POST"))
            .and(path("/rest/api/3/workflows"))
            .and(body_json(serde_json::json!({ "workflowIds": [uuid] })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "statuses": [],
                "workflows": []
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/workflows"))
            .and(body_json(serde_json::json!({ "workflowNames": [uuid] })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "statuses": [],
                "workflows": [{ "id": "real-id", "name": uuid }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/workflows"))
            .and(body_json(serde_json::json!({ "workflowNames": ["Nope"] })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "statuses": [],
                "workflows": []
            })))
            .mount(&server)
            .await;

        let client = cloud_client(&server.uri());
        let wf = client
            .get_jira_workflow(&WorkflowSelector::NameOrId(uuid.to_string()))
            .await
            .unwrap();
        assert_eq!(wf.id, "real-id");

        let err = client
            .get_jira_workflow(&WorkflowSelector::NameOrId("Nope".to_string()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("was not found"));

        let blank_err = client
            .get_jira_workflow(&WorkflowSelector::NameOrId("  ".to_string()))
            .await
            .unwrap_err();
        assert!(blank_err
            .to_string()
            .contains("Workflow name or ID must not be empty"));
    }

    #[tokio::test]
    async fn get_jira_workflow_by_project_and_issue_type_resolves_names_and_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10010",
                "key": "PROJ",
                "name": "Project",
                "projectTypeKey": "software",
                "issueTypes": [
                    { "id": "10001", "name": "Task", "subtask": false }
                ]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/EMPTY"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10011",
                "key": "EMPTY",
                "name": "Empty",
                "projectTypeKey": "software",
                "issueTypes": []
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/workflows"))
            .and(body_json(serde_json::json!({
                "projectAndIssueTypes": [{ "projectId": "10010", "issueTypeId": "10001" }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "statuses": [],
                "workflows": [{ "id": "wf-task", "name": "Task Workflow" }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/workflows"))
            .and(body_json(serde_json::json!({
                "projectAndIssueTypes": [{ "projectId": "10010", "issueTypeId": "99999" }]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "statuses": [],
                "workflows": []
            })))
            .mount(&server)
            .await;

        let client = cloud_client(&server.uri());
        let wf = client
            .get_jira_workflow(&WorkflowSelector::ProjectAndIssueType {
                project: "PROJ".to_string(),
                issue_type: "task".to_string(),
            })
            .await
            .unwrap();
        assert_eq!(wf.name, "Task Workflow");

        let numeric_miss = client
            .get_jira_workflow(&WorkflowSelector::ProjectAndIssueType {
                project: "PROJ".to_string(),
                issue_type: "99999".to_string(),
            })
            .await
            .unwrap_err();
        assert!(numeric_miss.to_string().contains("No workflow found"));

        let bad_type = client
            .get_jira_workflow(&WorkflowSelector::ProjectAndIssueType {
                project: "PROJ".to_string(),
                issue_type: "Epic".to_string(),
            })
            .await
            .unwrap_err();
        assert!(bad_type.to_string().contains("Available issue types: Task"));

        let empty_types = client
            .get_jira_workflow(&WorkflowSelector::ProjectAndIssueType {
                project: "EMPTY".to_string(),
                issue_type: "Epic".to_string(),
            })
            .await
            .unwrap_err();
        assert!(empty_types.to_string().contains("was not found"));

        assert!(client
            .get_jira_workflow(&WorkflowSelector::ProjectAndIssueType {
                project: " ".to_string(),
                issue_type: "Task".to_string(),
            })
            .await
            .is_err());
        assert!(client
            .get_jira_workflow(&WorkflowSelector::ProjectAndIssueType {
                project: "PROJ".to_string(),
                issue_type: " ".to_string(),
            })
            .await
            .is_err());
    }

    #[tokio::test]
    async fn list_jira_screens_paginates_filters_and_handles_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens"))
            .and(query_param("startAt", "0"))
            .and(query_param("maxResults", "100"))
            .and(query_param("queryString", "default"))
            .and(query_param("scope", "GLOBAL"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 1,
                "total": 2,
                "isLast": false,
                "values": [{
                    "id": 1,
                    "name": "Default Screen",
                    "description": "Allows to update all system fields.",
                    "scope": { "type": "GLOBAL" }
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens"))
            .and(query_param("startAt", "1"))
            .and(query_param("maxResults", "100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 1,
                "maxResults": 1,
                "total": 2,
                "isLast": true,
                "values": [{
                    "id": 2,
                    "name": "Project Default Screen",
                    "scope": { "type": "PROJECT", "project": { "key": "PROJ", "id": "10000" } }
                }]
            })))
            .mount(&server)
            .await;

        let res = cloud_client(&server.uri())
            .list_jira_screens(&ScreenListOptions {
                query: Some(" default ".to_string()),
                scope: Some(ScreenScopeFilter::Global),
                limit: 0,
            })
            .await
            .unwrap();
        assert_eq!(res.total, 2);
        assert!(!res.has_more);
        assert_eq!(res.screens[0].id, 1);
        assert_eq!(res.screens[1].scope_project.as_deref(), Some("PROJ"));
    }

    #[tokio::test]
    async fn list_jira_screens_truncates_and_marks_has_more() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens"))
            .and(query_param("scope", "TEMPLATE"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 1,
                "total": 2,
                "isLast": true,
                "values": [
                    { "id": 1, "name": "Screen 1" },
                    { "id": 2, "name": "Screen 2" }
                ]
            })))
            .mount(&server)
            .await;

        let res = cloud_client(&server.uri())
            .list_jira_screens(&ScreenListOptions {
                query: None,
                scope: Some(ScreenScopeFilter::Template),
                limit: 1,
            })
            .await
            .unwrap();
        assert_eq!(res.total, 1);
        assert!(res.has_more);
    }

    #[tokio::test]
    async fn get_jira_screen_fetches_tabs_fields_and_metadata() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/1/tabs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "id": 10, "name": "Field Tab" },
                { "id": 11, "name": "Details" }
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/1/tabs/10/fields"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "id": "summary", "name": "Summary" },
                { "id": "customfield_10016", "name": "Story Points" }
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/1/tabs/11/fields"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens"))
            .and(query_param("id", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "isLast": true,
                "values": [{
                    "id": 1,
                    "name": "Default Screen",
                    "description": "System default screen",
                    "scope": { "type": "GLOBAL" }
                }]
            })))
            .mount(&server)
            .await;

        let client = cloud_client(&server.uri());
        let details = client.get_jira_screen(1, None, None).await.unwrap();
        assert_eq!(details.id, 1);
        assert_eq!(details.name.as_deref(), Some("Default Screen"));
        assert_eq!(details.tabs.len(), 2);
        assert_eq!(details.tabs[0].fields.len(), 2);
        assert_eq!(details.tabs[0].fields[1].id, "customfield_10016");
        assert!(details.tabs[1].fields.is_empty());

        let single_tab = client
            .get_jira_screen(1, None, Some("details"))
            .await
            .unwrap();
        assert_eq!(single_tab.tabs.len(), 1);
        assert_eq!(single_tab.tabs[0].id, 11);

        let by_id = client.get_jira_screen(1, None, Some("10")).await.unwrap();
        assert_eq!(by_id.tabs.len(), 1);
        assert_eq!(by_id.tabs[0].name, "Field Tab");

        let miss = client
            .get_jira_screen(1, None, Some("Other"))
            .await
            .unwrap_err();
        assert!(miss
            .to_string()
            .contains("Available tabs: Field Tab, Details"));

        let blank_tab = client
            .get_jira_screen(1, None, Some("  "))
            .await
            .unwrap_err();
        assert!(blank_tab
            .to_string()
            .contains("Tab ID or name must not be empty"));
    }

    #[tokio::test]
    async fn get_jira_screen_passes_project_key_and_tolerates_403_metadata() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/42/tabs"))
            .and(query_param("projectKey", "PROJ"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "id": 100, "name": "Main" }
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/42/tabs/100/fields"))
            .and(query_param("projectKey", "PROJ"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "id": "summary", "name": "Summary" }
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens"))
            .and(query_param("id", "42"))
            .respond_with(ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let details = cloud_client(&server.uri())
            .get_jira_screen(42, Some(" PROJ "), None)
            .await
            .unwrap();
        assert_eq!(details.id, 42);
        assert_eq!(details.name, None);
        assert_eq!(details.tabs.len(), 1);
        assert_eq!(details.tabs[0].fields[0].id, "summary");
    }

    #[tokio::test]
    async fn get_jira_screen_errors_cleanly_when_filtering_empty_tabs() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/7/tabs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;

        let err = cloud_client(&server.uri())
            .get_jira_screen(7, None, Some("Main"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("screen has no tabs"));
    }

    #[tokio::test]
    async fn server_dc_pat_refused_before_sending_anything() {
        let server = MockServer::start().await;
        let client = pat_client(&server.uri());

        assert!(client
            .list_jira_workflows(&WorkflowListOptions::default())
            .await
            .is_err());
        assert!(client
            .get_jira_workflow(&WorkflowSelector::NameOrId("jira".to_string()))
            .await
            .is_err());
        assert!(client
            .list_jira_screens(&ScreenListOptions::default())
            .await
            .is_err());
        assert!(client.get_jira_screen(1, None, None).await.is_err());
        let jira = WorkflowSelector::NameOrId("jira".to_string());
        assert!(client.export_jira_workflow(&jira).await.is_err());
        assert!(client.get_jira_workflow_capabilities(&jira).await.is_err());

        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
