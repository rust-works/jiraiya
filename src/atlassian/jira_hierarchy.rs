//! What Jira's issue hierarchy refuses, checked before a write is sent, so
//! that a dry run fails where the write would (rust-works/jiraiya#654,
//! rust-works/jiraiya#657, rust-works/jiraiya#674).
//!
//! A bulk move's parent is checked as well ([`check_move_destination`]).
//!
//! A new issue is checked for its type and parent ([`check_new_issue`], which
//! [`crate::atlassian::jira_create_check`] and
//! [`crate::atlassian::jira_clone`] run), and an edit for a change of type
//! between a sub-task and a standard issue ([`TypeChange`]) and for a parent
//! that cannot be sent ([`check_parent_text`], [`check_explicit_parent`]). An
//! edit leaves it to Jira to judge a new parent, so its dry run reads that
//! too ([`check_changed_parent`], [`check_parent_removal`]).
//!
//! Each rule rests on what Jira itself says of the types: whether one is a
//! sub-task type, and, on Cloud, its level in the hierarchy. One more rests on
//! the styles of two projects (`check_epic_project`). Where Jira does not
//! say, nothing is refused.

use std::collections::BTreeMap;
use std::fmt;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::error::AtlassianError;
use crate::atlassian::jira_bulk::ProjectIssueType;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_types::{EditMeta, JiraIssuePlace, JiraIssueType, JiraProjectDetails};
use crate::atlassian::pasted_url::{is_url, resolve, RefKind};

/// The hierarchy level of a standard issue type, such as a task or a story.
const STANDARD_LEVEL: i32 = 0;

/// The `style` Jira gives a team-managed project.
const TEAM_MANAGED: &str = "next-gen";

/// The `style` Jira gives a company-managed project.
const COMPANY_MANAGED: &str = "classic";

/// Refuses a parent given as a URL or as an issue ID. The parent of a document
/// or a field is sent to Jira as an issue key, as it is written, and Jira looks
/// up neither of the others as one.
///
/// # Errors
///
/// When `parent` is a URL, naming the key it holds if it holds one, or is all
/// digits, as an issue ID is.
pub fn check_parent_text(parent: &str) -> Result<()> {
    if !parent.is_empty() && parent.bytes().all(|byte| byte.is_ascii_digit()) {
        bail!(
            "`parent` takes an issue key, not an issue ID ({parent}): Jira looks the value up as \
             a key and refuses an ID"
        );
    }
    check_parent_url(parent)
}

/// Refuses a URL where a `parent` is named.
fn check_parent_url(parent: &str) -> Result<()> {
    if !is_url(parent) {
        return Ok(());
    }
    let hint = resolve(RefKind::Issue, parent)
        .map(|resolved| format!(": give {}", resolved.value))
        .unwrap_or_default();
    bail!("`parent` takes an issue key, not a URL ({parent}){hint}")
}

/// Refuses a URL or an ID for the parent where it can be told without reading
/// the site.
///
/// The parent is the one among `fields`, explicit values as they are written,
/// or else `document`, the `parent` of a document, which those replace.
///
/// # Errors
///
/// As [`check_parent_text`].
pub fn check_parent_input<'a>(
    document: Option<&str>,
    fields: impl IntoIterator<Item = (&'a String, &'a serde_norway::Value)>,
) -> Result<()> {
    let explicit = fields
        .into_iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("parent"));
    let parent = match explicit {
        Some((_, value)) => value.as_str(),
        None => document,
    };
    parent.map_or(Ok(()), |parent| check_parent_text(parent.trim()))
}

/// What a `parent` field value in API shape names: its key, or else its ID.
fn parent_reference(value: &Value) -> Option<&str> {
    value
        .get("key")
        .or_else(|| value.get("id"))
        .and_then(Value::as_str)
}

/// Refuses a `parent` field value, in API shape, that Jira would refuse
/// however the issues stand: text in place of an object, a URL, and an ID
/// given as a key. A shape that names no issue is left for Jira to judge.
fn check_parent_value(value: &Value) -> Result<()> {
    if let Some(text) = value.as_str() {
        check_parent_text(text)?;
        let wanted = if text.trim().is_empty() {
            "null to remove the parent".to_string()
        } else {
            format!(
                "{{\"key\": \"{text}\"}} (`jira write --set-field` and `jira_edit` take the \
                 key alone)"
            )
        };
        bail!("the `parent` field takes an object, not text: give {wanted}");
    }
    if let Some(key) = value.get("key").and_then(Value::as_str) {
        return check_parent_text(key);
    }
    parent_reference(value).map_or(Ok(()), check_parent_url)
}

/// Whether `fields`, values in API shape, remove the parent.
#[must_use]
pub fn removes_parent(fields: &BTreeMap<String, Value>) -> bool {
    fields.get("parent").is_some_and(Value::is_null)
}

/// Checks a `parent` among `fields`, the values supplied for the edit of `key`.
///
/// They are in API shape, and so must apply: text in place of an object, a URL
/// and an ID given as a key are refused, and so is removing a parent that
/// `editmeta`, the edit screen of `key`, requires, as a sub-task's is. Without
/// the screen only the value is checked.
///
/// # Errors
///
/// As above.
pub fn check_explicit_parent(
    key: &str,
    fields: &BTreeMap<String, Value>,
    editmeta: Option<&EditMeta>,
) -> Result<()> {
    let Some(parent) = fields.get("parent") else {
        return Ok(());
    };
    let required = editmeta
        .and_then(|meta| meta.fields.get("parent"))
        .is_some_and(|field| field.required);
    if parent.is_null() && required {
        bail!(
            "`parent` is required on {key}'s edit screen (as a sub-task's is) and cannot be \
             removed: give another parent, or convert the issue with `jira move` (MCP: \
             `jira_move`)"
        );
    }
    check_parent_value(parent)
}

/// The type of `project` named `name`: spelled exactly, or else in any case,
/// as Jira's create takes it.
///
/// # Errors
///
/// When `types`, those that can be created in `project`, has no such type,
/// naming the ones it has.
pub fn find_issue_type<'a>(
    types: &'a [JiraIssueType],
    project: &str,
    name: &str,
) -> Result<&'a JiraIssueType> {
    by_name(types, name).ok_or_else(|| {
        if types.is_empty() {
            return anyhow!(
                "Issue type {name:?} not found: project {project} has no issue types you may \
                 create"
            );
        }
        anyhow!(
            "Issue type {name:?} not found in project {project}; the issue types you may create \
             there are: {}",
            type_names(types)
        )
    })
}

/// The entry of `types` named `name`, preferring an exact match over one that
/// differs in case.
fn by_name<'a>(types: &'a [JiraIssueType], name: &str) -> Option<&'a JiraIssueType> {
    types
        .iter()
        .find(|t| t.name == name)
        .or_else(|| types.iter().find(|t| t.name.eq_ignore_ascii_case(name)))
}

/// The names of `types`, for a message.
fn type_names(types: &[JiraIssueType]) -> String {
    let names: Vec<&str> = types.iter().map(|t| t.name.as_str()).collect();
    names.join(", ")
}

/// What a failure to read a parent, or what judging it takes, is reported
/// with, which says nothing against the parent, as a refusal does.
#[derive(Debug)]
pub struct ParentUnread {
    /// How the parent is named.
    parent: String,
    /// What failed to be done with it: `read` or `check`.
    failed: &'static str,
}

impl fmt::Display for ParentUnread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Failed to {} the parent {}", self.failed, self.parent)
    }
}

/// An issue that another is to be put under.
#[derive(Debug, Clone)]
pub struct ParentIssue {
    /// How messages name it: its key, or a description of one not yet made.
    pub name: String,
    /// The key of its project.
    pub project: String,
    /// The name of its issue type.
    pub issue_type: String,
    /// Whether it is a sub-task.
    pub subtask: bool,
    /// Its type's level in the hierarchy, where Jira says.
    pub level: Option<i32>,
}

impl ParentIssue {
    /// Reads the issue `reference`, a key or ID.
    ///
    /// # Errors
    ///
    /// When it does not exist or cannot be read.
    async fn read(client: &AtlassianClient, reference: &str) -> Result<Self> {
        let place = client
            .get_issue_place(reference)
            .await
            .map_err(|err| match err.downcast_ref::<AtlassianError>() {
                Some(AtlassianError::ApiRequestFailed { status: 404, .. }) => {
                    anyhow!("the parent {reference} does not exist, or you cannot see it")
                }
                _ => err.context(ParentUnread {
                    parent: reference.to_string(),
                    failed: "read",
                }),
            })?;
        let project = project_of(place.project.as_deref(), &place.key);
        Ok(Self {
            name: place.key,
            project,
            issue_type: place.issue_type,
            subtask: place.subtask,
            level: place.hierarchy_level,
        })
    }
}

/// Whether sub-tasks can be created under an issue of type `issue_type`.
#[must_use]
pub fn holds_subtasks(issue_type: &JiraIssueType) -> bool {
    !issue_type.subtask
        && issue_type
            .hierarchy_level
            .is_none_or(|level| level == STANDARD_LEVEL)
}

/// Refuses a new issue of type `child` under `parent` where Jira would.
///
/// That is under a sub-task; a sub-task, to be made in `project`, under
/// anything but a standard issue of that project; and any other issue under one
/// that is not a level above it.
///
/// # Errors
///
/// As above, saying which.
pub fn check_under(child: &JiraIssueType, project: &str, parent: &ParentIssue) -> Result<()> {
    let ParentIssue {
        name,
        project: parent_project,
        issue_type: parent_type,
        ..
    } = parent;
    let child_type = &child.name;
    if parent.subtask {
        bail!("{name} is a sub-task ({parent_type}), and a sub-task cannot be a parent");
    }
    if child.subtask {
        if parent.level.is_some_and(|level| level != STANDARD_LEVEL) {
            bail!(
                "{name} cannot be the parent of a {child_type}: it is a {parent_type}, and a \
                 sub-task's parent is a standard issue, such as a task or a story"
            );
        }
        if !parent_project.eq_ignore_ascii_case(project) {
            bail!(
                "{name} cannot be the parent of a {child_type} in project {project}: a sub-task \
                 is in its parent's project, which is {parent_project}"
            );
        }
    } else if let (Some(child_level), Some(parent_level)) = (child.hierarchy_level, parent.level) {
        if parent_level != child_level + 1 {
            bail!(
                "{name} cannot be the parent of a {child_type}: it is a {parent_type}, and a \
                 parent is one level above its child in the issue hierarchy (a task's or a \
                 story's is an epic)"
            );
        }
    }
    Ok(())
}

/// Refuses a standard issue of a company-managed project under an epic of
/// another project that is team-managed, as Jira does: "Issues with this Issue
/// Type must be created in the same project as the parent"
/// (rust-works/jiraiya#705).
///
/// Run after [`check_under`], which this adds to for the one case it cannot
/// tell from the types. Reads the two projects only for a standard issue under
/// an epic of another project, and refuses only what was seen refused: an
/// issue of a team-managed project, and an epic of a company-managed one, are
/// left to Jira.
///
/// # Errors
///
/// As above, or when a project cannot be read.
async fn check_epic_project(
    client: &AtlassianClient,
    child: &JiraIssueType,
    project: &str,
    parent: &ParentIssue,
) -> Result<()> {
    if child.hierarchy_level != Some(STANDARD_LEVEL)
        || parent.level != Some(STANDARD_LEVEL + 1)
        || parent.project.eq_ignore_ascii_case(project)
    {
        return Ok(());
    }
    let theirs = read_parents_project(client, &parent.project, &parent.name).await?;
    if theirs.style.as_deref() != Some(TEAM_MANAGED) {
        return Ok(());
    }
    // A project key is upper case, and Jira finds no project by another.
    let own = read_parents_project(client, &project.to_ascii_uppercase(), &parent.name).await?;
    // One project named two ways, as by its ID or a former key.
    if own.id == theirs.id || own.style.as_deref() != Some(COMPANY_MANAGED) {
        return Ok(());
    }
    bail!(
        "{} cannot be the parent of a {} in project {}: it is an epic of the team-managed \
         project {}, and Jira refuses such a parent to an issue of a company-managed project, \
         which it says must be in the parent's project",
        parent.name,
        child.name,
        own.key,
        theirs.key
    )
}

/// Reads `project`, to tell whether the parent `parent` can be given to an
/// issue; a failure is no refusal of the parent ([`ParentUnread`]).
async fn read_parents_project(
    client: &AtlassianClient,
    project: &str,
    parent: &str,
) -> Result<JiraProjectDetails> {
    client.get_project(project).await.map_err(|err| {
        err.context(format!("Failed to read project {project}"))
            .context(ParentUnread {
                parent: parent.to_string(),
                failed: "check",
            })
    })
}

/// Refuses a new `child` without a parent when it is a sub-task.
///
/// # Errors
///
/// When `child` is a sub-task type.
pub fn check_without_parent(child: &JiraIssueType) -> Result<()> {
    if child.subtask {
        let child_type = &child.name;
        bail!(
            "{child_type} is a sub-task type, and a new {child_type} needs a parent, but none \
             would be sent: give its key with `--set-field parent=<KEY>` (MCP: `custom_fields`) \
             or as a document's `parent:`, which is left out when the create screen has no \
             parent field"
        );
    }
    Ok(())
}

/// Refuses a new issue that Jira would refuse for its type or its parent.
///
/// `issue_type` must be among `types`, those that can be created in `project`,
/// and `parent`, the `parent` field as it is to be sent, must be one an issue
/// of that type can be created under there. A sub-task needs one. Reads the
/// parent, and the two projects for a standard issue under an epic of another.
///
/// # Errors
///
/// As above, or when the parent cannot be read.
pub async fn check_new_issue(
    client: &AtlassianClient,
    types: &[JiraIssueType],
    project: &str,
    issue_type: &str,
    parent: Option<&Value>,
) -> Result<()> {
    let child = find_issue_type(types, project, issue_type)?;
    let Some(parent) = parent.filter(|value| !value.is_null()) else {
        return check_without_parent(child);
    };
    check_parent_value(parent)?;
    // A shape that names no issue is left for Jira to judge.
    let Some(reference) = parent_reference(parent) else {
        return Ok(());
    };
    let parent = ParentIssue::read(client, reference).await?;
    check_under(child, project, &parent)?;
    check_epic_project(client, child, project, &parent).await
}

/// Refuses a new parent for the existing issue `key` where Jira would.
///
/// For the dry run of an edit: refused are a parent that does not exist or
/// cannot be read, the issue itself, one its type cannot be put under
/// ([`check_under`]), and an epic of a team-managed project for a standard
/// issue of a company-managed one.
///
/// `parent` is the `parent` field value to be sent, in API shape, and
/// `new_type` the `issuetype` value sent with it, if any, whose type is then the
/// one checked. A removal, a shape that names no issue and the parent the issue
/// already has are not checked.
///
/// # Errors
///
/// As above, or when `key`, the parent or the project's issue types cannot be
/// read.
pub async fn check_changed_parent(
    client: &AtlassianClient,
    key: &str,
    parent: &Value,
    new_type: Option<&Value>,
) -> Result<()> {
    check_parent_value(parent)?;
    let Some(reference) = parent_reference(parent) else {
        return Ok(());
    };
    let place = read_edited(client, key).await?;
    let held = |name: &str| {
        place.parent.as_ref().is_some_and(|held| {
            held.key.eq_ignore_ascii_case(name) || held.id.as_deref() == Some(name)
        })
    };
    if held(reference) {
        return Ok(());
    }
    let parent = ParentIssue::read(client, reference).await?;
    // The parent it has, named otherwise: by the key it had before a move.
    if held(&parent.name) {
        return Ok(());
    }
    let key = &place.key;
    if parent.name.eq_ignore_ascii_case(key) {
        bail!("{key} cannot be its own parent");
    }
    let project = project_of(place.project.as_deref(), key);
    let child = edited_type(client, &project, &place, new_type).await?;
    check_under(&child, &project, &parent)?;
    check_epic_project(client, &child, &project, &parent).await
}

/// Refuses the parent a bulk move of the issues `moved` (keys) names for them,
/// as issues of type `child` in `project`, where Jira would
/// (rust-works/jiraiya#741).
///
/// Refused are a parent that does not exist or cannot be read, one of the
/// issues moved, one the type cannot be put under ([`check_under`]: among
/// others, a sub-task goes under a standard issue of `project`), and an epic of
/// a team-managed project for a standard issue of a company-managed one. A move
/// of a standard issue under another project's epic is otherwise left to Jira,
/// which was seen to refuse no other such pairing.
///
/// # Errors
///
/// As above, or when the parent, or a project it takes to judge it, cannot be
/// read.
pub async fn check_move_destination(
    client: &AtlassianClient,
    child: &ProjectIssueType,
    project: &str,
    parent: &str,
    moved: &[String],
) -> Result<()> {
    check_parent_url(parent)?;
    let parent = ParentIssue::read(client, parent).await?;
    if moved
        .iter()
        .any(|key| key.eq_ignore_ascii_case(&parent.name))
    {
        bail!(
            "{} is one of the issues moved, and cannot be their parent",
            parent.name
        );
    }
    let child = JiraIssueType {
        id: child.id.clone(),
        name: child.name.clone(),
        subtask: child.subtask,
        hierarchy_level: child.hierarchy_level,
        description: None,
    };
    // The move may name the project by its ID or a former key, and
    // [`check_under`] compares a sub-task's by key.
    let mut project = project.to_string();
    if child.subtask && !parent.project.eq_ignore_ascii_case(&project) {
        project = read_parents_project(client, &project.to_ascii_uppercase(), &parent.name)
            .await?
            .key;
    }
    check_under(&child, &project, &parent)?;
    check_epic_project(client, &child, &project, &parent).await
}

/// Refuses removing the parent of `key` when it is a sub-task, which must have
/// one, for the dry run of a removal that no edit screen is read for.
///
/// # Errors
///
/// When `key` is a sub-task, or cannot be read.
pub async fn check_parent_removal(client: &AtlassianClient, key: &str) -> Result<()> {
    let place = read_edited(client, key).await?;
    if place.subtask {
        bail!(
            "{} is a sub-task ({}), and a sub-task's parent cannot be removed: give another \
             parent, or convert the issue with `jira move` (MCP: `jira_move`)",
            place.key,
            place.issue_type
        );
    }
    Ok(())
}

/// Reads where `key`, an issue whose parent is to be edited, stands.
async fn read_edited(client: &AtlassianClient, key: &str) -> Result<JiraIssuePlace> {
    client
        .get_issue_place(key)
        .await
        .with_context(|| format!("Failed to read {key}, to check the change of its parent"))
}

/// The type an issue standing at `place`, in `project`, has once `new_type`, an
/// `issuetype` field value in API shape, is applied to it: the one the project
/// lists by that name or ID, or else the type it has.
async fn edited_type(
    client: &AtlassianClient,
    project: &str,
    place: &JiraIssuePlace,
    new_type: Option<&Value>,
) -> Result<JiraIssueType> {
    if let Some(requested) = new_type {
        let types = read_types_of(client, project).await?;
        if let Some(found) = requested_type(&types, requested) {
            return Ok(found.clone());
        }
    }
    Ok(JiraIssueType {
        id: String::new(),
        name: place.issue_type.clone(),
        subtask: place.subtask,
        hierarchy_level: place.hierarchy_level,
        description: None,
    })
}

/// The type of `types` that `requested`, an `issuetype` field value in API
/// shape (`{"name"}` or `{"id"}`) or a type name, names.
fn requested_type<'a>(types: &'a [JiraIssueType], requested: &Value) -> Option<&'a JiraIssueType> {
    let text = |name: &str| requested.get(name).and_then(Value::as_str);
    match requested.as_str().or_else(|| text("name")) {
        Some(name) => by_name(types, name),
        None => text("id").and_then(|id| types.iter().find(|t| t.id == id)),
    }
}

/// The issue types of `project`, as its details list them.
async fn read_types_of(client: &AtlassianClient, project: &str) -> Result<Vec<JiraIssueType>> {
    Ok(client
        .get_project(project)
        .await
        .with_context(|| {
            format!("Failed to read the issue types of project {project}, to check the type")
        })?
        .issue_types)
}

/// The key of the project of issue `key`: `project`, as Jira reports it, or
/// else the part of the key before its number.
fn project_of(project: Option<&str>, key: &str) -> String {
    project
        .or_else(|| key.rsplit_once('-').map(|(project, _)| project))
        .unwrap_or_default()
        .to_string()
}

/// The issue types that can be created in `project`.
///
/// # Errors
///
/// When they cannot be read.
pub async fn project_types(client: &AtlassianClient, project: &str) -> Result<Vec<JiraIssueType>> {
    client
        .get_project_issue_types(project)
        .await
        .with_context(|| {
            format!("Failed to read the issue types of project {project}, to check the type")
        })
}

/// Checks an `issuetype` among `fields`, values in API shape that were
/// supplied for the edit of `key`: a change that takes a move is refused. Reads
/// the issue and its project only when there is one.
///
/// # Errors
///
/// As above, or when the issue or its project cannot be read.
pub async fn check_explicit_type(
    client: &AtlassianClient,
    key: &str,
    fields: &BTreeMap<String, Value>,
) -> Result<()> {
    let Some(requested) = fields.get("issuetype") else {
        return Ok(());
    };
    // Refused here as the write would be, rather than by the read.
    client.require_jira_cloud("Editing a Jira issue", ServerDcGap::RichText)?;
    let current = client.get_issue(key).await?;
    let Some(held) = current.issue_type.as_deref() else {
        return Ok(());
    };
    match TypeChange::read(client, &current.key, held).await? {
        Some(change) => change.check(requested),
        None => Ok(()),
    }
}

/// A change to the type of an existing issue.
///
/// It holds the types of the issue's project, which say which are sub-task
/// types. Jira does not change an issue from a sub-task type to a standard one,
/// or back, by an edit, though its edit screen may offer to; a move does.
#[derive(Debug)]
pub struct TypeChange {
    key: String,
    project: String,
    current: String,
    subtask: bool,
    types: Vec<JiraIssueType>,
}

impl TypeChange {
    /// Reads the types of the project of issue `key`, whose type is `current`.
    /// `None` when the project does not list that type, so that whether it is a
    /// sub-task type is not known.
    ///
    /// # Errors
    ///
    /// When the project cannot be read.
    pub async fn read(client: &AtlassianClient, key: &str, current: &str) -> Result<Option<Self>> {
        let project = key.rsplit_once('-').map_or(key, |(project, _)| project);
        let types = read_types_of(client, project).await?;
        let Some(subtask) = by_name(&types, current).map(|t| t.subtask) else {
            return Ok(None);
        };
        Ok(Some(Self {
            key: key.to_string(),
            project: project.to_string(),
            current: current.to_string(),
            subtask,
            types,
        }))
    }

    /// Whether the issue is a sub-task.
    #[must_use]
    pub fn is_subtask(&self) -> bool {
        self.subtask
    }

    /// Whether changing to the type named `name` may be done by an edit, as
    /// far as sub-task types go. A name the project does not list may be.
    #[must_use]
    pub fn keeps_kind(&self, name: &str) -> bool {
        by_name(&self.types, name).is_none_or(|t| t.subtask == self.subtask)
    }

    /// Refuses changing to `requested`, an `issuetype` field value in API shape
    /// (`{"name"}` or `{"id"}`) or a type name, when that takes a move.
    ///
    /// # Errors
    ///
    /// When it would make a sub-task a standard issue, or the reverse.
    pub fn check(&self, requested: &Value) -> Result<()> {
        let found = requested_type(&self.types, requested);
        let Some(wanted) = found.filter(|t| t.subtask != self.subtask) else {
            return Ok(());
        };
        let Self {
            key,
            project,
            current,
            ..
        } = self;
        let name = &wanted.name;
        let parent = if wanted.subtask {
            " --parent <KEY>"
        } else {
            ""
        };
        let (is, becomes) = if self.subtask {
            ("a sub-task type", "a standard issue type")
        } else {
            ("a standard issue type", "a sub-task type")
        };
        bail!(
            "{key} is a {current}, {is}, and Jira does not make it a {name}, {becomes}, by an \
             edit: convert it with `jira move {key} --project {project} --type \
             {}{parent}` (MCP: `jira_move`)",
            shell_word(name)
        )
    }
}

/// `word` as it can be typed in a command line.
fn shell_word(word: &str) -> String {
    if word.contains(char::is_whitespace) {
        format!("\"{word}\"")
    } else {
        word.to_string()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_types::EditMetaField;
    use crate::test_support::{
        mount_issue_place, mount_issue_place_under, mount_issue_types, mount_project_types,
    };
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap()
    }

    fn issue_type(name: &str, subtask: bool, level: Option<i32>) -> JiraIssueType {
        JiraIssueType {
            id: name.to_lowercase(),
            name: name.to_string(),
            subtask,
            hierarchy_level: level,
            description: None,
        }
    }

    fn parent(project: &str, name: &str, subtask: bool, level: Option<i32>) -> ParentIssue {
        ParentIssue {
            name: format!("{project}-1"),
            project: project.to_string(),
            issue_type: name.to_string(),
            subtask,
            level,
        }
    }

    /// Reads the types of `project` and checks a new issue of them, as the
    /// create dry runs do.
    async fn checked(
        client: &AtlassianClient,
        project: &str,
        issue_type: &str,
        fields: &BTreeMap<String, Value>,
    ) -> Result<()> {
        let types = project_types(client, project).await?;
        check_new_issue(client, &types, project, issue_type, fields.get("parent")).await
    }

    #[test]
    fn a_parent_url_is_refused_naming_its_key() {
        check_parent_text("PROJ-1").unwrap();
        // An empty one removes the parent.
        check_parent_text("").unwrap();
        let err = check_parent_text("10001").unwrap_err().to_string();
        assert!(
            err.starts_with("`parent` takes an issue key, not an issue ID (10001)"),
            "{err}"
        );
        let err = check_parent_text("https://example.atlassian.net/browse/PROJ-1")
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "`parent` takes an issue key, not a URL \
             (https://example.atlassian.net/browse/PROJ-1): give PROJ-1"
        );
        let err = check_parent_text("https://example.atlassian.net/nothing")
            .unwrap_err()
            .to_string();
        assert!(
            err.ends_with("(https://example.atlassian.net/nothing)"),
            "{err}"
        );
    }

    #[test]
    fn an_explicit_parent_replaces_the_documents_before_anything_is_read() {
        let url = "https://example.atlassian.net/browse/PROJ-1";
        let set =
            |name: &str, value: serde_norway::Value| BTreeMap::from([(name.to_string(), value)]);
        check_parent_input(None, &BTreeMap::new()).unwrap();
        check_parent_input(Some("PROJ-1"), &set("summary", url.into())).unwrap();
        check_parent_input(Some(url), &set("parent", "PROJ-2".into())).unwrap();
        // A value that is not text is left for the screen to judge.
        check_parent_input(Some(url), &set("parent", serde_norway::Value::Null)).unwrap();
        for result in [
            check_parent_input(Some(url), &BTreeMap::new()),
            check_parent_input(None, &set("Parent", format!(" {url} ").into())),
        ] {
            let err = result.unwrap_err().to_string();
            assert!(err.contains("not a URL"), "{err}");
        }
    }

    #[test]
    fn an_explicit_parent_must_be_a_key_and_a_required_one_stays() {
        let screen = |required| EditMeta {
            fields: BTreeMap::from([(
                "parent".to_string(),
                EditMetaField {
                    name: "Parent".to_string(),
                    schema: crate::atlassian::jira_types::EditMetaSchema::default(),
                    allowed_values: Vec::new(),
                    allowed_options: Vec::new(),
                    cascading_options: Vec::new(),
                    required,
                    has_default: false,
                },
            )]),
        };
        let fields = |value: Value| BTreeMap::from([("parent".to_string(), value)]);
        let url = "https://example.atlassian.net/browse/PROJ-1";

        check_explicit_parent("PROJ-2", &BTreeMap::new(), Some(&screen(true))).unwrap();
        check_explicit_parent("PROJ-2", &fields(Value::Null), Some(&screen(false))).unwrap();
        check_explicit_parent("PROJ-2", &fields(Value::Null), None).unwrap();
        check_explicit_parent("PROJ-2", &fields(json!({"key": "PROJ-1"})), None).unwrap();
        check_explicit_parent("PROJ-2", &fields(json!({})), None).unwrap();
        let err = check_explicit_parent("PROJ-2", &fields(Value::Null), Some(&screen(true)))
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("`parent` is required on PROJ-2's edit screen"),
            "{err}"
        );
        for value in [json!(url), json!({"key": url})] {
            let err = check_explicit_parent("PROJ-2", &fields(value), None)
                .unwrap_err()
                .to_string();
            assert!(err.contains("not a URL"), "{err}");
        }
    }

    #[test]
    fn an_issue_type_is_found_exactly_then_in_any_case() {
        let types = [
            issue_type("task", false, None),
            issue_type("Task", false, None),
            issue_type("Sub-task", true, None),
        ];
        assert_eq!(find_issue_type(&types, "P", "Task").unwrap().name, "Task");
        assert_eq!(
            find_issue_type(&types, "P", "sub-TASK").unwrap().name,
            "Sub-task"
        );
        assert_eq!(
            find_issue_type(&types, "P", "Subtask")
                .unwrap_err()
                .to_string(),
            "Issue type \"Subtask\" not found in project P; the issue types you may create there \
             are: task, Task, Sub-task"
        );
        assert_eq!(
            find_issue_type(&[], "P", "Task").unwrap_err().to_string(),
            "Issue type \"Task\" not found: project P has no issue types you may create"
        );
    }

    #[test]
    fn only_a_parent_jira_takes_is_allowed() {
        let epic = issue_type("Epic", false, Some(1));
        let task = issue_type("Task", false, Some(0));
        let sub = issue_type("Sub-task", true, Some(-1));
        for (child, parent, refused) in [
            (&sub, parent("P", "Task", false, Some(0)), None),
            (&sub, parent("p", "Task", false, None), None),
            (&task, parent("P", "Epic", false, Some(1)), None),
            // A standard issue's epic may be in another project.
            (&task, parent("Q", "Epic", false, Some(1)), None),
            // Without levels nothing but a sub-task parent is refused.
            (
                &issue_type("Task", false, None),
                parent("P", "Task", false, Some(0)),
                None,
            ),
            (&task, parent("P", "Task", false, None), None),
            (
                &sub,
                parent("P", "Sub-task", true, Some(-1)),
                Some("a sub-task cannot be a parent"),
            ),
            (
                &task,
                parent("P", "Sub-task", true, None),
                Some("a sub-task cannot be a parent"),
            ),
            (
                &sub,
                parent("P", "Epic", false, Some(1)),
                Some("a sub-task's parent is a standard issue"),
            ),
            (
                &sub,
                parent("Q", "Task", false, Some(0)),
                Some("in its parent's project, which is Q"),
            ),
            (
                &task,
                parent("P", "Task", false, Some(0)),
                Some("one level above its child"),
            ),
            (
                &epic,
                parent("P", "Epic", false, Some(1)),
                Some("one level above its child"),
            ),
        ] {
            let result = check_under(child, "P", &parent);
            match refused {
                None => result.unwrap(),
                Some(why) => {
                    let err = result.unwrap_err().to_string();
                    assert!(err.contains(why), "{} under {parent:?}: {err}", child.name);
                }
            }
        }
    }

    #[test]
    fn only_a_standard_issue_holds_subtasks() {
        assert!(holds_subtasks(&issue_type("Task", false, Some(0))));
        assert!(holds_subtasks(&issue_type("Task", false, None)));
        assert!(!holds_subtasks(&issue_type("Epic", false, Some(1))));
        assert!(!holds_subtasks(&issue_type("Sub-task", true, None)));
    }

    #[tokio::test]
    async fn a_new_issue_is_checked_for_its_type_and_parent() {
        let server = MockServer::start().await;
        mount_issue_types(&server, "PROJ").await;
        mount_issue_place(&server, "PROJ-1", "Task").await;
        mount_issue_place(&server, "PROJ-2", "Sub-task").await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-9"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-8"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let client = client(&server);

        for (issue_type, parent, refused) in [
            ("Task", None, None),
            ("task", Some(Value::Null), None),
            ("Sub-task", Some(json!({"key": "PROJ-1"})), None),
            // A shape that names no issue is left to Jira.
            ("Sub-task", Some(json!({"data": 1})), None),
            ("Sub-task", None, Some("a new Sub-task needs a parent")),
            (
                "Sub-task",
                Some(Value::Null),
                Some("a new Sub-task needs a parent"),
            ),
            (
                "Subtask",
                None,
                Some("Issue type \"Subtask\" not found in project PROJ"),
            ),
            (
                "Sub-task",
                Some(json!({"key": "PROJ-2"})),
                Some("PROJ-2 is a sub-task"),
            ),
            (
                "Task",
                Some(json!({"key": "PROJ-1"})),
                Some("one level above its child"),
            ),
            (
                "Sub-task",
                Some(json!({"key": "PROJ-9"})),
                Some("the parent PROJ-9 does not exist"),
            ),
            (
                "Sub-task",
                Some(json!({"id": "PROJ-8"})),
                Some("Failed to read the parent PROJ-8"),
            ),
            (
                "Sub-task",
                Some(json!({"key": "https://example.atlassian.net/browse/PROJ-1"})),
                Some("not a URL"),
            ),
        ] {
            let fields = parent
                .clone()
                .map(|parent| BTreeMap::from([("parent".to_string(), parent)]))
                .unwrap_or_default();
            let result = checked(&client, "PROJ", issue_type, &fields).await;
            match refused {
                None => result.unwrap(),
                Some(why) => {
                    let err = format!("{:#}", result.unwrap_err());
                    assert!(err.contains(why), "{issue_type} {parent:?}: {err}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_parent_read_without_its_project_is_placed_by_its_key() {
        let server = MockServer::start().await;
        mount_issue_types(&server, "OTHER").await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "key": "PROJ-7",
                "fields": {"issuetype": {"name": "Task", "subtask": false, "hierarchyLevel": 0}}
            })))
            .mount(&server)
            .await;
        let fields = BTreeMap::from([("parent".to_string(), json!({"key": "PROJ-7"}))]);

        let err = checked(&client(&server), "OTHER", "Sub-task", &fields)
            .await
            .unwrap_err()
            .to_string();

        assert!(err.ends_with("which is PROJ"), "{err}");
    }

    #[tokio::test]
    async fn an_unread_project_is_an_error_for_a_type_change() {
        let server = MockServer::start().await;

        let err = TypeChange::read(&client(&server), "PROJ-1", "Task")
            .await
            .unwrap_err();

        assert!(
            err.to_string()
                .starts_with("Failed to read the issue types of project PROJ"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn unread_issue_types_are_an_error() {
        let server = MockServer::start().await;

        let err = checked(&client(&server), "PROJ", "Task", &BTreeMap::new())
            .await
            .unwrap_err();

        assert!(
            err.to_string()
                .starts_with("Failed to read the issue types of project PROJ"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_type_change_between_subtask_and_standard_takes_a_move() {
        let server = MockServer::start().await;
        mount_project_types(&server, "PROJ").await;
        let client = client(&server);

        let sub = TypeChange::read(&client, "PROJ-2", "Sub-task")
            .await
            .unwrap()
            .unwrap();
        assert!(sub.is_subtask());
        assert!(!sub.keeps_kind("task"));
        assert!(sub.keeps_kind("Sub-task"));
        assert!(sub.keeps_kind("Unlisted"));
        sub.check(&json!("Unlisted")).unwrap();
        sub.check(&json!({"name": "sub-task"})).unwrap();
        sub.check(&json!({})).unwrap();
        // The mocked types have IDs counting from 1: Task is 2.
        for requested in [json!("task"), json!({"name": "Task"}), json!({"id": "2"})] {
            assert_eq!(
                sub.check(&requested).unwrap_err().to_string(),
                "PROJ-2 is a Sub-task, a sub-task type, and Jira does not make it a Task, a \
                 standard issue type, by an edit: convert it with `jira move PROJ-2 --project \
                 PROJ --type Task` (MCP: `jira_move`)",
                "{requested}"
            );
        }

        let task = TypeChange::read(&client, "PROJ-1", "Task")
            .await
            .unwrap()
            .unwrap();
        task.check(&json!("Story")).unwrap();
        let err = task.check(&json!("Sub-task")).unwrap_err().to_string();
        assert!(
            err.contains("`jira move PROJ-1 --project PROJ --type Sub-task --parent <KEY>`"),
            "{err}"
        );

        // A type the project does not list says nothing about the issue.
        assert!(TypeChange::read(&client, "PROJ-1", "Gone")
            .await
            .unwrap()
            .is_none());
    }

    #[test]
    fn a_type_name_with_a_space_is_quoted_in_the_command() {
        assert_eq!(shell_word("Task"), "Task");
        assert_eq!(shell_word("New Feature"), "\"New Feature\"");
    }

    #[tokio::test]
    async fn an_explicit_type_is_checked_against_the_issue() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "key": "PROJ-2", "fields": {"summary": "Sub", "issuetype": {"name": "Sub-task"}}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-3"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "key": "PROJ-3", "fields": {"summary": "No type"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-4"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "key": "PROJ-4", "fields": {"summary": "Gone", "issuetype": {"name": "Gone"}}
            })))
            .mount(&server)
            .await;
        mount_project_types(&server, "PROJ").await;
        let client = client(&server);
        let fields = BTreeMap::from([("issuetype".to_string(), json!({"name": "Task"}))]);

        // Without an issue type nothing is read.
        check_explicit_type(&client, "PROJ-2", &BTreeMap::new())
            .await
            .unwrap();
        assert!(server.received_requests().await.unwrap().is_empty());
        let err = check_explicit_type(&client, "PROJ-2", &fields)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("jira move PROJ-2"), "{err}");
        for key in ["PROJ-3", "PROJ-4"] {
            check_explicit_type(&client, key, &fields).await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_changed_parent_must_exist_and_be_able_to_hold_the_issue() {
        // Issue rust-works/jiraiya#674.
        let server = MockServer::start().await;
        mount_project_types(&server, "PROJ").await;
        mount_issue_place(&server, "PROJ-1", "Task").await;
        mount_issue_place_under(&server, "PROJ-2", "Sub-task", Some(("PROJ-1", "101"))).await;
        mount_issue_place(&server, "PROJ-3", "Epic").await;
        mount_issue_place(&server, "PROJ-4", "Story").await;
        mount_issue_place(&server, "PROJ-5", "Sub-task").await;
        mount_issue_place(&server, "OTHER-1", "Task").await;
        // `PROJ-8` cannot be read, so its parent is not looked at again.
        mount_issue_place_under(&server, "PROJ-6", "Sub-task", Some(("PROJ-8", "108"))).await;
        // `PROJ-1` by the key it had before a move.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/OLD-7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "key": "PROJ-1",
                "fields": {"issuetype": {"name": "Task", "subtask": false, "hierarchyLevel": 0}}
            })))
            .mount(&server)
            .await;
        for missing in ["PROJ-8", "PROJ-9"] {
            Mock::given(method("GET"))
                .and(path(format!("/rest/api/3/issue/{missing}")))
                .respond_with(ResponseTemplate::new(404))
                .mount(&server)
                .await;
        }
        let client = client(&server);
        let key = |key: &str| json!({ "key": key });

        for (child, parent, new_type, refused) in [
            ("PROJ-1", key("PROJ-3"), None, None),
            ("PROJ-1", json!({"id": "PROJ-3"}), None, None),
            ("PROJ-2", key("PROJ-4"), None, None),
            // The parent it has, however it is named.
            ("PROJ-2", key("proj-1"), None, None),
            ("PROJ-2", json!({"id": "101"}), None, None),
            ("PROJ-2", key("OLD-7"), None, None),
            ("PROJ-6", key("PROJ-8"), None, None),
            // A removal, and a shape that names no issue, are not looked at.
            ("PROJ-9", Value::Null, None, None),
            ("PROJ-9", json!({"data": 1}), None, None),
            (
                "PROJ-1",
                key("PROJ-9"),
                None,
                Some("the parent PROJ-9 does not exist"),
            ),
            (
                "PROJ-1",
                key("PROJ-4"),
                None,
                Some("one level above its child"),
            ),
            ("PROJ-1", key("PROJ-5"), None, Some("PROJ-5 is a sub-task")),
            (
                "PROJ-1",
                key("PROJ-1"),
                None,
                Some("PROJ-1 cannot be its own parent"),
            ),
            (
                "PROJ-2",
                key("PROJ-3"),
                None,
                Some("a sub-task's parent is a standard issue"),
            ),
            (
                "PROJ-2",
                key("OTHER-1"),
                None,
                Some("is in its parent's project, which is OTHER"),
            ),
            (
                "PROJ-9",
                key("PROJ-3"),
                None,
                Some("Failed to read PROJ-9, to check"),
            ),
            ("PROJ-1", key("10001"), None, Some("not an issue ID")),
            (
                "PROJ-1",
                key("https://example.atlassian.net/browse/PROJ-3"),
                None,
                Some("not a URL"),
            ),
            (
                "PROJ-1",
                json!("PROJ-3"),
                None,
                Some("takes an object, not text: give {\"key\": \"PROJ-3\"}"),
            ),
            (
                "PROJ-1",
                json!(""),
                None,
                Some("takes an object, not text: give null to remove the parent"),
            ),
            // The type sent with the parent is the one checked.
            (
                "PROJ-1",
                key("PROJ-3"),
                Some(json!({"name": "epic"})),
                Some("cannot be the parent of a Epic"),
            ),
            (
                "PROJ-1",
                key("PROJ-3"),
                Some(json!({"name": "story"})),
                None,
            ),
            ("PROJ-1", key("PROJ-3"), Some(json!({"id": "3"})), None),
            // One the project does not list leaves the issue's own.
            (
                "PROJ-1",
                key("PROJ-3"),
                Some(json!({"name": "Chore"})),
                None,
            ),
        ] {
            let result = check_changed_parent(&client, child, &parent, new_type.as_ref()).await;
            match refused {
                None => result.unwrap(),
                Some(why) => {
                    let err = format!("{:#}", result.unwrap_err());
                    assert!(err.contains(why), "{child} {parent}: {err}");
                }
            }
        }
    }

    /// `GET /rest/api/3/project/{key}`, a project of style `style`.
    async fn mount_styled_project(server: &MockServer, key: &str, id: &str, style: &str) {
        Mock::given(method("GET"))
            .and(path(format!("/rest/api/3/project/{key}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": id, "key": key, "name": key, "style": style, "issueTypes": [],
            })))
            .mount(server)
            .await;
    }

    /// Jira refuses a standard issue of a company-managed project an epic of
    /// a team-managed one; the other pairings were not seen, and are left to
    /// it (rust-works/jiraiya#705).
    #[tokio::test]
    async fn a_team_managed_epic_is_refused_to_a_company_managed_projects_issue() {
        let server = MockServer::start().await;
        mount_styled_project(&server, "TEAM", "1", "next-gen").await;
        mount_styled_project(&server, "COMP", "2", "classic").await;
        mount_styled_project(&server, "ALSO", "3", "classic").await;
        mount_styled_project(&server, "SOLO", "4", "next-gen").await;
        // `TEAM` by a former key of it.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/WAS"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "1", "key": "TEAM", "name": "TEAM", "style": "next-gen", "issueTypes": [],
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/GONE"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let client = client(&server);
        let task = issue_type("Task", false, Some(0));
        for (child_project, parent_project, refused) in [
            ("COMP", "TEAM", true),
            ("comp", "TEAM", true),
            ("TEAM", "TEAM", false),
            ("WAS", "TEAM", false),
            ("SOLO", "TEAM", false),
            ("COMP", "ALSO", false),
            ("TEAM", "COMP", false),
        ] {
            let epic = parent(parent_project, "Epic", false, Some(1));
            let result = check_epic_project(&client, &task, child_project, &epic).await;
            if refused {
                let err = result.unwrap_err().to_string();
                assert_eq!(
                    err,
                    "TEAM-1 cannot be the parent of a Task in project COMP: it is an epic of \
                     the team-managed project TEAM, and Jira refuses such a parent to an issue \
                     of a company-managed project, which it says must be in the parent's project"
                );
            } else {
                result.unwrap();
            }
        }

        // A project that cannot be read says nothing against the parent.
        for (child_project, parent_project) in [("COMP", "GONE"), ("GONE", "TEAM")] {
            let epic = parent(parent_project, "Epic", false, Some(1));
            let err = check_epic_project(&client, &task, child_project, &epic)
                .await
                .unwrap_err();
            assert!(err.downcast_ref::<ParentUnread>().is_some(), "{err:#}");
            let err = format!("{err:#}");
            assert!(
                err.starts_with("Failed to check the parent ")
                    && err.contains(": Failed to read project GONE: "),
                "{err}"
            );
        }
    }

    /// Only a standard issue under an epic of another project reads the
    /// projects: an issue or a parent of no known level, as on Server and
    /// Data Center, does not.
    #[tokio::test]
    async fn projects_are_read_only_for_an_epic_of_another_project() {
        let server = MockServer::start().await;
        let client = client(&server);
        for (child, parent) in [
            (
                issue_type("Task", false, None),
                parent("TEAM", "Epic", false, Some(1)),
            ),
            (
                issue_type("Task", false, Some(0)),
                parent("TEAM", "Epic", false, None),
            ),
            (
                issue_type("Epic", false, Some(1)),
                parent("TEAM", "Plan", false, Some(2)),
            ),
            (
                issue_type("Task", false, Some(0)),
                parent("comp", "Epic", false, Some(1)),
            ),
        ] {
            check_epic_project(&client, &child, "COMP", &parent)
                .await
                .unwrap();
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// The create and edit dry runs both make the check.
    #[tokio::test]
    async fn a_new_and_a_changed_parent_are_checked_for_their_project() {
        let server = MockServer::start().await;
        mount_styled_project(&server, "COMP", "2", "classic").await;
        mount_styled_project(&server, "TEAM", "1", "next-gen").await;
        mount_issue_place(&server, "TEAM-3", "Epic").await;
        mount_issue_place(&server, "COMP-1", "Task").await;
        let client = client(&server);
        let types = [issue_type("Task", false, Some(0))];
        let epic = json!({"key": "TEAM-3"});

        let new = check_new_issue(&client, &types, "COMP", "Task", Some(&epic))
            .await
            .unwrap_err();
        let changed = check_changed_parent(&client, "COMP-1", &epic, None)
            .await
            .unwrap_err();
        for err in [new, changed] {
            assert!(
                err.to_string()
                    .starts_with("TEAM-3 cannot be the parent of a Task in project COMP"),
                "{err:#}"
            );
        }
    }

    #[tokio::test]
    async fn only_a_subtasks_parent_cannot_be_removed() {
        let server = MockServer::start().await;
        mount_issue_place(&server, "PROJ-1", "Task").await;
        mount_issue_place(&server, "PROJ-2", "Sub-task").await;
        let client = client(&server);

        check_parent_removal(&client, "PROJ-1").await.unwrap();
        let err = check_parent_removal(&client, "PROJ-2")
            .await
            .unwrap_err()
            .to_string();

        assert!(
            err.starts_with("PROJ-2 is a sub-task (Sub-task), and a sub-task's parent"),
            "{err}"
        );
        let err = check_parent_removal(&client, "PROJ-3")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("Failed to read PROJ-3"), "{err}");
    }

    /// `GET /rest/api/3/issue/{key}`, a parent of a move: `key` of `project`,
    /// at `level` of the hierarchy.
    async fn mount_move_parent(server: &MockServer, key: &str, project: &str, level: i32) {
        let name = match level {
            1 => "Epic",
            0 => "Task",
            _ => "Sub-task",
        };
        Mock::given(method("GET"))
            .and(path(format!("/rest/api/3/issue/{key}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "key": format!("{project}-1"),
                "fields": {
                    "issuetype": {"name": name, "subtask": level < 0, "hierarchyLevel": level},
                    "project": {"key": project},
                },
            })))
            .mount(server)
            .await;
    }

    async fn check_move(
        server: &MockServer,
        level: i32,
        project: &str,
        parent: &str,
        moved: &[&str],
    ) -> Result<()> {
        let child = ProjectIssueType {
            id: "1".to_string(),
            name: "Kind".to_string(),
            subtask: level < 0,
            hierarchy_level: Some(level),
        };
        let moved: Vec<String> = moved.iter().map(|k| (*k).to_string()).collect();
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        check_move_destination(&client, &child, project, parent, &moved).await
    }

    /// rust-works/jiraiya#741: what a bulk move was seen to refuse of its
    /// parent.
    #[tokio::test]
    async fn a_move_refuses_a_parent_jira_would() {
        let server = MockServer::start().await;
        mount_move_parent(&server, "task", "DEST", 0).await;
        mount_move_parent(&server, "epic", "DEST", 1).await;
        mount_move_parent(&server, "sub", "DEST", -1).await;
        mount_move_parent(&server, "other", "ELSE", 0).await;
        mount_styled_project(&server, "DEST", "7", "classic").await;

        check_move(&server, 0, "DEST", "epic", &["P-1"])
            .await
            .unwrap();
        check_move(&server, -1, "dest", "task", &["P-1"])
            .await
            .unwrap();

        for (level, parent, moved, wanted) in [
            (
                1,
                "epic",
                "dest-1",
                "DEST-1 is one of the issues moved, and cannot be their parent",
            ),
            (
                0,
                "task",
                "P-1",
                "DEST-1 cannot be the parent of a Kind: it is a Task",
            ),
            (0, "sub", "P-1", "DEST-1 is a sub-task (Sub-task)"),
            (
                -1,
                "epic",
                "P-1",
                "DEST-1 cannot be the parent of a Kind: it is a Epic",
            ),
            (
                -1,
                "other",
                "P-1",
                "ELSE-1 cannot be the parent of a Kind in project DEST: a sub-task is in its \
                 parent's project, which is ELSE",
            ),
            (
                0,
                "none",
                "P-1",
                "the parent none does not exist, or you cannot see it",
            ),
            (
                0,
                "https://x.example/browse/P-9",
                "P-1",
                "`parent` takes an issue key",
            ),
        ] {
            let err = check_move(&server, level, "DEST", parent, &[moved])
                .await
                .unwrap_err()
                .to_string();
            assert!(err.starts_with(wanted), "{err}");
        }
    }

    /// A destination named by its ID or a former key is the sub-task parent's
    /// own project.
    #[tokio::test]
    async fn a_move_reads_a_destination_named_otherwise_than_the_parents() {
        let server = MockServer::start().await;
        mount_move_parent(&server, "task", "DEST", 0).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "7", "key": "DEST", "name": "Dest", "issueTypes": [],
            })))
            .expect(1)
            .mount(&server)
            .await;
        check_move(&server, -1, "7", "task", &["P-1"])
            .await
            .unwrap();
        let err = check_move(&server, -1, "gone", "task", &["P-1"])
            .await
            .unwrap_err();
        let err = format!("{err:#}");
        assert!(
            err.starts_with("Failed to check the parent DEST-1: Failed to read project GONE"),
            "{err}"
        );
    }

    /// A standard issue's epic of a team-managed project is refused to a
    /// company-managed one, as on create (rust-works/jiraiya#705).
    #[tokio::test]
    async fn a_move_refuses_a_team_managed_epic_for_a_company_managed_project() {
        let server = MockServer::start().await;
        mount_move_parent(&server, "epic", "TEAM", 1).await;
        mount_styled_project(&server, "TEAM", "1", "next-gen").await;
        mount_styled_project(&server, "COMP", "2", "classic").await;
        let err = check_move(&server, 0, "COMP", "epic", &["P-1"])
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("TEAM-1 cannot be the parent of a Kind in project COMP"),
            "{err}"
        );
    }
}
