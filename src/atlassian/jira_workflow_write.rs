//! Writing JIRA Cloud workflows (rust-works/jiraiya#956):
//! - `POST /rest/api/3/workflows/copy`
//! - `POST /rest/api/3/workflows/create` and `…/create/validation`
//! - `POST /rest/api/3/workflows/update` and `…/update/validation`
//! - `DELETE /rest/api/3/workflow/{entityId}` (an unused workflow)
//!
//! A create and an update take the document a workflow export writes (see
//! [`super::jira_workflow_screen`]): the `statuses` and `workflows` of
//! `POST /rest/api/3/workflows`. What Jira Cloud does with it, as tried on a
//! live site, decides most of what is checked here:
//!
//! - It refuses the fields it sets itself (`id`, `version`, `isEditable`) in a
//!   create, so they are left out.
//! - It ignores, without a word, a field it does not know in a status, a
//!   transition or a workflow's status, so that a misspelled `validators`
//!   removes every validator. A field jiraiya does not know is therefore
//!   refused, not sent, and so is a value of the wrong shape, which would
//!   otherwise read as nothing. It ignores a status's `deprecated` too.
//! - A create, and an update, give each status the file names by ID the name,
//!   category and description the file has, for every workflow that uses it,
//!   and clear a description that is left out. So an existing status is sent
//!   only as the site has it.
//! - An update ignores a new `name`, and clears a `description` left out.
//!
//! Server and Data Center are not supported; every method refuses a personal
//! access token before sending anything.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::error::AtlassianError;
use crate::atlassian::interrupt::{self, Cancelled};
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_workflow_screen::WorkflowSelector;
use crate::atlassian::request_url::{path_segment, query_value};
use crate::atlassian::unconfirmed_create::Create;
use crate::utils::terminal;

mod screens;
pub(crate) use screens::{CopiedScreen, RepointedTransition};

/// How often an update's task is read while it is waited for.
pub const TASK_INTERVAL: Duration = Duration::from_secs(2);

/// How long an update's task is waited for, unless the caller says otherwise.
pub const TASK_TIMEOUT: Duration = Duration::from_secs(600);

/// The most statuses `GET /rest/api/3/statuses` takes at once.
const STATUS_BATCH: usize = 50;

/// The most projects asked of `GET /rest/api/3/project/search` at once.
const PROJECT_BATCH: usize = 50;

/// The most entries asked of one page of a workflow's usages.
const USAGE_PAGE_SIZE: u32 = 200;

/// What a value of a definition must be. `null` says a field is left out.
///
/// A value of another shape is refused: read as nothing, it would leave a
/// transition without the rule or restriction it was meant to have.
enum Shape {
    Text,
    Number,
    Bool,
    /// Text by name, as rule parameters and properties are.
    TextMap,
    List(&'static Self),
    /// An object with these fields and no other.
    Object(&'static [(&'static str, &'static Self)]),
}

static TEXT: Shape = Shape::Text;
static NUMBER: Shape = Shape::Number;
static BOOL: Shape = Shape::Bool;
static TEXT_MAP: Shape = Shape::TextMap;
static TEXTS: Shape = Shape::List(&TEXT);

static PROJECT: Shape = Shape::Object(&[("id", &TEXT)]);
static SCOPE: Shape = Shape::Object(&[("type", &TEXT), ("project", &PROJECT)]);
static VERSION: Shape = Shape::Object(&[("id", &TEXT), ("versionNumber", &NUMBER)]);
static LAYOUT: Shape = Shape::Object(&[("x", &NUMBER), ("y", &NUMBER)]);

static STATUS: Shape = Shape::Object(&[
    ("id", &TEXT),
    ("name", &TEXT),
    ("statusCategory", &TEXT),
    ("statusReference", &TEXT),
    ("description", &TEXT),
    // Read, not sent.
    ("scope", &SCOPE),
]);
static STATUSES: Shape = Shape::List(&STATUS);

static APPROVAL: Shape = Shape::Object(&[
    ("active", &TEXT),
    ("conditionType", &TEXT),
    ("conditionValue", &TEXT),
    ("exclude", &TEXTS),
    ("fieldId", &TEXT),
    ("prePopulatedFieldId", &TEXT),
    ("transitionApproved", &TEXT),
    ("transitionRejected", &TEXT),
]);
static WORKFLOW_STATUS: Shape = Shape::Object(&[
    ("statusReference", &TEXT),
    ("layout", &LAYOUT),
    ("properties", &TEXT_MAP),
    ("approvalConfiguration", &APPROVAL),
    ("deprecated", &BOOL),
]);
static WORKFLOW_STATUSES: Shape = Shape::List(&WORKFLOW_STATUS);

static RULE: Shape = Shape::Object(&[("id", &TEXT), ("ruleKey", &TEXT), ("parameters", &TEXT_MAP)]);
static RULES: Shape = Shape::List(&RULE);
static CONDITION_GROUP: Shape = Shape::Object(&[
    ("operation", &TEXT),
    ("conditions", &RULES),
    ("conditionGroups", &CONDITION_GROUPS),
]);
static CONDITION_GROUPS: Shape = Shape::List(&CONDITION_GROUP);

static LINK: Shape = Shape::Object(&[
    ("fromStatusReference", &TEXT),
    ("fromPort", &NUMBER),
    ("toPort", &NUMBER),
]);
static LINKS: Shape = Shape::List(&LINK);

static TRANSITION: Shape = Shape::Object(&[
    ("id", &TEXT),
    ("name", &TEXT),
    ("description", &TEXT),
    ("type", &TEXT),
    ("toStatusReference", &TEXT),
    ("links", &LINKS),
    ("properties", &TEXT_MAP),
    ("customIssueEventId", &TEXT),
    ("transitionScreen", &RULE),
    ("conditions", &CONDITION_GROUP),
    ("validators", &RULES),
    ("actions", &RULES),
    ("triggers", &RULES),
]);
static TRANSITIONS: Shape = Shape::List(&TRANSITION);

static MIGRATION: Shape =
    Shape::Object(&[("oldStatusReference", &TEXT), ("newStatusReference", &TEXT)]);
static MIGRATIONS: Shape = Shape::List(&MIGRATION);
static MAPPING: Shape = Shape::Object(&[
    ("projectId", &TEXT),
    ("issueTypeId", &TEXT),
    ("statusMigrations", &MIGRATIONS),
]);
static MAPPINGS: Shape = Shape::List(&MAPPING);

/// A workflow: what a read returns, and the three fields an update takes
/// besides.
static WORKFLOW: Shape = Shape::Object(&[
    ("id", &TEXT),
    ("name", &TEXT),
    ("description", &TEXT),
    ("scope", &SCOPE),
    ("version", &VERSION),
    ("isEditable", &BOOL),
    ("created", &TEXT),
    ("updated", &TEXT),
    ("taskId", &TEXT),
    ("startPointLayout", &LAYOUT),
    ("loopedTransitionContainerLayout", &LAYOUT),
    ("statuses", &WORKFLOW_STATUSES),
    ("transitions", &TRANSITIONS),
    ("changeSummary", &TEXT),
    ("statusMappings", &MAPPINGS),
    ("defaultStatusMappings", &MIGRATIONS),
]);
static WORKFLOWS: Shape = Shape::List(&WORKFLOW);

static DOCUMENT: Shape = Shape::Object(&[("statuses", &STATUSES), ("workflows", &WORKFLOWS)]);

/// The status definition fields that are sent.
const STATUS_SENT: &[&str] = &[
    "id",
    "name",
    "statusCategory",
    "statusReference",
    "description",
];

/// The workflow fields a create sends as they are.
const CREATE_SENT: &[&str] = &[
    "description",
    "startPointLayout",
    "loopedTransitionContainerLayout",
    "statuses",
    "transitions",
];

/// The workflow fields only an update takes.
const UPDATE_ONLY: &[&str] = &["changeSummary", "statusMappings", "defaultStatusMappings"];

/// A workflow as a file gives it: the document an export writes, with one
/// workflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowDefinition {
    /// The workflow.
    workflow: Map<String, Value>,
    /// The definitions of the statuses it refers to.
    statuses: Vec<Map<String, Value>>,
}

/// Fails unless `value`, which `at` names, has the shape `shape`.
fn check_shape(value: &Value, shape: &Shape, at: &str) -> Result<()> {
    if value.is_null() {
        return Ok(());
    }
    let shown = if at.is_empty() {
        "The definition".to_string()
    } else {
        format!("`{at}`")
    };
    let wrong = |expected: &str| {
        anyhow!(
            "{shown} is not {expected}. Jira would read it as something else or not at all, so \
             nothing was sent"
        )
    };
    match shape {
        Shape::Text if value.is_string() => {}
        Shape::Text => return Err(wrong("text")),
        Shape::Number if value.is_number() => {}
        Shape::Number => return Err(wrong("a number")),
        Shape::Bool if value.is_boolean() => {}
        Shape::Bool => return Err(wrong("true or false")),
        Shape::TextMap => {
            let map = value.as_object().ok_or_else(|| wrong("an object"))?;
            for (name, value) in map {
                check_shape(value, &TEXT, &format!("{at}.{name}"))?;
            }
        }
        Shape::List(item) => {
            let items = value.as_array().ok_or_else(|| wrong("a list"))?;
            for (index, value) in items.iter().enumerate() {
                let label = value["name"]
                    .as_str()
                    .map_or_else(|| index.to_string(), |name| format!("{name:?}"));
                let at = format!("{at}[{label}]");
                if value.is_null() {
                    bail!("`{at}` is null, which a list does not take");
                }
                check_shape(value, item, &at)?;
            }
        }
        Shape::Object(fields) => {
            let object = value.as_object().ok_or_else(|| wrong("an object"))?;
            let unknown: Vec<&str> = object
                .keys()
                .map(String::as_str)
                .filter(|key| fields.iter().all(|(field, _)| field != key))
                .collect();
            if !unknown.is_empty() {
                bail!(
                    "{shown} has {} jiraiya does not know: {}. Jira ignores some unknown fields \
                     without a word, which would drop what they were meant to say, so nothing was \
                     sent",
                    if unknown.len() == 1 {
                        "a field"
                    } else {
                        "fields"
                    },
                    unknown.join(", ")
                );
            }
            for (field, shape) in *fields {
                if let Some(value) = object.get(*field) {
                    let at = if at.is_empty() {
                        (*field).to_string()
                    } else {
                        format!("{at}.{field}")
                    };
                    check_shape(value, shape, &at)?;
                }
            }
        }
    }
    Ok(())
}

/// The objects of the array `key` of `object`, which `at` names.
fn objects<'a>(
    object: &'a Map<String, Value>,
    key: &str,
    at: &str,
) -> Result<Vec<&'a Map<String, Value>>> {
    let items = object
        .get(key)
        .and_then(Value::as_array)
        .with_context(|| format!("{at} has no `{key}` list"))?;
    items
        .iter()
        .map(|item| {
            item.as_object()
                .with_context(|| format!("`{key}` of {at} holds something that is not an object"))
        })
        .collect()
}

/// The text of `object[key]`, or `""`.
fn text<'a>(object: &'a Map<String, Value>, key: &str) -> &'a str {
    object.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// The members of `object` among `keys`.
fn pick(object: &Map<String, Value>, keys: &[&str]) -> Map<String, Value> {
    object
        .iter()
        .filter(|(key, _)| keys.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// Whether a condition group holds no rule and no operation, which Jira would
/// refuse for the missing operation although it says nothing. The group's shape
/// has been checked, so that nothing else is taken for one.
fn says_nothing(group: &Value) -> bool {
    group.is_null()
        || (group["operation"].is_null()
            && group["conditions"].as_array().is_none_or(Vec::is_empty)
            && group["conditionGroups"]
                .as_array()
                .is_none_or(Vec::is_empty))
}

impl WorkflowDefinition {
    /// Reads the JSON of a workflow export.
    ///
    /// # Errors
    ///
    /// For text that is not such a document, holds other than one workflow,
    /// has a field jiraiya does not know or a value of the wrong shape, or
    /// gives two transitions one ID or none.
    pub fn parse(json: &str) -> Result<Self> {
        let document: Value = serde_json::from_str(json.trim_start_matches('\u{feff}'))
            .context("The workflow definition is not JSON")?;
        Self::from_value(&document)
    }

    fn from_value(document: &Value) -> Result<Self> {
        let object = document
            .as_object()
            .context("The workflow definition is not a JSON object")?;
        check_shape(document, &DOCUMENT, "")?;
        let document = object;
        let workflows = objects(document, "workflows", "the definition")?;
        let [workflow] = workflows.as_slice() else {
            bail!(
                "The definition must hold one workflow, as `jira workflow export` writes it; it \
                 holds {}",
                workflows.len()
            );
        };
        if let Some(kind) = workflow
            .get("scope")
            .and_then(|scope| scope["type"].as_str())
        {
            // Any other value would be sent as a global workflow.
            if !matches!(kind, "GLOBAL" | "PROJECT") {
                bail!("The workflow's `scope.type` is {kind:?}, not \"GLOBAL\" or \"PROJECT\"");
            }
        }

        let statuses = objects(document, "statuses", "the definition")?;
        for status in &statuses {
            if text(status, "name").is_empty() || text(status, "statusReference").is_empty() {
                bail!("Every status of the definition needs a `name` and a `statusReference`");
            }
        }
        objects(workflow, "statuses", "the workflow")?;
        let mut ids = HashSet::new();
        for transition in objects(workflow, "transitions", "the workflow")? {
            let name = text(transition, "name");
            let id = text(transition, "id");
            if id.is_empty() {
                bail!("Transition {name:?} has no `id`; give it one no other transition has");
            }
            if !ids.insert(id) {
                bail!("Two transitions have the ID {id}");
            }
        }

        let mut workflow = (*workflow).clone();
        if let Some(Value::Array(transitions)) = workflow.get_mut("transitions") {
            for transition in transitions {
                if let Some(transition) = transition.as_object_mut() {
                    if transition.get("conditions").is_some_and(says_nothing) {
                        transition.remove("conditions");
                    }
                }
            }
        }
        Ok(Self {
            workflow,
            statuses: statuses.into_iter().cloned().collect(),
        })
    }

    /// The workflow's name.
    pub fn name(&self) -> &str {
        text(&self.workflow, "name")
    }

    /// The workflow's ID, which an export has.
    fn id(&self) -> Result<&str> {
        Some(text(&self.workflow, "id"))
            .filter(|id| !id.is_empty())
            .context(
                "The workflow has no `id`, so there is nothing to update. Export the workflow and \
                 edit the export, or create a new one with `jira workflow create`",
            )
    }

    /// The version the definition was exported at.
    fn version(&self) -> Result<WorkflowVersion> {
        self.workflow
            .get("version")
            .and_then(|version| WorkflowVersion::deserialize(version).ok())
            .context(
                "The workflow has no `version` with an `id` and a `versionNumber`, which an update \
                 needs. Export the workflow and edit the export",
            )
    }

    /// The status definitions, as they are sent.
    fn sent_statuses(&self) -> Vec<Value> {
        self.statuses
            .iter()
            .map(|status| Value::Object(pick(status, STATUS_SENT)))
            .collect()
    }

    /// The body of the create, of a workflow named `name`.
    fn create_body(&self, name: &str) -> Result<Value> {
        for key in UPDATE_ONLY {
            if self
                .workflow
                .get(*key)
                .is_some_and(|value| !value.is_null())
            {
                bail!("`{key}` is only for an update; remove it to create a workflow");
            }
        }
        let scope = match self.workflow.get("scope") {
            Some(scope) if scope["type"] == "PROJECT" => scope.clone(),
            _ => json!({"type": "GLOBAL"}),
        };
        let mut workflow = pick(&self.workflow, CREATE_SENT);
        workflow.insert("name".to_string(), name.into());
        Ok(json!({
            "scope": scope,
            "statuses": self.sent_statuses(),
            "workflows": [workflow],
        }))
    }

    /// The body of the update.
    fn update_body(&self) -> Result<Value> {
        let mut workflow = pick(&self.workflow, CREATE_SENT);
        workflow.extend(pick(&self.workflow, UPDATE_ONLY));
        workflow.insert("id".to_string(), self.id()?.into());
        let version = self.version()?;
        workflow.insert(
            "version".to_string(),
            json!({"id": version.id, "versionNumber": version.number}),
        );
        Ok(json!({
            "statuses": self.sent_statuses(),
            "workflows": [workflow],
        }))
    }
}

/// The version of a workflow.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct WorkflowVersion {
    /// Version ID.
    pub id: String,
    /// Version number.
    #[serde(rename = "versionNumber")]
    pub number: i64,
}

/// Which write a definition is validated for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowWrite {
    /// A new workflow.
    Create,
    /// Replacing the workflow the definition was exported from.
    Update,
}

impl WorkflowWrite {
    /// The path the write is sent to.
    pub const fn path(self) -> &'static str {
        match self {
            Self::Create => "/rest/api/3/workflows/create",
            Self::Update => "/rest/api/3/workflows/update",
        }
    }
}

/// One error or warning Jira gives for a workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkflowIssue {
    /// `ERROR` or `WARNING`.
    pub level: String,
    /// Jira's code for it.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub code: String,
    /// What Jira says.
    pub message: String,
    /// The transition, rule or status it is about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub element: Option<String>,
}

impl WorkflowIssue {
    /// Whether it stops the write.
    pub fn is_error(&self) -> bool {
        !self.level.eq_ignore_ascii_case("WARNING")
    }

    /// The issue on one line, without its level.
    pub fn describe(&self) -> String {
        let mut line = self.message.clone();
        if !self.code.is_empty() {
            line = format!("{}: {line}", self.code);
        }
        if let Some(element) = &self.element {
            line = format!("{line} ({element})");
        }
        terminal::line(&line)
    }
}

/// The wire shape of a `…/validation` answer.
#[derive(Deserialize)]
struct ValidationWire {
    errors: Vec<ValidationErrorWire>,
}

#[derive(Deserialize)]
struct ValidationErrorWire {
    #[serde(default)]
    level: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default, rename = "elementReference")]
    element: Option<BTreeMap<String, Value>>,
}

impl From<ValidationErrorWire> for WorkflowIssue {
    fn from(wire: ValidationErrorWire) -> Self {
        let element = wire.element.map(|element| {
            element
                .into_iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(key, value)| match value {
                    Value::String(value) => format!("{key} {value}"),
                    value => format!("{key} {value}"),
                })
                .collect::<Vec<_>>()
                .join(", ")
        });
        Self {
            level: wire.level.unwrap_or_else(|| "ERROR".to_string()),
            code: wire.code.unwrap_or_default(),
            message: wire.message.unwrap_or_default(),
            element: element.filter(|element| !element.is_empty()),
        }
    }
}

/// A project that uses a workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkflowProject {
    /// Project ID.
    pub id: String,
    /// Project key, when Jira shows the project to the caller.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Project name, likewise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl WorkflowProject {
    /// `KEY (Name)`, or `project ID 1` for one that is not shown.
    pub fn named(&self) -> String {
        match (&self.key, &self.name) {
            (Some(key), Some(name)) => terminal::line(&format!("{key} ({name})")),
            _ => terminal::line(&format!("project ID {}", self.id)),
        }
    }
}

/// The names of `projects`, as a list.
pub fn named_projects(projects: &[WorkflowProject]) -> String {
    projects
        .iter()
        .map(WorkflowProject::named)
        .collect::<Vec<_>>()
        .join(", ")
}

/// A copy of a workflow that may be sent.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WorkflowCopyPlan {
    /// The name of the workflow copied.
    pub source_name: String,
    /// The new workflow's name.
    pub name: String,
    /// The request's body.
    pub body: Value,
    /// The transition screens of the source, which the copy keeps.
    pub shared_screens: Vec<SharedScreen>,
}

impl WorkflowCopyPlan {
    /// The request's path.
    pub const PATH: &'static str = "/rest/api/3/workflows/copy";

    /// What to tell of the screens the copy shares with the source, in the
    /// words of the command line.
    pub fn screens_summary(&self) -> String {
        screens_summary(
            &self.shared_screens,
            "To separate them, copy each screen (jira screen copy), export the copy, change the \
             screen ID in its transitions to the new screen's and run workflow update (see \
             \"Writing workflows\" in the user guide).",
        )
    }

    /// [`Self::screens_summary`] in the words of the MCP tools.
    #[cfg(feature = "mcp")]
    pub fn screens_summary_mcp(&self) -> String {
        screens_summary(
            &self.shared_screens,
            "To separate them, copy each screen with jira_screen_copy, export the copy with \
             jira_workflow_export, change the screen ID in the `transitionScreen` rule of its \
             transitions to the new screen's, and send it with jira_workflow_update.",
        )
    }

    /// One line for each transition that shows a screen the copy shares.
    pub fn screen_lines(&self) -> Vec<String> {
        self.shared_screens.iter().map(SharedScreen::line).collect()
    }
}

/// A transition screen of a workflow that a copy of it keeps, so that the copy
/// and the source show the one screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SharedScreen {
    /// ID of the transition that shows the screen.
    pub transition_id: String,
    /// Name of the transition.
    pub transition_name: String,
    /// ID of the screen.
    pub screen_id: String,
}

impl SharedScreen {
    /// `Transition "Done" (ID 31): screen 10021`.
    pub fn line(&self) -> String {
        format!(
            "Transition \"{}\" (ID {}): screen {}",
            terminal::line(&self.transition_name),
            terminal::line(&self.transition_id),
            terminal::line(&self.screen_id)
        )
    }
}

/// What to tell of `screens`, the transition screens a copy shares with its
/// source, ending with `how` to separate them.
fn screens_summary(screens: &[SharedScreen], how: &str) -> String {
    if screens.is_empty() {
        return "The copy shares no transition screens with the source.".to_string();
    }
    format!(
        "The copy keeps the source's transition screens, so editing one of them changes both \
         workflows. {how}"
    )
}

/// The screens the transitions of `workflow`, as Jira exports it, show.
fn transition_screens(workflow: &Value) -> Vec<SharedScreen> {
    let text = |value: &Value| match value {
        Value::String(text) => text.trim().to_string(),
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    };
    workflow["transitions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|transition| {
            let parameters = &transition["transitionScreen"]["parameters"];
            let screen_id = [&parameters["screenId"], &parameters["screen"]]
                .into_iter()
                .map(text)
                .find(|id| !id.is_empty())?;
            Some(SharedScreen {
                transition_id: text(&transition["id"]),
                transition_name: text(&transition["name"]),
                screen_id,
            })
        })
        .collect()
}

/// A create that may be sent, once nothing is in `problems`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WorkflowCreatePlan {
    /// The new workflow's name.
    pub name: String,
    /// The request's body.
    pub body: Value,
    /// The statuses the create makes on the site, having no ID.
    pub new_statuses: Vec<String>,
    /// Why jiraiya will not send it.
    pub problems: Vec<String>,
}

/// An update that may be sent, once nothing is in `problems`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WorkflowUpdatePlan {
    /// Workflow ID.
    pub id: String,
    /// Workflow name.
    pub name: String,
    /// The version the site has.
    pub version: Option<WorkflowVersion>,
    /// What the update changes; empty when it changes nothing.
    pub changes: Vec<String>,
    /// The projects the change applies to.
    pub projects: Vec<WorkflowProject>,
    /// The request's body.
    pub body: Value,
    /// Why jiraiya will not send it.
    pub problems: Vec<String>,
}

impl WorkflowUpdatePlan {
    /// `workflow "Name" (version 3)`.
    pub fn named(&self) -> String {
        let version = self
            .version
            .as_ref()
            .map(|version| format!(" (version {})", version.number))
            .unwrap_or_default();
        format!("workflow \"{}\"{version}", terminal::line(&self.name))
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

/// A delete of a workflow no project or workflow scheme uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkflowDeletePlan {
    /// Workflow ID.
    pub id: String,
    /// Workflow name.
    pub name: String,
    /// The version the site has.
    version: Option<WorkflowVersion>,
    /// The request's path.
    pub path: String,
}

impl WorkflowDeletePlan {
    /// `workflow "Name"`.
    pub fn named(&self) -> String {
        format!("workflow \"{}\"", terminal::line(&self.name))
    }
}

/// A status Jira made for a create or update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CreatedStatus {
    /// Status ID.
    pub id: String,
    /// Status name.
    pub name: String,
}

/// A workflow Jira created, by a copy or a create.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CreatedWorkflow {
    /// Workflow ID.
    pub id: String,
    /// Workflow name.
    pub name: String,
    /// The statuses made with it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub created_statuses: Vec<CreatedStatus>,
}

/// What an update did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdatedWorkflow {
    /// Workflow ID.
    pub id: String,
    /// The version it now has, when Jira says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_number: Option<i64>,
    /// The task moving issues between statuses, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

/// The state of a task of Jira's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowTask {
    /// Task ID.
    pub id: String,
    /// `ENQUEUED`, `RUNNING`, `COMPLETE`, `FAILED`, `CANCEL_REQUESTED`,
    /// `CANCELLED` or `DEAD`.
    pub status: String,
    /// Percent done.
    #[serde(default)]
    pub progress: i64,
    /// What Jira says of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// What the task reports of its work, when it reports any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
}

impl WorkflowTask {
    /// Whether it will not change again.
    pub fn is_finished(&self) -> bool {
        matches!(
            self.status.as_str(),
            "COMPLETE" | "FAILED" | "CANCELLED" | "DEAD"
        )
    }

    /// Why it did not do all its work, when it finished without doing it: a
    /// task may be `COMPLETE` and still have left issues behind. `changed`
    /// names what Jira took the change of.
    pub fn failure(&self, changed: &str) -> Option<String> {
        if !self.is_finished() {
            return None;
        }
        let what = if self.status == "COMPLETE" {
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
                .message
                .as_deref()
                .map(|message| format!(": {}", terminal::line(message)))
                .unwrap_or_default();
            format!("ended {}{message}", terminal::line(&self.status))
        };
        Some(format!(
            "Task {} {what}. Jira accepted the change to the {changed}, but issues may not have \
             been moved to their new statuses",
            terminal::line(&self.id)
        ))
    }
}

/// One page of a workflow's projects or schemes.
#[derive(Deserialize)]
struct UsagePage {
    values: Vec<UsageId>,
    #[serde(default, rename = "nextPageToken")]
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct UsageId {
    id: String,
}

/// A status as `GET /rest/api/3/statuses` gives it.
#[derive(Deserialize)]
struct SiteStatus {
    id: String,
    name: String,
    #[serde(rename = "statusCategory")]
    category: String,
    #[serde(default)]
    description: Option<String>,
}

/// The wire shape of a page of `GET /rest/api/3/project/search`.
#[derive(Deserialize)]
struct ProjectPage {
    values: Vec<ProjectEntry>,
}

#[derive(Deserialize)]
struct ProjectEntry {
    id: String,
    key: String,
    name: String,
}

/// The answer of a copy, a create or an update.
#[derive(Deserialize)]
struct WrittenWire {
    #[serde(default)]
    workflows: Vec<WrittenWorkflowWire>,
    #[serde(default)]
    statuses: Vec<WrittenStatusWire>,
    #[serde(default, rename = "taskId")]
    task_id: Option<String>,
}

#[derive(Deserialize)]
struct WrittenWorkflowWire {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: Option<WrittenVersionWire>,
    #[serde(default, rename = "taskId")]
    task_id: Option<String>,
}

#[derive(Deserialize)]
struct WrittenVersionWire {
    #[serde(default, rename = "versionNumber")]
    number: Option<i64>,
}

#[derive(Deserialize)]
struct WrittenStatusWire {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
}

/// What a refused write that was the whole command left alone.
const NOTHING_CHANGED: &str = "Nothing was changed";

/// Says why Jira refused a workflow write with `409`, opening with
/// `unchanged`: what the refused write left alone.
fn explain_conflict(error: anyhow::Error, unchanged: &str) -> anyhow::Error {
    match error.downcast_ref::<AtlassianError>() {
        Some(AtlassianError::ApiRequestFailed { status: 409, .. }) => error.context(format!(
            "{unchanged}: the workflow changed since it was read, or another workflow update is \
             still running"
        )),
        _ => error,
    }
}

impl AtlassianClient {
    fn require_workflow_writes(&self) -> Result<()> {
        self.require_jira_cloud("Writing a Jira workflow", ServerDcGap::CloudOnly)
    }

    /// GETs `path`, parsing the answer.
    pub(crate) async fn workflow_get<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        context: &'static str,
    ) -> Result<T> {
        let url = format!("{}{path}", self.instance_url());
        let response = self.get_json(&url).await?;
        Self::parse_json(Self::ensure_success(response).await?, context).await
    }

    /// The statuses of the site among `ids`.
    async fn site_statuses(&self, ids: &[&str]) -> Result<Vec<SiteStatus>> {
        let mut statuses = Vec::new();
        for batch in ids.chunks(STATUS_BATCH) {
            let query = batch
                .iter()
                .map(|id| format!("id={}", query_value(id)))
                .collect::<Vec<_>>()
                .join("&");
            let found: Vec<SiteStatus> = self
                .workflow_get(
                    &format!("/rest/api/3/statuses?{query}"),
                    "Failed to parse Jira statuses response",
                )
                .await?;
            statuses.extend(found);
        }
        Ok(statuses)
    }

    /// Why the statuses of `definition` cannot be sent, and the names of those
    /// a write would make.
    async fn check_statuses(
        &self,
        definition: &WorkflowDefinition,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let ids: BTreeSet<&str> = definition
            .statuses
            .iter()
            .map(|status| text(status, "id"))
            .filter(|id| !id.is_empty())
            .collect();
        let ids: Vec<&str> = ids.into_iter().collect();
        let site = self.site_statuses(&ids).await?;

        let mut problems = Vec::new();
        let mut new = Vec::new();
        for status in &definition.statuses {
            let name = text(status, "name");
            let id = text(status, "id");
            if id.is_empty() {
                new.push(terminal::line(name));
                continue;
            }
            let Some(found) = site.iter().find(|found| found.id == id) else {
                problems.push(format!(
                    "Status \"{}\" has ID {}, which this site does not show. Remove its `id` to \
                     create it as a new status, or give it the ID and definition of one the site \
                     has",
                    terminal::line(name),
                    terminal::line(id)
                ));
                continue;
            };
            let differences: Vec<String> = [
                ("name", name, found.name.as_str()),
                (
                    "statusCategory",
                    text(status, "statusCategory"),
                    found.category.as_str(),
                ),
                (
                    "description",
                    text(status, "description"),
                    found.description.as_deref().unwrap_or_default(),
                ),
            ]
            .into_iter()
            .filter(|(_, in_file, on_site)| in_file != on_site)
            .map(|(field, in_file, on_site)| {
                format!("`{field}` is {in_file:?} here and {on_site:?} on the site")
            })
            .collect();
            if !differences.is_empty() {
                problems.push(format!(
                    "Status \"{}\" (ID {}) differs from the site: {}. Writing it would change the \
                     status for every workflow that uses it, so give it as the site has it",
                    terminal::line(&found.name),
                    terminal::line(id),
                    terminal::line(&differences.join("; "))
                ));
            }
        }
        Ok((problems, new))
    }

    /// Plans a copy of the workflow `source` names, as `name`. Without
    /// `description` the copy takes the source's.
    pub(crate) async fn plan_workflow_copy(
        &self,
        source: &WorkflowSelector,
        name: &str,
        description: Option<&str>,
    ) -> Result<WorkflowCopyPlan> {
        let (plan, _) = self.read_workflow_copy(source, name, description).await?;
        Ok(plan)
    }

    /// [`Self::plan_workflow_copy`], with the export of the source it read.
    async fn read_workflow_copy(
        &self,
        source: &WorkflowSelector,
        name: &str,
        description: Option<&str>,
    ) -> Result<(WorkflowCopyPlan, Value)> {
        self.require_workflow_writes()?;
        if name.trim().is_empty() {
            bail!("The new workflow's name is blank, so nothing was copied");
        }
        let export = self.export_jira_workflow(source).await?;
        let workflow = &export["workflows"][0];
        let id = workflow["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .context("Jira returned a workflow without an ID")?;
        let source_name = workflow["name"].as_str().unwrap_or_default().to_string();
        // Looked up so that a dry run reports a name that is taken. A lookup
        // that fails does not say the name is free.
        if let Some(taken) = self
            .jira_workflow_named(name)
            .await
            .context("Could not check that the new name is free, so nothing was copied")?
        {
            bail!(
                "A workflow named \"{}\" already exists, so nothing was copied",
                terminal::line(taken["workflows"][0]["name"].as_str().unwrap_or(name))
            );
        }
        let description = description
            .or_else(|| workflow["description"].as_str())
            .unwrap_or_default();
        let plan = WorkflowCopyPlan {
            source_name,
            name: name.to_string(),
            body: json!({
                "workflowId": id,
                "workflowName": name,
                "description": description,
            }),
            shared_screens: transition_screens(workflow),
        };
        Ok((plan, export))
    }

    /// Sends a write of workflow `name` to `path`; a `409` is explained with
    /// `unchanged`.
    async fn write_workflow(
        &self,
        path: &str,
        body: &Value,
        create: &Create,
        unchanged: &str,
    ) -> Result<WrittenWire> {
        let url = format!("{}{path}", self.instance_url());
        let response = self.post_create(&url, body, create).await?;
        let response = Self::ensure_created(response, create)
            .await
            .map_err(|error| explain_conflict(error, unchanged))?;
        Self::parse_created(response, "Failed to parse Jira workflow response", create).await
    }

    /// Sends the copy.
    pub(crate) async fn send_workflow_copy(
        &self,
        plan: &WorkflowCopyPlan,
    ) -> Result<CreatedWorkflow> {
        let create = created_workflow(&plan.name);
        let written = self
            .write_workflow(WorkflowCopyPlan::PATH, &plan.body, &create, NOTHING_CHANGED)
            .await?;
        let workflow = written
            .workflows
            .into_iter()
            .next()
            .ok_or_else(|| create.response_unread(anyhow!("Jira named no workflow")))?;
        Ok(CreatedWorkflow {
            id: workflow.id,
            name: workflow.name,
            created_statuses: Vec::new(),
        })
    }

    /// Plans the create of `definition`, named `name` if given.
    pub(crate) async fn plan_workflow_create(
        &self,
        definition: &WorkflowDefinition,
        name: Option<&str>,
    ) -> Result<WorkflowCreatePlan> {
        self.require_workflow_writes()?;
        let name = name.unwrap_or_else(|| definition.name()).to_string();
        if name.trim().is_empty() {
            bail!("The new workflow's name is blank, so nothing was created");
        }
        let body = definition.create_body(&name)?;
        let (mut problems, new_statuses) = self.check_statuses(definition).await?;
        problems.extend(deprecation_problems(None, definition));
        Ok(WorkflowCreatePlan {
            name,
            body,
            new_statuses,
            problems,
        })
    }

    /// Sends the create.
    pub(crate) async fn send_workflow_create(
        &self,
        plan: &WorkflowCreatePlan,
    ) -> Result<CreatedWorkflow> {
        let create = created_workflow(&plan.name);
        let written = self
            .write_workflow(
                WorkflowWrite::Create.path(),
                &plan.body,
                &create,
                NOTHING_CHANGED,
            )
            .await?;
        let workflow = written
            .workflows
            .into_iter()
            .next()
            .ok_or_else(|| create.response_unread(anyhow!("Jira named no workflow")))?;
        let created_statuses = written
            .statuses
            .into_iter()
            .filter(|status| {
                plan.new_statuses
                    .iter()
                    .any(|name| *name == terminal::line(&status.name))
            })
            .map(|status| CreatedStatus {
                id: status.id,
                name: status.name,
            })
            .collect();
        Ok(CreatedWorkflow {
            id: workflow.id,
            name: workflow.name,
            created_statuses,
        })
    }

    /// Plans the update that `definition` describes: reads the workflow it was
    /// exported from, its statuses and the projects that use it.
    pub(crate) async fn plan_workflow_update(
        &self,
        definition: &WorkflowDefinition,
    ) -> Result<WorkflowUpdatePlan> {
        self.require_workflow_writes()?;
        let body = definition.update_body()?;
        let id = definition.id()?.to_string();
        let asked = definition.version()?;

        let export = self
            .export_jira_workflow(&WorkflowSelector::NameOrId(id.clone()))
            .await?;
        let live = export["workflows"][0]
            .as_object()
            .context("Jira returned no workflow")?;
        if text(live, "id") != id {
            bail!("Workflow {} was not found", terminal::line(&id));
        }
        let name = text(live, "name").to_string();
        let version = live
            .get("version")
            .and_then(|version| WorkflowVersion::deserialize(version).ok());

        let (mut problems, _) = self.check_statuses(definition).await?;
        if live.get("isEditable") == Some(&Value::Bool(false)) {
            problems.push("Jira does not let this workflow be edited".to_string());
        }
        if version.as_ref() != Some(&asked) {
            problems.push(format!(
                "The definition is stale: it was exported at version {}, and the workflow is now \
                 at version {}. Export it again and make the change there",
                asked.number,
                version
                    .as_ref()
                    .map_or_else(|| "unknown".to_string(), |v| v.number.to_string())
            ));
        }
        if !definition.name().is_empty() && definition.name() != name {
            problems.push(format!(
                "An update does not rename a workflow, and Jira would ignore the name \"{}\": \
                 give the name \"{}\"",
                terminal::line(definition.name()),
                terminal::line(&name)
            ));
        }

        // The site's workflow is compared as an export of it would be sent.
        let current = WorkflowDefinition {
            workflow: live.clone(),
            statuses: export["statuses"]
                .as_array()
                .map(|statuses| {
                    statuses
                        .iter()
                        .filter_map(|status| status.as_object().cloned())
                        .collect()
                })
                .unwrap_or_default(),
        };
        problems.extend(deprecation_problems(Some(&current), definition));
        let changes = changes(&current, definition);
        let projects = self.workflow_projects(&id).await?;

        Ok(WorkflowUpdatePlan {
            id,
            name,
            version,
            changes,
            projects,
            body,
            problems,
        })
    }

    /// Sends the update.
    pub(crate) async fn send_workflow_update(
        &self,
        plan: &WorkflowUpdatePlan,
    ) -> Result<UpdatedWorkflow> {
        self.send_workflow_update_saying(plan, NOTHING_CHANGED)
            .await
    }

    /// [`Self::send_workflow_update`] for a command that has made other things,
    /// and so says itself what a refused update left alone.
    async fn send_workflow_update_saying(
        &self,
        plan: &WorkflowUpdatePlan,
        unchanged: &str,
    ) -> Result<UpdatedWorkflow> {
        let create = Create::new(
            format!("The {} may have been updated", plan.named()),
            "its version with `jira workflow show` before updating it again",
        );
        let written = self
            .write_workflow(WorkflowWrite::Update.path(), &plan.body, &create, unchanged)
            .await?;
        let workflow = written.workflows.into_iter().next();
        let task_id = written
            .task_id
            .or_else(|| workflow.as_ref().and_then(|w| w.task_id.clone()))
            .filter(|task| !task.is_empty());
        Ok(UpdatedWorkflow {
            id: plan.id.clone(),
            version_number: workflow.and_then(|w| w.version).and_then(|v| v.number),
            task_id,
        })
    }

    /// Jira's errors and warnings for `body`, without writing anything.
    pub(crate) async fn validate_workflow(
        &self,
        write: WorkflowWrite,
        body: &Value,
    ) -> Result<Vec<WorkflowIssue>> {
        self.require_workflow_writes()?;
        let url = format!("{}{}/validation", self.instance_url(), write.path());
        let response = self.post_json(&url, &json!({ "payload": body })).await?;
        let wire: ValidationWire = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse Jira's workflow validation",
        )
        .await?;
        Ok(wire.errors.into_iter().map(Into::into).collect())
    }

    /// Reads the task every `interval` until it has finished.
    ///
    /// # Errors
    ///
    /// When it has not finished after `timeout`, when it cannot be read, or
    /// when the work is cancelled. The task goes on in each case.
    pub(crate) async fn wait_for_workflow_task(
        &self,
        task_id: &str,
        interval: Duration,
        timeout: Duration,
    ) -> Result<WorkflowTask> {
        // A timeout too long to add to the clock is no deadline.
        let deadline = tokio::time::Instant::now().checked_add(timeout);
        let path = format!("/rest/api/3/task/{}", path_segment("task ID", task_id)?);
        loop {
            let task: WorkflowTask = self
                .workflow_get(&path, "Failed to parse Jira task response")
                .await?;
            if task.is_finished() {
                return Ok(task);
            }
            if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                bail!(
                    "Task {task_id} has not finished after {} s (status {}, {}%); it goes on in \
                     Jira",
                    timeout.as_secs(),
                    terminal::line(&task.status),
                    task.progress
                );
            }
            tokio::select! {
                () = tokio::time::sleep(interval) => {}
                () = interrupt::until_requested() => {
                    return Err(Cancelled(format!(
                        "Stopped waiting for task {task_id}; it goes on in Jira"
                    ))
                    .into());
                }
            }
        }
    }

    /// Every ID of the `kind` usages (`projectUsages` or `workflowSchemes`) of
    /// workflow `id`, whose page is under `field`.
    async fn workflow_usages(&self, id: &str, kind: &str, field: &str) -> Result<Vec<String>> {
        let path = format!(
            "/rest/api/3/workflow/{}/{kind}",
            path_segment("workflow ID", id)?
        );
        self.usage_ids(&path, field).await
    }

    /// Every ID of the usage listing at `path`, whose page is under `field`.
    pub(crate) async fn usage_ids(&self, path: &str, field: &str) -> Result<Vec<String>> {
        let base = format!("{path}?maxResults={USAGE_PAGE_SIZE}");
        let mut ids = Vec::new();
        let mut token: Option<String> = None;
        let mut seen = HashSet::new();
        loop {
            let path = match &token {
                Some(token) => format!("{base}&nextPageToken={}", query_value(token)),
                None => base.clone(),
            };
            let mut answer: Value = self
                .workflow_get(&path, "Failed to parse Jira usages")
                .await?;
            // A list that is missing must not read as "used by nothing".
            let page = answer
                .get_mut(field)
                .map(Value::take)
                .with_context(|| format!("Jira's answer has no `{field}`"))?;
            let page: UsagePage =
                serde_json::from_value(page).context("Failed to parse Jira usages")?;
            ids.extend(page.values.into_iter().map(|value| value.id));
            token = page.next_page_token.filter(|token| !token.is_empty());
            match &token {
                Some(token) if seen.insert(token.clone()) => {}
                Some(_) => bail!("Jira repeated a page of the usages"),
                None => return Ok(ids),
            }
        }
    }

    /// The projects that use workflow `id`, named where Jira shows them.
    async fn workflow_projects(&self, id: &str) -> Result<Vec<WorkflowProject>> {
        let ids = self
            .workflow_usages(id, "projectUsages", "projects")
            .await?;
        self.name_projects(ids).await
    }

    /// The projects `ids`, named where Jira shows them.
    pub(crate) async fn name_projects(&self, ids: Vec<String>) -> Result<Vec<WorkflowProject>> {
        let mut found = Vec::new();
        for batch in ids.chunks(PROJECT_BATCH) {
            let query = batch
                .iter()
                .map(|id| format!("id={}", query_value(id)))
                .collect::<Vec<_>>()
                .join("&");
            let page: ProjectPage = self
                .workflow_get(
                    &format!("/rest/api/3/project/search?maxResults={PROJECT_BATCH}&{query}"),
                    "Failed to parse Jira project search",
                )
                .await?;
            found.extend(page.values);
        }
        Ok(ids
            .into_iter()
            .map(|id| {
                let project = found.iter().find(|project| project.id == id);
                WorkflowProject {
                    key: project.map(|project| project.key.clone()),
                    name: project.map(|project| project.name.clone()),
                    id,
                }
            })
            .collect())
    }

    /// The workflow schemes that use workflow `id`, by name.
    async fn workflow_schemes_using(&self, id: &str) -> Result<Vec<String>> {
        let ids = self
            .workflow_usages(id, "workflowSchemes", "workflowSchemes")
            .await?;
        let mut schemes = Vec::new();
        for id in ids {
            let path = format!(
                "/rest/api/3/workflowscheme/{}",
                path_segment("workflow scheme ID", &id)?
            );
            // The name only says which scheme; its ID does without it.
            let name = self
                .workflow_get::<Value>(&path, "Failed to parse Jira workflow scheme")
                .await
                .ok()
                .and_then(|scheme| scheme["name"].as_str().map(str::to_string));
            schemes.push(match name {
                Some(name) => format!("\"{}\" (ID {id})", terminal::line(&name)),
                None => format!("ID {id}"),
            });
        }
        Ok(schemes)
    }

    /// Plans the delete of the workflow named `workflow` (a name or ID).
    ///
    /// # Errors
    ///
    /// For a workflow Jira does not let be edited, or that a project or a
    /// workflow scheme uses.
    pub(crate) async fn plan_workflow_delete(&self, workflow: &str) -> Result<WorkflowDeletePlan> {
        self.require_workflow_writes()?;
        let export = self
            .export_jira_workflow(&WorkflowSelector::NameOrId(workflow.to_string()))
            .await?;
        let live = export["workflows"][0]
            .as_object()
            .context("Jira returned no workflow")?;
        let id = Some(text(live, "id"))
            .filter(|id| !id.is_empty())
            .context("Jira returned a workflow without an ID")?
            .to_string();
        let plan = WorkflowDeletePlan {
            path: format!("/rest/api/3/workflow/{}", path_segment("workflow ID", &id)?),
            name: text(live, "name").to_string(),
            version: live
                .get("version")
                .and_then(|version| WorkflowVersion::deserialize(version).ok()),
            id,
        };
        if live.get("isEditable") == Some(&Value::Bool(false)) {
            bail!(
                "Jira does not let the {} be edited or deleted",
                plan.named()
            );
        }
        let schemes = self.workflow_schemes_using(&plan.id).await?;
        let projects = self.workflow_projects(&plan.id).await?;
        if !schemes.is_empty() || !projects.is_empty() {
            let mut used = Vec::new();
            if !schemes.is_empty() {
                used.push(format!("workflow schemes: {}", schemes.join(", ")));
            }
            if !projects.is_empty() {
                used.push(format!("projects: {}", named_projects(&projects)));
            }
            bail!(
                "Only an inactive workflow can be deleted, and the {} is in use by {}",
                plan.named(),
                used.join("; ")
            );
        }
        Ok(plan)
    }

    /// Sends the delete.
    pub(crate) async fn send_workflow_delete(&self, plan: &WorkflowDeletePlan) -> Result<()> {
        let url = format!("{}{}", self.instance_url(), plan.path);
        let response = self.delete(&url).await?;
        Self::ensure_success(response).await?;
        Ok(())
    }
}

/// Fails, listing them, when jiraiya or Jira has found a reason not to send a
/// write. Returns Jira's warnings otherwise.
pub(crate) fn refuse(problems: &[String], issues: &[WorkflowIssue]) -> Result<()> {
    let reasons: Vec<String> = problems
        .iter()
        .cloned()
        .chain(
            issues
                .iter()
                .filter(|issue| issue.is_error())
                .map(|issue| format!("Jira: {}", issue.describe())),
        )
        .collect();
    if reasons.is_empty() {
        return Ok(());
    }
    bail!(
        "Nothing was written, for {}:\n  - {}",
        if reasons.len() == 1 {
            "this reason".to_string()
        } else {
            format!("these {} reasons", reasons.len())
        },
        reasons.join("\n  - ")
    )
}

/// The warnings among `issues`, described.
pub(crate) fn warnings(issues: &[WorkflowIssue]) -> Vec<String> {
    issues
        .iter()
        .filter(|issue| !issue.is_error())
        .map(WorkflowIssue::describe)
        .collect()
}

impl AtlassianClient {
    /// Fails unless the create of `plan` may be sent: jiraiya has no problem
    /// with it and Jira's validation no error. Returns Jira's warnings.
    pub(crate) async fn check_workflow_create(
        &self,
        plan: &WorkflowCreatePlan,
    ) -> Result<Vec<String>> {
        refuse(&plan.problems, &[])?;
        let issues = self
            .validate_workflow(WorkflowWrite::Create, &plan.body)
            .await?;
        refuse(&[], &issues)?;
        Ok(warnings(&issues))
    }

    /// [`Self::check_workflow_create`] for an update.
    pub(crate) async fn check_workflow_update(
        &self,
        plan: &WorkflowUpdatePlan,
    ) -> Result<Vec<String>> {
        refuse(&plan.problems, &[])?;
        let issues = self
            .validate_workflow(WorkflowWrite::Update, &plan.body)
            .await?;
        refuse(&[], &issues)?;
        Ok(warnings(&issues))
    }
}

/// What to say of a create of workflow `name` that may have happened.
fn created_workflow(name: &str) -> Create {
    Create::new(
        format!(
            "The workflow \"{}\" may have been created",
            terminal::line(name)
        ),
        "for it with `jira workflow list --query` before creating it again",
    )
}

/// How the statuses of one definition are told apart and named: by the
/// reference its workflow uses.
struct StatusNames<'a>(BTreeMap<&'a str, (String, String)>);

impl<'a> StatusNames<'a> {
    fn of(definition: &'a WorkflowDefinition) -> Self {
        Self(
            definition
                .statuses
                .iter()
                .map(|status| {
                    let name = text(status, "name");
                    let id = text(status, "id");
                    let key = if id.is_empty() {
                        format!("new {name}")
                    } else {
                        id.to_string()
                    };
                    (text(status, "statusReference"), (key, name.to_string()))
                })
                .collect(),
        )
    }

    /// What identifies the status `reference` refers to in both definitions.
    fn key(&self, reference: &str) -> String {
        self.0
            .get(reference)
            .map_or_else(|| reference.to_string(), |(key, _)| key.clone())
    }

    fn name<'b>(&'b self, reference: &'b str) -> &'b str {
        self.0
            .get(reference)
            .map_or(reference, |(_, name)| name.as_str())
    }

    /// The name of the status `key` identifies.
    fn name_of_key<'b>(&'b self, key: &'b str) -> &'b str {
        self.0
            .values()
            .find(|(found, _)| found == key)
            .map_or(key, |(_, name)| name.as_str())
    }
}

/// The list `key` of `value`.
fn list<'a>(value: &'a Map<String, Value>, key: &str) -> Vec<&'a Map<String, Value>> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default()
}

/// `value` with what says nothing left out, so that two spellings of one thing
/// compare as equal: nulls, empty lists and objects, and `1.0` for `1`.
fn said(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let object: Map<String, Value> = object
                .iter()
                .map(|(key, value)| (key.clone(), said(value)))
                .filter(|(_, value)| !value.is_null())
                .collect();
            if object.is_empty() {
                Value::Null
            } else {
                Value::Object(object)
            }
        }
        Value::Array(items) if items.is_empty() => Value::Null,
        Value::Array(items) => Value::Array(items.iter().map(said).collect()),
        Value::Number(number) => number.as_f64().map_or_else(|| value.clone(), Value::from),
        value => value.clone(),
    }
}

/// Whether two members say the same.
fn same(old: &Map<String, Value>, new: &Map<String, Value>, key: &str) -> bool {
    said(old.get(key).unwrap_or(&Value::Null)) == said(new.get(key).unwrap_or(&Value::Null))
}

/// A rule as far as what it does: its key and parameters, without the ID.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Rule {
    key: String,
    parameters: BTreeMap<String, String>,
}

impl Rule {
    fn of(rule: &Value) -> Self {
        Self {
            key: rule["ruleKey"].as_str().unwrap_or_default().to_string(),
            parameters: rule["parameters"]
                .as_object()
                .map(|parameters| {
                    parameters
                        .iter()
                        .map(|(name, value)| {
                            let value = value
                                .as_str()
                                .map_or_else(|| value.to_string(), str::to_string);
                            (name.clone(), value)
                        })
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// How `self` differs from `new`, a rule of the same key.
    fn parameter_changes(&self, new: &Self) -> String {
        let names: BTreeSet<&String> = self
            .parameters
            .keys()
            .chain(new.parameters.keys())
            .collect();
        names
            .into_iter()
            .filter(|name| self.parameters.get(*name) != new.parameters.get(*name))
            .map(|name| {
                let shown = |value: Option<&String>| {
                    value.map_or_else(|| "nothing".to_string(), |value| format!("{value:?}"))
                };
                format!(
                    "{name} {} -> {}",
                    shown(self.parameters.get(name)),
                    shown(new.parameters.get(name))
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// What changes from the rules `old` to `new`, each called a `kind`. `ordered`
/// says that their order matters.
fn rule_changes(kind: &str, old: Vec<Rule>, new: Vec<Rule>, ordered: bool) -> Vec<String> {
    let mut removed = old.clone();
    let mut added = Vec::new();
    for rule in &new {
        match removed.iter().position(|old| old == rule) {
            Some(at) => {
                removed.remove(at);
            }
            None => added.push(rule.clone()),
        }
    }
    let mut lines = Vec::new();
    for rule in removed {
        match added.iter().position(|new| new.key == rule.key) {
            Some(at) => {
                let new = added.remove(at);
                lines.push(format!(
                    "changes {kind} {}: {}",
                    rule.key,
                    rule.parameter_changes(&new)
                ));
            }
            None => lines.push(format!("removes {kind} {}", rule.key)),
        }
    }
    lines.extend(
        added
            .into_iter()
            .map(|rule| format!("adds {kind} {}", rule.key)),
    );
    if lines.is_empty() && ordered && old != new {
        lines.push(format!("reorders its {kind}s"));
    }
    lines
}

/// The rules of the list `key` of a transition.
fn rules(transition: &Map<String, Value>, key: &str) -> Vec<Rule> {
    transition
        .get(key)
        .and_then(Value::as_array)
        .map(|rules| rules.iter().map(Rule::of).collect())
        .unwrap_or_default()
}

/// Every condition in the tree `group`.
fn condition_rules(group: &Value, found: &mut Vec<Rule>) {
    if let Some(conditions) = group["conditions"].as_array() {
        found.extend(conditions.iter().map(Rule::of));
    }
    if let Some(groups) = group["conditionGroups"].as_array() {
        for group in groups {
            condition_rules(group, found);
        }
    }
}

/// The tree `group` as far as what it decides, in an order of its own.
fn condition_shape(group: &Value) -> String {
    let mut parts: Vec<String> = group["conditions"]
        .as_array()
        .map(|rules| {
            rules
                .iter()
                .map(|rule| format!("{:?}", Rule::of(rule)))
                .collect()
        })
        .unwrap_or_default();
    if let Some(groups) = group["conditionGroups"].as_array() {
        parts.extend(groups.iter().map(condition_shape));
    }
    if parts.is_empty() {
        return String::new();
    }
    parts.sort();
    format!(
        "{}({})",
        group["operation"].as_str().unwrap_or_default(),
        parts.join(",")
    )
}

/// The statuses a transition starts from, as their keys.
fn sources(transition: &Map<String, Value>, names: &StatusNames<'_>) -> Vec<String> {
    let mut sources: Vec<String> = list(transition, "links")
        .into_iter()
        .map(|link| names.key(text(link, "fromStatusReference")))
        .collect();
    sources.sort();
    sources
}

/// The diagram ports of a transition.
fn ports(transition: &Map<String, Value>, names: &StatusNames<'_>) -> Vec<String> {
    let mut ports: Vec<String> = list(transition, "links")
        .into_iter()
        .map(|link| {
            format!(
                "{} {} {}",
                names.key(text(link, "fromStatusReference")),
                link.get("fromPort").unwrap_or(&Value::Null),
                link.get("toPort").unwrap_or(&Value::Null)
            )
        })
        .collect();
    ports.sort();
    ports
}

/// The names of the statuses `keys` identify.
fn status_list(keys: &[String], names: &StatusNames<'_>) -> String {
    if keys.is_empty() {
        return "no status".to_string();
    }
    keys.iter()
        .map(|key| format!("\"{}\"", names.name_of_key(key)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Every rule of a transition, as `kind key`.
fn all_rules(transition: &Map<String, Value>) -> Vec<String> {
    let mut conditions = Vec::new();
    if let Some(group) = transition.get("conditions") {
        condition_rules(group, &mut conditions);
    }
    [
        ("condition", conditions),
        ("validator", rules(transition, "validators")),
        ("post-function", rules(transition, "actions")),
        ("trigger", rules(transition, "triggers")),
    ]
    .into_iter()
    .flat_map(|(kind, rules)| {
        rules
            .into_iter()
            .map(move |rule| format!("{kind} {}", rule.key))
    })
    .collect()
}

/// What changes in one transition.
fn transition_changes(
    old: &Map<String, Value>,
    new: &Map<String, Value>,
    old_names: &StatusNames<'_>,
    new_names: &StatusNames<'_>,
) -> Vec<String> {
    let mut lines = Vec::new();
    if text(old, "name") != text(new, "name") {
        lines.push(format!("renames it to \"{}\"", text(new, "name")));
    }
    if text(old, "description") != text(new, "description") {
        lines.push("changes its description".to_string());
    }
    if text(old, "type") != text(new, "type") {
        lines.push(format!(
            "changes its type from {} to {}",
            text(old, "type"),
            text(new, "type")
        ));
    }
    let (from, to) = (
        text(old, "toStatusReference"),
        text(new, "toStatusReference"),
    );
    if old_names.key(from) != new_names.key(to) {
        lines.push(format!(
            "changes where it goes from \"{}\" to \"{}\"",
            old_names.name(from),
            new_names.name(to)
        ));
    }
    let (from, to) = (sources(old, old_names), sources(new, new_names));
    if from != to {
        lines.push(format!(
            "changes where it starts from {} to {}",
            status_list(&from, old_names),
            status_list(&to, new_names)
        ));
    }
    if !same(old, new, "properties") {
        lines.push("changes its properties".to_string());
    }
    if text(old, "customIssueEventId") != text(new, "customIssueEventId") {
        lines.push("changes its custom event".to_string());
    }
    let screen = |transition: &Map<String, Value>| {
        transition
            .get("transitionScreen")
            .filter(|screen| !screen.is_null())
            .map(Rule::of)
            .into_iter()
            .collect::<Vec<_>>()
    };
    lines.extend(rule_changes("screen rule", screen(old), screen(new), false));

    let condition = |transition: &Map<String, Value>| {
        let group = transition.get("conditions").cloned().unwrap_or(Value::Null);
        let mut found = Vec::new();
        condition_rules(&group, &mut found);
        (condition_shape(&group), found)
    };
    let ((old_shape, old_rules), (new_shape, new_rules)) = (condition(old), condition(new));
    if old_shape != new_shape {
        let changed = rule_changes("condition", old_rules, new_rules, false);
        if changed.is_empty() {
            lines.push("changes how its conditions are combined".to_string());
        }
        lines.extend(changed);
    }
    for (kind, key, ordered) in [
        ("validator", "validators", true),
        ("post-function", "actions", true),
        ("trigger", "triggers", false),
    ] {
        lines.extend(rule_changes(
            kind,
            rules(old, key),
            rules(new, key),
            ordered,
        ));
    }
    lines
}

/// Where `new` marks a status `deprecated` otherwise than `old` does, or at all
/// for a create. Jira takes the field in neither write and says nothing, so the
/// mark would be lost.
fn deprecation_problems(old: Option<&WorkflowDefinition>, new: &WorkflowDefinition) -> Vec<String> {
    let names = StatusNames::of(new);
    let marks = |definition: &WorkflowDefinition| {
        let names = StatusNames::of(definition);
        list(&definition.workflow, "statuses")
            .into_iter()
            .map(|status| {
                (
                    names.key(text(status, "statusReference")),
                    status.get("deprecated") == Some(&Value::Bool(true)),
                )
            })
            .collect::<BTreeMap<_, _>>()
    };
    let before = old.map(marks).unwrap_or_default();
    marks(new)
        .into_iter()
        .filter(|(key, marked)| before.get(key).map_or(*marked, |before| before != marked))
        .map(|(key, marked)| {
            terminal::line(&format!(
                "Status \"{}\" has `deprecated` {marked}, which Jira ignores in a create and an \
                 update: {}",
                names.name_of_key(&key),
                if old.is_some() {
                    "leave it as the export has it"
                } else {
                    "set it to false, or remove it"
                }
            ))
        })
        .collect()
}

/// The `keys` also in `other`, in their own order.
fn common<'a>(keys: &'a [String], other: &'a [String]) -> impl Iterator<Item = &'a String> {
    keys.iter().filter(|key| other.contains(key))
}

/// What the update to `new` changes in `old`, one line each, so that no lines
/// means nothing to send. Left out are what Jira does not keep or does not
/// decide anything by: rule IDs, where the initial transition is listed, the
/// order of conditions, triggers and links, and `changeSummary`, a note on a
/// change.
fn changes(old: &WorkflowDefinition, new: &WorkflowDefinition) -> Vec<String> {
    let (old_names, new_names) = (StatusNames::of(old), StatusNames::of(new));
    let (before, after) = (&old.workflow, &new.workflow);
    let mut lines = Vec::new();
    let mut layout = !same(before, after, "startPointLayout")
        || !same(before, after, "loopedTransitionContainerLayout");

    let (description, wanted) = (text(before, "description"), text(after, "description"));
    if description != wanted {
        lines.push(if wanted.is_empty() {
            "Clears the workflow's description".to_string()
        } else {
            "Changes the workflow's description".to_string()
        });
    }

    let by_status = |workflow: &Map<String, Value>, names: &StatusNames<'_>| {
        list(workflow, "statuses")
            .into_iter()
            .map(|status| (names.key(text(status, "statusReference")), status.clone()))
            .collect::<BTreeMap<_, _>>()
    };
    let (old_statuses, new_statuses) =
        (by_status(before, &old_names), by_status(after, &new_names));
    for (key, status) in &old_statuses {
        let name = old_names.name_of_key(key);
        let Some(new) = new_statuses.get(key) else {
            lines.push(format!("Removes status \"{name}\""));
            continue;
        };
        for (field, what) in [
            ("properties", "properties"),
            ("approvalConfiguration", "approval configuration"),
        ] {
            if !same(status, new, field) {
                lines.push(format!("Changes the {what} of status \"{name}\""));
            }
        }
        layout |= !same(status, new, "layout");
    }
    for key in new_statuses.keys() {
        if !old_statuses.contains_key(key) {
            lines.push(format!("Adds status \"{}\"", new_names.name_of_key(key)));
        }
    }
    for status in &new.statuses {
        if text(status, "id").is_empty() {
            lines.push(format!(
                "Creates the status \"{}\" on the site",
                text(status, "name")
            ));
        }
    }

    // Jira keeps the order of the statuses and of the transitions, but for the
    // initial one, which it lists where it likes.
    let status_order = |workflow: &Map<String, Value>, names: &StatusNames<'_>| {
        list(workflow, "statuses")
            .into_iter()
            .map(|status| names.key(text(status, "statusReference")))
            .collect::<Vec<_>>()
    };
    let transition_order = |workflow: &Map<String, Value>| {
        list(workflow, "transitions")
            .into_iter()
            .filter(|transition| text(transition, "type") != "INITIAL")
            .map(|transition| text(transition, "id").to_string())
            .collect::<Vec<_>>()
    };
    for (what, old, new) in [
        (
            "statuses",
            status_order(before, &old_names),
            status_order(after, &new_names),
        ),
        (
            "transitions",
            transition_order(before),
            transition_order(after),
        ),
    ] {
        if !common(&old, &new).eq(common(&new, &old)) {
            lines.push(format!("Reorders the {what}"));
        }
    }

    let old_transitions = list(before, "transitions");
    let new_transitions = list(after, "transitions");
    for transition in &old_transitions {
        let (id, name) = (text(transition, "id"), text(transition, "name"));
        let Some(new) = new_transitions.iter().find(|new| text(new, "id") == id) else {
            let rules = all_rules(transition);
            let rules = if rules.is_empty() {
                String::new()
            } else {
                format!(" and its rules: {}", rules.join(", "))
            };
            lines.push(format!("Removes transition \"{name}\" (ID {id}){rules}"));
            continue;
        };
        lines.extend(
            transition_changes(transition, new, &old_names, &new_names)
                .into_iter()
                .map(|line| format!("Transition \"{name}\" (ID {id}): {line}")),
        );
        layout |= ports(transition, &old_names) != ports(new, &new_names)
            && sources(transition, &old_names) == sources(new, &new_names);
    }
    for transition in &new_transitions {
        let id = text(transition, "id");
        if !old_transitions.iter().any(|old| text(old, "id") == id) {
            let rules = all_rules(transition);
            let rules = if rules.is_empty() {
                String::new()
            } else {
                format!(" with: {}", rules.join(", "))
            };
            lines.push(format!(
                "Adds transition \"{}\" (ID {id}) to \"{}\"{rules}",
                text(transition, "name"),
                new_names.name(text(transition, "toStatusReference"))
            ));
        }
    }

    for (key, issue_types) in [("defaultStatusMappings", false), ("statusMappings", true)] {
        for mapping in list(after, key) {
            let migrations = if issue_types {
                list(mapping, "statusMigrations")
            } else {
                vec![mapping]
            };
            let scope = if issue_types {
                format!(
                    " (project {}, issue type {})",
                    text(mapping, "projectId"),
                    text(mapping, "issueTypeId")
                )
            } else {
                String::new()
            };
            for migration in migrations {
                let from = text(migration, "oldStatusReference");
                let to = text(migration, "newStatusReference");
                lines.push(format!(
                    "Moves issues from status \"{}\" to \"{}\"{scope}",
                    old_names.name(from),
                    new_names.name(to)
                ));
            }
        }
    }

    if layout {
        lines.push("Changes the diagram layout".to_string());
    }
    lines
        .into_iter()
        .map(|line| terminal::line(&line))
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "jira_workflow_write_fixtures.rs"]
pub(crate) mod test_fixtures;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "jira_workflow_write_tests.rs"]
mod tests;
