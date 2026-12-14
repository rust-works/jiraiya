//! Writing the workflow schemes of company-managed JIRA Cloud projects
//! (rust-works/jiraiya#957):
//! - `POST /rest/api/3/workflowscheme`
//! - `POST /rest/api/3/workflowscheme/update` and `…/update/mappings`
//! - `DELETE /rest/api/3/workflowscheme/{id}`
//! - `PUT /rest/api/3/workflowscheme/project`
//! - `GET /rest/api/3/workflowscheme/{id}/projectUsages`
//!
//! What Jira Cloud does with them, as tried on a live site, decides most of
//! what is here:
//!
//! - An update has no draft: it applies at once to every project on the
//!   scheme. It replaces the whole scheme, so a mapping left out is removed
//!   and a default workflow left out is refused. An update is therefore made
//!   of the scheme as it was read, with the changes applied.
//! - It asks for a new status for every status an issue type's new workflow
//!   lacks, whether or not an issue has that status, and even of a scheme no
//!   project uses. `update/mappings` names them. Of a scheme no project uses
//!   it then refuses the mappings, so a change that needs one cannot be made
//!   there.
//! - When it has issues to move it answers `303` with the task's address, and
//!   an empty body; otherwise `200`.
//! - A project that has an issue cannot be assigned a scheme.
//! - A project in the trash still holds its scheme, which Jira then treats as
//!   in use, but `projectUsages` does not list it.
//!
//! Server and Data Center are not supported; every method refuses a personal
//! access token before sending anything.

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::error::AtlassianError;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_scheme::JiraWorkflowScheme;
use crate::atlassian::jira_types::string_or_number;
use crate::atlassian::jira_workflow_screen::WorkflowSelector;
use crate::atlassian::jira_workflow_write::{named_projects, WorkflowProject, WorkflowTask};
use crate::atlassian::request_url::path_segment;
use crate::atlassian::unconfirmed_create::Create;
use crate::utils::terminal;

/// The path a workflow scheme is created at.
const CREATE_PATH: &str = "/rest/api/3/workflowscheme";

/// The path a workflow scheme is updated at.
const UPDATE_PATH: &str = "/rest/api/3/workflowscheme/update";

/// The path a workflow scheme is assigned to a project at.
const ASSIGN_PATH: &str = "/rest/api/3/workflowscheme/project";

/// The workflow Jira gives a scheme created without a default.
const SYSTEM_WORKFLOW: &str = "jira";

/// The `style` Jira gives a team-managed project.
const TEAM_MANAGED: &str = "next-gen";

/// The scope type of a scheme or workflow that is one project's own.
const PROJECT_SCOPE: &str = "PROJECT";

/// One issue type and the workflow its issues are to follow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemeMappingArg {
    /// Issue type name or ID.
    pub issue_type: String,
    /// Workflow name or ID.
    pub workflow: String,
}

impl FromStr for SchemeMappingArg {
    type Err = String;

    /// Reads `TYPE=WORKFLOW`. The first `=` separates them, since a workflow's
    /// name may hold one.
    fn from_str(text: &str) -> std::result::Result<Self, Self::Err> {
        match text.split_once('=') {
            Some((issue_type, workflow))
                if !issue_type.trim().is_empty() && !workflow.trim().is_empty() =>
            {
                Ok(Self {
                    issue_type: issue_type.trim().to_string(),
                    workflow: workflow.trim().to_string(),
                })
            }
            _ => Err("expected ISSUETYPE=WORKFLOW".to_string()),
        }
    }
}

/// Where the issues in a status go when their new workflow does not have it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusMoveArg {
    /// The issue type it is for, by name or ID; every one when `None`.
    pub issue_type: Option<String>,
    /// The status left, by name or ID.
    pub from: String,
    /// The status taken, by name or ID.
    pub to: String,
}

impl FromStr for StatusMoveArg {
    type Err = String;

    /// Reads `[TYPE:]OLD=NEW`.
    fn from_str(text: &str) -> std::result::Result<Self, Self::Err> {
        let expected = || "expected OLD=NEW or ISSUETYPE:OLD=NEW".to_string();
        let (from, to) = text.split_once('=').ok_or_else(expected)?;
        let (issue_type, from) = match from.split_once(':') {
            Some((issue_type, from)) => (Some(issue_type.trim()), from),
            None => (None, from),
        };
        if from.trim().is_empty() || to.trim().is_empty() || issue_type == Some("") {
            return Err(expected());
        }
        Ok(Self {
            issue_type: issue_type.map(str::to_string),
            from: from.trim().to_string(),
            to: to.trim().to_string(),
        })
    }
}

/// A workflow scheme to create.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewWorkflowScheme {
    /// Its name.
    pub name: String,
    /// Its description.
    pub description: Option<String>,
    /// The workflow of every issue type not mapped, by name or ID.
    pub default_workflow: Option<String>,
    /// The issue types with a workflow of their own.
    pub mappings: Vec<SchemeMappingArg>,
}

/// What to change of a workflow scheme. Everything not named is kept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkflowSchemeChange {
    /// A new name.
    pub name: Option<String>,
    /// A new description; empty clears it.
    pub description: Option<String>,
    /// A new default workflow, by name or ID.
    pub default_workflow: Option<String>,
    /// Issue types to give a workflow of their own, or another one.
    pub map: Vec<SchemeMappingArg>,
    /// Issue types to put back on the default workflow.
    pub unmap: Vec<String>,
    /// Where issues go from statuses their new workflow lacks.
    pub moves: Vec<StatusMoveArg>,
}

impl WorkflowSchemeChange {
    /// Whether it asks for nothing.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// A workflow as a scheme refers to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SchemeWorkflow {
    /// Workflow ID.
    pub id: String,
    /// Workflow name.
    pub name: String,
}

impl SchemeWorkflow {
    fn quoted(&self) -> String {
        format!("\"{}\"", terminal::line(&self.name))
    }
}

/// An issue type and its workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SchemeTypeWorkflow {
    /// Issue type ID.
    pub issue_type_id: String,
    /// Issue type name, when the site lists the type.
    pub issue_type: String,
    /// Its workflow.
    pub workflow: SchemeWorkflow,
}

/// A create that may be sent.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SchemeCreatePlan {
    /// The new scheme's name.
    pub name: String,
    /// The default workflow given; Jira's `jira` workflow when `None`.
    pub default_workflow: Option<SchemeWorkflow>,
    /// The mapped issue types.
    pub mappings: Vec<SchemeTypeWorkflow>,
    /// The request's body.
    pub body: Value,
}

impl SchemeCreatePlan {
    /// The request's path.
    pub const PATH: &'static str = CREATE_PATH;

    /// The default workflow and the mappings, a line each.
    pub fn lines(&self) -> Vec<String> {
        let default = self.default_workflow.as_ref().map_or_else(
            || format!("\"{SYSTEM_WORKFLOW}\" (Jira's, none being given)"),
            SchemeWorkflow::quoted,
        );
        std::iter::once(format!("Default workflow: {default}"))
            .chain(
                self.mappings
                    .iter()
                    .map(|m| format!("{}: {}", terminal::line(&m.issue_type), m.workflow.quoted())),
            )
            .collect()
    }
}

/// An update that may be sent, once nothing is in `problems`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SchemeUpdatePlan {
    /// Scheme ID.
    pub id: u64,
    /// Scheme name, before the update.
    pub name: String,
    /// What the update changes; empty when it changes nothing.
    pub changes: Vec<String>,
    /// The status moves it asks Jira for.
    pub moves: Vec<String>,
    /// The projects the change applies to.
    pub projects: Vec<WorkflowProject>,
    /// The request's body.
    pub body: Value,
    /// Why jiraiya will not send it.
    pub problems: Vec<String>,
}

impl SchemeUpdatePlan {
    /// The request's path.
    pub const PATH: &'static str = UPDATE_PATH;

    /// `workflow scheme "Name" (ID 1)`.
    pub fn named(&self) -> String {
        named_scheme(&self.name, self.id)
    }

    /// Whom the update reaches.
    pub fn reach(&self) -> String {
        match self.projects.len() {
            0 => "No project uses it.".to_string(),
            count => format!(
                "It applies at once to the {} using it: {}.",
                if count == 1 {
                    "project".to_string()
                } else {
                    format!("{count} projects")
                },
                named_projects(&self.projects)
            ),
        }
    }
}

/// What an update did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SentSchemeUpdate {
    /// The task moving issues to their new statuses, when Jira started one.
    pub task_id: Option<String>,
}

/// The task of a scheme update, with what it says it could not do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SchemeTask {
    /// The task.
    #[serde(flatten)]
    pub task: WorkflowTask,
    /// What the task reports of its work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
}

impl Borrow<WorkflowTask> for SchemeTask {
    fn borrow(&self) -> &WorkflowTask {
        &self.task
    }
}

impl SchemeTask {
    /// Why it did not do all its work, when it finished without doing it.
    pub fn failure(&self) -> Option<String> {
        if !self.task.is_finished() {
            return None;
        }
        let what = if self.task.status == "COMPLETE" {
            let result = self.result.as_ref()?;
            let failed = result["numberOfFailedIssues"].as_u64().unwrap_or(0).max(
                result["failedIssues"]
                    .as_object()
                    .map_or(0, |issues| issues.len() as u64),
            );
            let errors = &result["simpleErrorCollection"];
            let said: Vec<String> = errors["errorMessages"]
                .as_array()
                .into_iter()
                .flatten()
                .chain(
                    errors["errors"]
                        .as_object()
                        .into_iter()
                        .flat_map(Map::values),
                )
                .filter_map(Value::as_str)
                .map(terminal::line)
                .collect();
            match (failed, said.is_empty()) {
                (0, true) => return None,
                (0, false) => format!("finished with errors: {}", said.join("; ")),
                (failed, _) => format!("finished, but could not move {failed} issue(s)"),
            }
        } else {
            let message = self
                .task
                .message
                .as_deref()
                .map(|message| format!(": {}", terminal::line(message)))
                .unwrap_or_default();
            format!("ended {}{message}", terminal::line(&self.task.status))
        };
        Some(format!(
            "Task {} {what}. Jira accepted the change to the workflow scheme, but issues may not \
             have been moved to their new statuses",
            terminal::line(&self.task.id)
        ))
    }
}

/// A delete of a workflow scheme no project uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SchemeDeletePlan {
    /// Scheme ID.
    pub id: u64,
    /// Scheme name.
    pub name: String,
    /// The version the site has.
    version: Option<String>,
    /// The request's path.
    pub path: String,
}

impl SchemeDeletePlan {
    /// `workflow scheme "Name" (ID 1)`.
    pub fn named(&self) -> String {
        named_scheme(&self.name, self.id)
    }
}

/// An assignment of a workflow scheme to a project.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SchemeAssignPlan {
    /// The project.
    pub project: WorkflowProject,
    /// The scheme to assign.
    pub scheme_id: u64,
    /// Its name.
    pub scheme_name: String,
    /// The default workflow and mappings the project gets, a line each.
    pub workflows: Vec<String>,
    /// The scheme the project uses now, described.
    pub current: Option<String>,
    /// Whether the project uses the scheme already, so nothing is sent.
    pub unchanged: bool,
    /// The request's body.
    pub body: Value,
}

impl SchemeAssignPlan {
    /// The request's path.
    pub const PATH: &'static str = ASSIGN_PATH;

    /// `workflow scheme "Name" (ID 1)`.
    pub fn named(&self) -> String {
        named_scheme(&self.scheme_name, self.scheme_id)
    }

    /// `, replacing …`, or nothing when Jira reported no current scheme.
    pub fn replacing(&self) -> String {
        self.current
            .as_ref()
            .map(|current| format!(", replacing {current}"))
            .unwrap_or_default()
    }
}

fn named_scheme(name: &str, id: u64) -> String {
    format!("workflow scheme \"{}\" (ID {id})", terminal::line(name))
}

/// An issue type of the site.
#[derive(Debug, Deserialize)]
struct SiteIssueType {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    scope: Option<SiteScope>,
}

#[derive(Debug, Deserialize)]
struct SiteScope {
    #[serde(rename = "type", default)]
    scope_type: Option<String>,
}

/// The issue types a company-managed scheme can map: the site's, not those a
/// team-managed project has of its own.
struct IssueTypes(Vec<SiteIssueType>);

impl IssueTypes {
    /// The issue type `wanted` names, by ID or name.
    fn resolve(&self, wanted: &str) -> Result<&SiteIssueType> {
        let wanted = wanted.trim();
        if let Some(found) = self.0.iter().find(|t| t.id == wanted) {
            return Ok(found);
        }
        let named: Vec<&SiteIssueType> = self
            .0
            .iter()
            .filter(|t| t.name.to_lowercase() == wanted.to_lowercase())
            .collect();
        match named.as_slice() {
            [found] => Ok(found),
            [] => bail!(
                "No issue type is called {wanted:?}. The site's issue types: {}",
                self.0
                    .iter()
                    .map(|t| terminal::line(&t.name))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            several => bail!(
                "Several issue types are called {wanted:?}; give the ID of one: {}",
                several
                    .iter()
                    .map(|t| terminal::line(&t.id))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    fn name_of(&self, id: &str) -> String {
        self.0
            .iter()
            .find(|t| t.id == id)
            .map_or_else(|| format!("issue type {id}"), |t| t.name.clone())
    }
}

/// The answer of `…/update/mappings`.
#[derive(Debug, Deserialize)]
struct RequiredMappingsWire {
    #[serde(rename = "statusMappingsByIssueTypes", default)]
    by_issue_type: Vec<RequiredByTypeWire>,
    #[serde(rename = "statusMappingsByWorkflows", default)]
    by_workflow: Vec<RequiredByWorkflowWire>,
    #[serde(default)]
    statuses: Vec<StatusWire>,
    #[serde(rename = "statusesPerWorkflow", default)]
    per_workflow: Vec<PerWorkflowWire>,
}

#[derive(Debug, Deserialize)]
struct RequiredByTypeWire {
    #[serde(rename = "issueTypeId")]
    issue_type_id: String,
    #[serde(rename = "statusIds", default)]
    status_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct RequiredByWorkflowWire {
    #[serde(rename = "sourceWorkflowId")]
    source: String,
    #[serde(rename = "targetWorkflowId")]
    target: String,
    #[serde(rename = "statusIds", default)]
    status_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct StatusWire {
    id: String,
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize)]
struct PerWorkflowWire {
    #[serde(rename = "workflowId")]
    workflow_id: String,
    #[serde(default)]
    statuses: Vec<String>,
}

impl RequiredMappingsWire {
    /// The name of status `id`, or the ID where Jira gave no name.
    fn status_name(&self, id: &str) -> String {
        self.statuses
            .iter()
            .find(|s| s.id == id)
            .map_or_else(|| id.to_string(), |s| terminal::line(&s.name))
    }
}

/// A status move with its statuses and issue type found.
struct Move<'a> {
    arg: &'a StatusMoveArg,
    issue_type_id: Option<String>,
    used: bool,
}

/// The configuration a scheme is to have.
struct Configuration {
    default: SchemeWorkflow,
    mappings: BTreeMap<String, SchemeWorkflow>,
}

impl Configuration {
    fn workflow_of(&self, issue_type: &str) -> &SchemeWorkflow {
        self.mappings.get(issue_type).unwrap_or(&self.default)
    }

    /// The `workflowsForIssueTypes` of a request.
    fn wire(&self) -> Vec<Value> {
        let mut by_workflow: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (issue_type, workflow) in &self.mappings {
            by_workflow
                .entry(&workflow.id)
                .or_default()
                .push(issue_type);
        }
        by_workflow
            .into_iter()
            .map(|(workflow, types)| json!({"workflowId": workflow, "issueTypeIds": types}))
            .collect()
    }
}

/// The status moves of an update, as Jira takes them and as they are shown.
#[derive(Default)]
struct PlannedMoves {
    by_issue_type: Vec<Value>,
    by_workflow: Vec<Value>,
    shown: Vec<String>,
    problems: Vec<String>,
}

/// Fits `moves` to what Jira says it `required`, whose issue types take the
/// workflows of `new`.
fn plan_moves(
    required: &RequiredMappingsWire,
    mut moves: Vec<Move<'_>>,
    new: &Configuration,
    types: &IssueTypes,
) -> PlannedMoves {
    let status_name = |id: &str| required.status_name(id);
    let statuses_of = |workflow: &str| -> Vec<&str> {
        required
            .per_workflow
            .iter()
            .find(|w| w.workflow_id == workflow)
            .map(|w| w.statuses.iter().map(String::as_str).collect())
            .unwrap_or_default()
    };
    let is_status = |status: &str, wanted: &str| {
        status == wanted || status_name(status).to_lowercase() == wanted.to_lowercase()
    };
    // The move for `status`: the one of `issue_type` before the one for all.
    let find = |moves: &[Move<'_>], issue_type: Option<&str>, status: &str| {
        let of = |wanted: Option<&str>| {
            moves.iter().position(|m| {
                m.issue_type_id.as_deref() == wanted && is_status(status, &m.arg.from)
            })
        };
        issue_type
            .and_then(|issue_type| of(Some(issue_type)))
            .or_else(|| of(None))
    };
    // The status of `workflow` that `wanted` names.
    let target = |workflow: &str, wanted: &str| {
        statuses_of(workflow)
            .into_iter()
            .find(|status| is_status(status, wanted))
            .map(str::to_string)
    };

    let mut planned = PlannedMoves::default();
    for entry in &required.by_issue_type {
        let issue_type = &entry.issue_type_id;
        let type_name = terminal::line(&types.name_of(issue_type));
        let workflow = new.workflow_of(issue_type);
        let mut mappings = Vec::new();
        for status in &entry.status_ids {
            let from = status_name(status);
            let choices = statuses_of(&workflow.id)
                .into_iter()
                .map(status_name)
                .collect::<Vec<_>>()
                .join(", ");
            let Some(index) = find(&moves, Some(issue_type), status) else {
                planned.problems.push(format!(
                    "Issue type \"{type_name}\" needs a new status for \"{from}\", which its new \
                     workflow {} lacks: give a move from \"{from}\" to one of {choices} \
                     (`--move-status`, MCP `status_moves`)",
                    workflow.quoted()
                ));
                continue;
            };
            moves[index].used = true;
            let wanted = &moves[index].arg.to;
            let Some(to) = target(&workflow.id, wanted) else {
                planned.problems.push(format!(
                    "Issue type \"{type_name}\" cannot move from \"{from}\" to \"{}\": its new \
                     workflow {} has {choices}",
                    terminal::line(wanted),
                    workflow.quoted()
                ));
                continue;
            };
            planned.shown.push(format!(
                "{type_name}: \"{from}\" to \"{}\"",
                status_name(&to)
            ));
            mappings.push(json!({"oldStatusId": status, "newStatusId": to}));
        }
        if !mappings.is_empty() {
            planned
                .by_issue_type
                .push(json!({"issueTypeId": issue_type, "statusMappings": mappings}));
        }
    }

    // The same moves by workflow, where the moves for every issue type give
    // them all; what an issue type needs otherwise is above.
    for entry in &required.by_workflow {
        let mut mappings = Vec::new();
        for status in &entry.status_ids {
            let found = find(&moves, None, status)
                .and_then(|index| Some((index, target(&entry.target, &moves[index].arg.to)?)));
            if let Some((index, to)) = found {
                moves[index].used = true;
                mappings.push(json!({"oldStatusId": status, "newStatusId": to}));
            } else if required.by_issue_type.is_empty() {
                planned.problems.push(format!(
                    "Status \"{}\" needs a new status in the new workflow: give a move to one of \
                     {} (`--move-status`, MCP `status_moves`)",
                    status_name(status),
                    statuses_of(&entry.target)
                        .into_iter()
                        .map(status_name)
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
        if mappings.len() == entry.status_ids.len() && !mappings.is_empty() {
            planned.by_workflow.push(json!({
                "oldWorkflowId": entry.source,
                "newWorkflowId": entry.target,
                "statusMappings": mappings,
            }));
        }
    }

    for unused in moves.iter().filter(|m| !m.used) {
        let of = unused
            .arg
            .issue_type
            .as_ref()
            .map(|t| format!(" of \"{}\"", terminal::line(t)))
            .unwrap_or_default();
        planned.problems.push(format!(
            "The move from \"{}\"{of} moves nothing: this change does not take that status away",
            terminal::line(&unused.arg.from)
        ));
    }
    planned
}

/// Why a change to a scheme no project uses cannot be sent. Jira asks for
/// status mappings there as of any scheme, and refuses them.
fn plan_unused_moves(
    required: &RequiredMappingsWire,
    moves: &[Move<'_>],
    types: &IssueTypes,
) -> PlannedMoves {
    let mut planned = PlannedMoves::default();
    let lacking: Vec<String> = required
        .by_issue_type
        .iter()
        .map(|entry| {
            let statuses: Vec<String> = entry
                .status_ids
                .iter()
                .map(|id| format!("\"{}\"", required.status_name(id)))
                .collect();
            format!(
                "{} ({})",
                terminal::line(&types.name_of(&entry.issue_type_id)),
                statuses.join(", ")
            )
        })
        .collect();
    if !lacking.is_empty() {
        planned.problems.push(format!(
            "No project uses this scheme, and Jira cannot make this change to such a scheme: it \
             asks where the issues of these statuses go and then refuses the answer: {}. Delete \
             the scheme and create it as wanted (`jira workflow-scheme delete`, then `create`), \
             or edit it in Jira. A project in the trash still holds its scheme and is not listed: \
             restore it to change the scheme",
            lacking.join("; ")
        ));
    } else if !moves.is_empty() {
        planned.problems.push(
            "No project uses this scheme, so there are no issues to move; give no status moves"
                .to_string(),
        );
    }
    planned
}

/// Says why Jira refused a scheme update with `409`.
fn explain_conflict(error: anyhow::Error) -> anyhow::Error {
    match error.downcast_ref::<AtlassianError>() {
        Some(AtlassianError::ApiRequestFailed { status: 409, .. }) => error
            .context("Nothing was changed: another workflow configuration update is still running"),
        _ => error,
    }
}

/// Says why Jira may refuse to delete a scheme it lists no project for.
fn explain_active(error: anyhow::Error) -> anyhow::Error {
    match error.downcast_ref::<AtlassianError>() {
        Some(AtlassianError::ApiRequestFailed { status: 400, body })
            if body.contains("active workflow scheme") =>
        {
            error.context(
                "Nothing was deleted: a project still holds the scheme. A project in the trash \
                 does, although Jira does not list it among the scheme's projects",
            )
        }
        _ => error,
    }
}

/// The ID of the task a redirect's `Location` names.
fn task_of(location: &str) -> Option<String> {
    let path = location.split(['?', '#']).next()?;
    let (_, id) = path.trim_end_matches('/').rsplit_once("/task/")?;
    (!id.is_empty() && !id.contains('/')).then(|| id.to_string())
}

impl AtlassianClient {
    fn require_scheme_writes(&self) -> Result<()> {
        self.require_jira_cloud("Writing a Jira workflow scheme", ServerDcGap::CloudOnly)
    }

    async fn scheme_issue_types(&self) -> Result<IssueTypes> {
        let types: Vec<SiteIssueType> = self
            .workflow_get(
                "/rest/api/3/issuetype",
                "Failed to parse Jira issue types response",
            )
            .await?;
        Ok(IssueTypes(
            types
                .into_iter()
                .filter(|t| {
                    t.scope.as_ref().and_then(|s| s.scope_type.as_deref()) != Some(PROJECT_SCOPE)
                })
                .collect(),
        ))
    }

    /// The workflow `wanted` names (ID or name), which a company-managed
    /// scheme can use.
    async fn scheme_workflow(&self, wanted: &str) -> Result<SchemeWorkflow> {
        let export = self
            .export_jira_workflow(&WorkflowSelector::NameOrId(wanted.to_string()))
            .await?;
        let workflow = &export["workflows"][0];
        let id = workflow["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .context("Jira returned a workflow without an ID")?;
        let name = workflow["name"].as_str().unwrap_or(wanted);
        if workflow["scope"]["type"] == PROJECT_SCOPE {
            bail!(
                "Workflow \"{}\" belongs to a team-managed project, so a workflow scheme cannot \
                 use it",
                terminal::line(name)
            );
        }
        Ok(SchemeWorkflow {
            id: id.to_string(),
            name: name.to_string(),
        })
    }

    /// Each issue type of `mappings` and its workflow, both found. An issue
    /// type given twice is refused.
    async fn resolve_scheme_mappings(
        &self,
        mappings: &[SchemeMappingArg],
        types: &IssueTypes,
    ) -> Result<BTreeMap<String, SchemeWorkflow>> {
        let mut wanted = Vec::new();
        let mut seen = BTreeSet::new();
        for mapping in mappings {
            let issue_type = types.resolve(&mapping.issue_type)?;
            if !seen.insert(issue_type.id.clone()) {
                bail!(
                    "Issue type \"{}\" is mapped twice",
                    terminal::line(&issue_type.name)
                );
            }
            wanted.push((issue_type.id.clone(), mapping.workflow.as_str()));
        }
        let mut found: BTreeMap<&str, SchemeWorkflow> = BTreeMap::new();
        let mut resolved = BTreeMap::new();
        for (issue_type, raw) in wanted {
            let workflow = if let Some(workflow) = found.get(raw) {
                workflow.clone()
            } else {
                let workflow = self.scheme_workflow(raw).await?;
                found.insert(raw, workflow.clone());
                workflow
            };
            resolved.insert(issue_type, workflow);
        }
        Ok(resolved)
    }

    /// Plans the create of `scheme`.
    pub(crate) async fn plan_workflow_scheme_create(
        &self,
        scheme: &NewWorkflowScheme,
    ) -> Result<SchemeCreatePlan> {
        self.require_scheme_writes()?;
        let name = scheme.name.trim();
        if name.is_empty() {
            bail!("The new workflow scheme's name is blank, so nothing was created");
        }
        let default_workflow = match &scheme.default_workflow {
            Some(wanted) => Some(self.scheme_workflow(wanted).await?),
            None => None,
        };
        let mappings = if scheme.mappings.is_empty() {
            Vec::new()
        } else {
            let types = self.scheme_issue_types().await?;
            self.resolve_scheme_mappings(&scheme.mappings, &types)
                .await?
                .into_iter()
                .map(|(issue_type_id, workflow)| SchemeTypeWorkflow {
                    issue_type: types.name_of(&issue_type_id),
                    issue_type_id,
                    workflow,
                })
                .collect()
        };

        let mut body = json!({ "name": name });
        if let Some(description) = &scheme.description {
            body["description"] = description.as_str().into();
        }
        // This request names workflows, where an update gives their IDs.
        if let Some(workflow) = &default_workflow {
            body["defaultWorkflow"] = workflow.name.as_str().into();
        }
        if !mappings.is_empty() {
            body["issueTypeMappings"] = Value::Object(
                mappings
                    .iter()
                    .map(|m| (m.issue_type_id.clone(), m.workflow.name.as_str().into()))
                    .collect(),
            );
        }
        Ok(SchemeCreatePlan {
            name: name.to_string(),
            default_workflow,
            mappings,
            body,
        })
    }

    /// Sends the create, returning the new scheme's ID.
    pub(crate) async fn send_workflow_scheme_create(&self, plan: &SchemeCreatePlan) -> Result<u64> {
        #[derive(Deserialize)]
        struct Created {
            #[serde(default, deserialize_with = "string_or_number")]
            id: Option<String>,
        }
        let create = Create::new(
            format!(
                "The workflow scheme \"{}\" may have been created",
                terminal::line(&plan.name)
            ),
            "for it with `jira workflow-scheme list` before creating it again",
        );
        let url = format!("{}{CREATE_PATH}", self.instance_url());
        let response = self.post_create(&url, &plan.body, &create).await?;
        let response = Self::ensure_created(response, &create).await?;
        let created: Created = Self::parse_created(
            response,
            "Failed to parse Jira workflow scheme response",
            &create,
        )
        .await?;
        created
            .id
            .and_then(|id| id.parse().ok())
            .ok_or_else(|| create.response_unread(anyhow!("Jira gave no scheme ID")))
    }

    /// Scheme `id`, refused when it is a team-managed project's own.
    async fn writable_scheme(&self, id: u64) -> Result<JiraWorkflowScheme> {
        self.require_scheme_writes()?;
        let scheme = self.get_jira_workflow_scheme(id).await?;
        if scheme.scope_type.as_deref() == Some(PROJECT_SCOPE) {
            bail!(
                "Workflow scheme {id} is a team-managed project's own; its workflows are set in \
                 the project"
            );
        }
        Ok(scheme)
    }

    /// The projects that use workflow scheme `id`.
    async fn workflow_scheme_projects(&self, id: u64) -> Result<Vec<WorkflowProject>> {
        let ids = self
            .usage_ids(
                &format!("/rest/api/3/workflowscheme/{id}/projectUsages"),
                "projects",
            )
            .await?;
        self.name_projects(ids).await
    }

    /// The statuses that need a new one for scheme `id` to take the
    /// configuration `new`. It writes nothing.
    async fn required_mappings(
        &self,
        id: u64,
        new: &Configuration,
    ) -> Result<RequiredMappingsWire> {
        let url = format!("{}{UPDATE_PATH}/mappings", self.instance_url());
        let body = json!({
            "id": id.to_string(),
            "defaultWorkflowId": new.default.id,
            "workflowsForIssueTypes": new.wire(),
        });
        let response = self.post_json(&url, &body).await?;
        Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse Jira's required status mappings",
        )
        .await
    }

    /// Plans the update of workflow scheme `id` with `change`.
    pub(crate) async fn plan_workflow_scheme_update(
        &self,
        id: u64,
        change: &WorkflowSchemeChange,
    ) -> Result<SchemeUpdatePlan> {
        if change.is_empty() {
            bail!("Nothing to change was given");
        }
        if change.name.as_ref().is_some_and(|n| n.trim().is_empty()) {
            bail!("A workflow scheme's name must not be blank");
        }
        let scheme = self.writable_scheme(id).await?;
        let version = scheme
            .version_id
            .as_ref()
            .zip(scheme.version_number)
            .context("Jira returned the scheme without a version, which an update needs")?;
        let read = |name: &str, id: Option<&String>| -> Result<SchemeWorkflow> {
            Ok(SchemeWorkflow {
                id: id
                    .cloned()
                    .context("Jira returned a workflow of the scheme without an ID")?,
                name: name.to_string(),
            })
        };
        let default = scheme
            .default_workflow
            .as_ref()
            .context("Jira returned the scheme without a default workflow")?;
        let old = Configuration {
            default: read(&default.name, default.id.as_ref())?,
            mappings: scheme
                .mappings
                .iter()
                .map(|m| {
                    Ok((
                        m.issue_type_id.clone(),
                        read(&m.workflow.name, m.workflow.id.as_ref())?,
                    ))
                })
                .collect::<Result<_>>()?,
        };

        // Only a change of which workflow issues follow names issue types.
        let types = if change.map.is_empty()
            && change.unmap.is_empty()
            && change.moves.is_empty()
            && change.default_workflow.is_none()
        {
            IssueTypes(Vec::new())
        } else {
            self.scheme_issue_types().await?
        };

        let mut new = Configuration {
            default: old.default.clone(),
            mappings: old.mappings.clone(),
        };
        if let Some(wanted) = &change.default_workflow {
            new.default = self.scheme_workflow(wanted).await?;
        }
        let mapped = self.resolve_scheme_mappings(&change.map, &types).await?;
        for wanted in &change.unmap {
            let wanted = wanted.trim();
            // A mapped type the site no longer lists is still named by its ID.
            let issue_type = if old.mappings.contains_key(wanted) {
                wanted.to_string()
            } else {
                types.resolve(wanted)?.id.clone()
            };
            if mapped.contains_key(&issue_type) {
                bail!(
                    "Issue type \"{}\" is both mapped and unmapped",
                    terminal::line(&types.name_of(&issue_type))
                );
            }
            new.mappings.remove(&issue_type);
        }
        new.mappings.extend(mapped);

        let name = change
            .name
            .as_deref()
            .map_or(scheme.name.as_str(), str::trim);
        let old_description = scheme.description.as_deref().unwrap_or_default();
        let description = change.description.as_deref().unwrap_or(old_description);

        let mut changes = Vec::new();
        if name != scheme.name {
            changes.push(format!(
                "Name: \"{}\" to \"{}\"",
                terminal::line(&scheme.name),
                terminal::line(name)
            ));
        }
        if description != old_description {
            changes.push(if description.is_empty() {
                format!(
                    "Description \"{}\" is cleared",
                    terminal::line(old_description)
                )
            } else {
                format!("Description: \"{}\"", terminal::line(description))
            });
        }
        let default_changed = new.default.id != old.default.id;
        if default_changed {
            changes.push(format!(
                "Default workflow: {} to {}",
                old.default.quoted(),
                new.default.quoted()
            ));
        }
        let touched: BTreeSet<&String> = old.mappings.keys().chain(new.mappings.keys()).collect();
        let mut mappings_changed = false;
        for issue_type in touched {
            let before = old.mappings.get(issue_type);
            let after = new.mappings.get(issue_type);
            if before.map(|w| &w.id) == after.map(|w| &w.id) {
                continue;
            }
            mappings_changed = true;
            let type_name = scheme
                .mappings
                .iter()
                .find(|m| &m.issue_type_id == issue_type)
                .and_then(|m| m.issue_type.clone())
                .unwrap_or_else(|| types.name_of(issue_type));
            let type_name = terminal::line(&type_name);
            changes.push(match (before, after) {
                (Some(before), Some(after)) => {
                    format!("{type_name}: {} to {}", before.quoted(), after.quoted())
                }
                (None, Some(after)) => {
                    format!("{type_name}: the default workflow to {}", after.quoted())
                }
                (before, _) => format!(
                    "{type_name}: {} to the default workflow {}",
                    before.map(SchemeWorkflow::quoted).unwrap_or_default(),
                    new.default.quoted()
                ),
            });
        }

        let mut moves = Vec::new();
        for arg in &change.moves {
            let issue_type_id = arg
                .issue_type
                .as_ref()
                .map(|wanted| types.resolve(wanted).map(|t| t.id.clone()))
                .transpose()?;
            moves.push(Move {
                arg,
                issue_type_id,
                used: false,
            });
        }
        let projects = self.workflow_scheme_projects(id).await?;
        let planned = if default_changed || mappings_changed {
            let required = self.required_mappings(id, &new).await?;
            if projects.is_empty() {
                plan_unused_moves(&required, &moves, &types)
            } else {
                plan_moves(&required, moves, &new, &types)
            }
        } else {
            let mut planned = PlannedMoves::default();
            if !moves.is_empty() {
                planned.problems.push(
                    "The status moves move nothing: no issue type's workflow changes".to_string(),
                );
            }
            planned
        };

        let mut body = json!({
            "id": id.to_string(),
            "name": name,
            "description": description,
            "version": {"id": version.0, "versionNumber": version.1},
            "defaultWorkflowId": new.default.id,
            "workflowsForIssueTypes": new.wire(),
        });
        if !planned.by_issue_type.is_empty() {
            body["statusMappingsByIssueTypeOverride"] = planned.by_issue_type.into();
        }
        if !planned.by_workflow.is_empty() {
            body["statusMappingsByWorkflows"] = planned.by_workflow.into();
        }
        Ok(SchemeUpdatePlan {
            id,
            name: scheme.name,
            changes,
            moves: planned.shown,
            projects,
            body,
            problems: planned.problems,
        })
    }

    /// Sends the update. A task Jira starts is not waited for.
    pub(crate) async fn send_workflow_scheme_update(
        &self,
        plan: &SchemeUpdatePlan,
    ) -> Result<SentSchemeUpdate> {
        let create = Create::new(
            format!("The {} may have been updated", plan.named()),
            "it with `jira workflow-scheme show` before updating it again",
        );
        let url = format!("{}{UPDATE_PATH}", self.instance_url());
        let response = self
            .post_json_unfollowed(&url, &plan.body)
            .await
            .map_err(|error| create.send_failed(error))?;
        if response.status() == StatusCode::SEE_OTHER {
            let task_id = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .and_then(task_of)
                .ok_or_else(|| {
                    create.response_unread(anyhow!(
                        "Jira started a task to move issues, but did not say which"
                    ))
                })?;
            return Ok(SentSchemeUpdate {
                task_id: Some(task_id),
            });
        }
        Self::ensure_created(response, &create)
            .await
            .map_err(explain_conflict)?;
        Ok(SentSchemeUpdate { task_id: None })
    }

    /// Reads a scheme update's task until it has finished; see
    /// [`Self::wait_for_workflow_task`].
    pub(crate) async fn wait_for_workflow_scheme_task(
        &self,
        task_id: &str,
        interval: Duration,
        timeout: Duration,
    ) -> Result<SchemeTask> {
        self.wait_for_jira_task(task_id, interval, timeout).await
    }

    /// Plans the delete of workflow scheme `id`.
    ///
    /// # Errors
    ///
    /// For a scheme a project uses, naming the projects.
    pub(crate) async fn plan_workflow_scheme_delete(&self, id: u64) -> Result<SchemeDeletePlan> {
        let scheme = self.writable_scheme(id).await?;
        let plan = SchemeDeletePlan {
            id,
            name: scheme.name,
            version: scheme.version_id,
            path: format!("{CREATE_PATH}/{id}"),
        };
        let projects = self.workflow_scheme_projects(id).await?;
        if !projects.is_empty() {
            bail!(
                "Only a workflow scheme no project uses can be deleted, and the {} is used by {}",
                plan.named(),
                named_projects(&projects)
            );
        }
        Ok(plan)
    }

    /// Sends the delete.
    pub(crate) async fn send_workflow_scheme_delete(&self, plan: &SchemeDeletePlan) -> Result<()> {
        let url = format!("{}{}", self.instance_url(), plan.path);
        let response = self.delete(&url).await?;
        Self::ensure_success(response)
            .await
            .map_err(explain_active)?;
        Ok(())
    }

    /// Plans assigning workflow scheme `scheme_id` to `project` (key or ID).
    ///
    /// # Errors
    ///
    /// For a team-managed project, and for a project that has an issue.
    pub(crate) async fn plan_workflow_scheme_assign(
        &self,
        project: &str,
        scheme_id: u64,
    ) -> Result<SchemeAssignPlan> {
        #[derive(Deserialize)]
        struct Associations {
            values: Vec<Association>,
        }
        #[derive(Deserialize)]
        struct Association {
            #[serde(rename = "workflowScheme")]
            scheme: Current,
        }
        #[derive(Deserialize)]
        struct Current {
            #[serde(default, deserialize_with = "string_or_number")]
            id: Option<String>,
            #[serde(default)]
            name: Option<String>,
        }

        self.require_scheme_writes()?;
        let project = project.trim();
        if project.is_empty() {
            bail!("Project key or ID must not be empty.");
        }
        let project = self.get_project(project).await?;
        let key = terminal::line(&project.key);
        if project.style.as_deref() == Some(TEAM_MANAGED) {
            bail!(
                "{key} is a team-managed project, which takes no workflow scheme: its workflows \
                 are set in the project itself"
            );
        }
        let scheme = self.writable_scheme(scheme_id).await?;
        let associations: Associations = self
            .workflow_get(
                &format!(
                    "{ASSIGN_PATH}?projectId={}",
                    path_segment("project ID", &project.id)?
                ),
                "Failed to parse Jira workflow scheme response",
            )
            .await?;
        let current = associations.values.into_iter().next().map(|a| a.scheme);
        let wanted = scheme_id.to_string();
        let unchanged = current
            .as_ref()
            .is_some_and(|c| c.id.as_deref() == Some(wanted.as_str()));
        if !unchanged {
            // Jira refuses this too; finding out first saves asking about a
            // write that cannot happen.
            let jql = format!("project = \"{}\"", project.key);
            let found = self
                .search_issues(&jql, 1, &[])
                .await
                .context("Could not check that the project has no issues")?;
            if !found.issues.is_empty() {
                bail!(
                    "Nothing was assigned: {key} has issues, and Jira assigns a workflow scheme \
                     only to a project without any. jiraiya does not move a project that has \
                     issues to another scheme; change it in the project's settings in Jira, which \
                     asks where each status's issues go"
                );
            }
        }
        let current = current.map(|c| match (c.name, c.id) {
            (Some(name), Some(id)) => format!(
                "workflow scheme \"{}\" (ID {})",
                terminal::line(&name),
                terminal::line(&id)
            ),
            (name, _) => format!(
                "Jira's {}",
                terminal::line(name.as_deref().unwrap_or("Default Workflow Scheme"))
            ),
        });
        let mut workflows = Vec::new();
        if let Some(default) = &scheme.default_workflow {
            workflows.push(format!(
                "Default workflow: \"{}\"",
                terminal::line(&default.name)
            ));
        }
        workflows.extend(scheme.mappings.iter().map(|m| {
            format!(
                "{}: \"{}\"",
                terminal::line(m.issue_type.as_deref().unwrap_or(&m.issue_type_id)),
                terminal::line(&m.workflow.name)
            )
        }));
        Ok(SchemeAssignPlan {
            body: json!({"projectId": project.id, "workflowSchemeId": wanted}),
            project: WorkflowProject {
                id: project.id,
                key: Some(project.key),
                name: Some(project.name),
            },
            scheme_id,
            scheme_name: scheme.name,
            workflows,
            current,
            unchanged,
        })
    }

    /// Sends the assignment.
    pub(crate) async fn send_workflow_scheme_assign(&self, plan: &SchemeAssignPlan) -> Result<()> {
        let url = format!("{}{ASSIGN_PATH}", self.instance_url());
        let response = self.put_json(&url, &plan.body).await?;
        Self::ensure_success(response).await?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "jira_workflow_scheme_write_tests.rs"]
pub(crate) mod tests;
