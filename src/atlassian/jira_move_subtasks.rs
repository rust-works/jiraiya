//! What a bulk move does to the sub-tasks of the issues it selects, which the
//! move's prompt and dry run say before anything is submitted
//! (rust-works/jiraiya#659).
//!
//! They also refuse a selection and a parent that Jira would
//! (rust-works/jiraiya#741).
//!
//! Seen on a Cloud site:
//!
//! - An issue converted to a subtask type takes its sub-tasks along: they end
//!   up under its new parent.
//! - Within a project, sub-tasks stay under an issue that changes type. An
//!   issue converted to an epic is not refused, and its sub-task is afterwards
//!   shown with no parent.
//! - A sub-task that moves to another project gets a new key and a subtask
//!   type of that project, goes to the initial status when the workflow there
//!   lacks its status, and loses its components, fix versions, affected
//!   versions and the values of fields that project does not have. Labels, due
//!   date and priority are kept.
//! - An issue converted to a subtask type in another project is refused when
//!   one of its sub-tasks is in a status the workflow there lacks and Jira
//!   moves the sub-tasks by itself: the status mappings of the selected issues
//!   do not reach them.
//! - When that project requires a field a sub-task leaves empty, Jira refuses
//!   the whole move, and the field mappings of the selected issues do not reach
//!   sub-tasks either.
//! - A move that names both standard issues and sub-tasks is refused, whatever
//!   it moves them to.
//!
//! The caller may choose the type the sub-tasks take in another project, map
//! the statuses its workflow lacks and give values for the fields it requires
//! ([`SubtaskChoices`], rust-works/jiraiya#658, rust-works/jiraiya#742). The
//! sub-tasks are then mapped by name ([`SubtaskMapping`]), in an entry that
//! names no parent: each keeps its own, or, when the issues become sub-tasks,
//! goes under their new parent beside them. Without a status mapping, a
//! sub-task so mapped goes to the initial status when the workflow lacks its
//! own, conversions included. Jira wants the mapping to cover every sub-task of
//! the issues moved: it refuses one that leaves out those of an issue already
//! in the destination.
//!
//! The sub-tasks come from the `subtasks` field of each selected issue, read
//! with `AtlassianClient::read_current_subtasks`: a JQL search misses a
//! sub-task just created.
//!
//! What a move does to the sub-tasks is told, not enforced: a create screen
//! does not prove what Jira will require of a move, and a wrong refusal would
//! block a valid one. Refused are a choice that cannot be applied, and what
//! Jira was seen to refuse of any move: a selection mixing standard issues and
//! sub-tasks, and a parent that [`check_move_destination`] rejects.

use std::collections::BTreeMap;

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::Value;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_bulk::{
    describe_keys, resolve_issue_type, subtask_count, ProjectIssueType, SubtaskMapping,
};
use crate::atlassian::jira_bulk_move::{
    plan_field_mappings, plan_status_mappings, IssueStatus, StatusRaw,
};
use crate::atlassian::jira_bulk_read::field_of;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_hierarchy::check_move_destination;
use crate::atlassian::jira_types::{CreateMetaField, JiraIssueEnvelope, JiraIssueTypeStatuses};
use crate::atlassian::request_url::path_segment;

/// The fields a create screen requires that a moved sub-task needs no value of
/// its own for: the move sets the first three, and every issue has the others.
const ALWAYS_SET: [&str; 5] = ["project", "issuetype", "parent", "summary", "reporter"];

/// The fields whose values belong to one project, and what to call them.
const PROJECT_FIELDS: [(&str, &str); 3] = [
    ("components", "components"),
    ("fixVersions", "fix versions"),
    ("versions", "affected versions"),
];

/// The options that choose for the sub-tasks, as messages name them.
const CHOICES: &str = "`--subtask-type`, `--subtask-status-map` and `--subtask-field` (MCP: \
                       `subtask_type`, `subtask_status_map` and `subtask_fields`)";

/// What the caller chooses for the sub-tasks that leave their project.
#[derive(Debug, Clone, Copy, Default)]
pub struct SubtaskChoices<'a> {
    /// The destination subtask type, by name (any case) or ID.
    pub issue_type: Option<&'a str>,
    /// `FROM=TO` pairs for the statuses that type's workflow lacks.
    pub status_map: &'a [(String, String)],
    /// `NAME=VALUE` values for fields that type requires.
    pub fields: &'a [(String, serde_norway::Value)],
}

impl SubtaskChoices<'_> {
    /// Whether nothing is chosen, which leaves the sub-tasks to Jira.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.issue_type.is_none() && self.status_map.is_empty() && self.fields.is_empty()
    }
}

/// Whether the options that choose for the sub-tasks can be given to a move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choosable {
    /// They can.
    Yes,
    /// Not while it also names issues in the destination already, which have
    /// sub-tasks.
    Alone,
    /// Not at all: the sub-tasks cannot stay sub-tasks.
    No,
}

/// What a move does to the sub-tasks of the issues it selects.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MoveSubtasks {
    /// The keys of the selected issues' sub-tasks, leaving out those that are
    /// selected themselves.
    pub keys: Vec<String>,
    /// Those of them that move: to another project, or under another parent.
    pub moved: Vec<String>,
    /// What happens to them, a sentence or two each.
    pub notes: Vec<String>,
    /// The mapping of those that leave their project, when the caller chose
    /// for them.
    pub mapping: Option<SubtaskMapping>,
}

impl MoveSubtasks {
    /// Names what a move of `selected` moves: `1 issue (P-1)`, or `1 issue
    /// (P-1) and its 2 sub-tasks (P-2, P-3)`. `count` is the selection's own
    /// phrase, e.g. `1 issue`.
    #[must_use]
    pub fn describe_moved(&self, count: &str, selected: &[String]) -> String {
        let issues = format!("{count} ({})", describe_keys(selected));
        if self.moved.is_empty() {
            return issues;
        }
        let their = if selected.len() == 1 { "its" } else { "their" };
        format!(
            "{issues} and {their} {} ({})",
            subtask_count(self.moved.len()),
            describe_keys(&self.moved)
        )
    }
}

/// Where a move takes the issues.
#[derive(Debug, Clone, Copy)]
pub struct MoveDestination<'a> {
    /// The destination project, key or ID, as the move names it.
    pub project: &'a str,
    /// The destination issue type.
    pub issue_type: &'a ProjectIssueType,
    /// Every issue type of the destination project.
    pub types: &'a [ProjectIssueType],
    /// The destination parent, when the move names one.
    pub parent: Option<&'a str>,
}

impl MoveDestination<'_> {
    /// Whether the issues move above the level of a task, as to an epic, where
    /// they cannot have sub-tasks, and so there is nothing to choose for them.
    fn above_tasks(&self) -> bool {
        !self.issue_type.subtask && self.issue_type.hierarchy_level.is_some_and(|l| l > 0)
    }
}

/// A project, as a selected issue's `project` field or the project itself
/// gives it.
#[derive(Debug, Default, Deserialize)]
struct ProjectRaw {
    #[serde(default)]
    id: String,
    #[serde(default)]
    key: String,
}

/// A selected issue's `issuetype` field, as far as it is read.
#[derive(Debug, Deserialize)]
struct TypeRaw {
    #[serde(default)]
    subtask: bool,
}

/// A selected issue's `parent` field, as far as it is read.
#[derive(Debug, Deserialize)]
struct ParentRaw {
    key: String,
}

/// A selected issue, as far as it tells whether Jira takes it in one move with
/// the others.
struct Selected {
    key: String,
    /// Whether it is a sub-task, where Jira says.
    subtask: Option<bool>,
    /// The key of its parent.
    parent: Option<String>,
}

/// A sub-task of a selected issue.
struct Subtask {
    key: String,
    parent: String,
    status: Option<StatusRaw>,
    /// Whether its parent leaves its project, taking it along.
    changes_project: bool,
}

/// `Sub-task P-2` or `Sub-tasks P-2, P-3`, with the verb that goes with it.
struct Named {
    text: String,
    one: bool,
}

impl Named {
    fn new(keys: &[String]) -> Self {
        let one = keys.len() == 1;
        let noun = if one { "Sub-task" } else { "Sub-tasks" };
        Self {
            text: format!("{noun} {}", describe_keys(keys)),
            one,
        }
    }

    fn pick(&self, one: &'static str, many: &'static str) -> &'static str {
        if self.one {
            one
        } else {
            many
        }
    }
}

/// `its parent`, `their parent` or `their parents`, as `subtasks` have them.
fn parents_of(subtasks: &[&Subtask]) -> &'static str {
    match subtasks {
        [_] => "its parent",
        [first, rest @ ..] if rest.iter().all(|s| s.parent == first.parent) => "their parent",
        _ => "their parents",
    }
}

/// Plans the move of the sub-tasks of the issues `selected` (keys or IDs).
///
/// Those that leave their project are mapped as `choices` say and, when
/// `tell`, what a move to `to` does to them is worked out, and a parent `to`
/// names is checked ([`check_move_destination`], which reads it whether or not
/// there are sub-tasks). Of the sub-tasks, nothing more is read when there are
/// none, or when they stay in their project.
///
/// # Errors
///
/// When a request fails; when one of `selected` names no issue the caller can
/// see, since its sub-tasks would go unmentioned; when `selected` holds both
/// standard issues and sub-tasks; and, with `tell`, when Jira would refuse the
/// parent. With `choices`, also when they cannot be applied: the destination
/// type cannot have sub-tasks, not every sub-task of `selected` leaves its
/// project, or there is none, the subtask type cannot be told, a status
/// mapping is not one of the sub-tasks' ([`plan_status_mappings`]), or a value
/// is not one for a field that type requires.
pub async fn plan_move_subtasks(
    client: &AtlassianClient,
    selected: &[String],
    to: MoveDestination<'_>,
    choices: SubtaskChoices<'_>,
    tell: bool,
) -> Result<MoveSubtasks> {
    client.require_jira_cloud("A Jira bulk operation", ServerDcGap::CloudOnly)?;
    if !choices.is_empty() && to.above_tasks() {
        bail!(
            "{CHOICES} are for sub-tasks that stay sub-tasks, which an issue of type \"{}\" \
             cannot have",
            to.issue_type.name
        );
    }
    let subtasks = read_subtasks(client, selected, &to).await?;
    if let (true, Some(parent)) = (tell, to.parent) {
        check_move_destination(client, to.issue_type, to.project, parent, selected).await?;
    }
    let mapping = if choices.is_empty() {
        None
    } else {
        Some(map_subtasks(client, &subtasks, &to, choices).await?)
    };
    if subtasks.is_empty() {
        return Ok(MoveSubtasks::default());
    }
    let converting = to.issue_type.subtask;
    let above_tasks = to.above_tasks();
    let all: Vec<String> = subtasks.iter().map(|s| s.key.clone()).collect();
    let changing: Vec<&Subtask> = subtasks.iter().filter(|s| s.changes_project).collect();
    let changing_keys = keys_of(&changing);

    let mut notes = Vec::new();
    if let (true, Some(parent)) = (converting, to.parent) {
        let named = Named::new(&all);
        notes.push(format!(
            "{} {} under {parent} as well, since a sub-task cannot have sub-tasks of its own.",
            named.text,
            named.pick("moves", "move")
        ));
    } else if above_tasks {
        let named = Named::new(&all);
        notes.push(format!(
            "{} cannot sit under an issue of type \"{}\": Jira does not refuse the move, and \
             can leave {} with no parent.",
            named.text,
            to.issue_type.name,
            named.pick("it", "them")
        ));
    } else {
        let staying: Vec<&Subtask> = subtasks.iter().filter(|s| !s.changes_project).collect();
        if !staying.is_empty() {
            let named = Named::new(&keys_of(&staying));
            notes.push(format!(
                "{} {} under {}.",
                named.text,
                named.pick("stays", "stay"),
                parents_of(&staying)
            ));
        }
        if !changing.is_empty() {
            let named = Named::new(&changing_keys);
            notes.push(format!(
                "{} {} to {} with {}.",
                named.text,
                named.pick("moves", "move"),
                to.project,
                parents_of(&changing)
            ));
        }
    }
    if tell && !changing.is_empty() {
        let choosable = if above_tasks {
            Choosable::No
        } else if changing.len() < subtasks.len() {
            Choosable::Alone
        } else {
            Choosable::Yes
        };
        notes.extend(
            project_change_notes(client, &changing, &to, mapping.as_ref(), choosable).await?,
        );
    }
    let moved = if converting {
        all.clone()
    } else {
        changing_keys
    };
    Ok(MoveSubtasks {
        keys: all,
        moved,
        notes,
        mapping,
    })
}

/// Maps the sub-tasks that leave their project as `choices` say.
async fn map_subtasks(
    client: &AtlassianClient,
    subtasks: &[Subtask],
    to: &MoveDestination<'_>,
    choices: SubtaskChoices<'_>,
) -> Result<SubtaskMapping> {
    let project = to.project;
    let (changing, staying): (Vec<&Subtask>, Vec<&Subtask>) =
        subtasks.iter().partition(|s| s.changes_project);
    if changing.is_empty() {
        bail!(
            "None of the issues has a sub-task that leaves its project for {project}, so \
             {CHOICES} apply to nothing"
        );
    }
    if !staying.is_empty() {
        let named = Named::new(&keys_of(&staying));
        let mut parents: Vec<String> = staying.iter().map(|s| s.parent.clone()).collect();
        parents.dedup();
        bail!(
            "{} {} in {project} with {}, and Jira takes {CHOICES} only when every sub-task of \
             the issues moved leaves its project: move {} in a move of its own, without them",
            named.text,
            named.pick("is already", "are already"),
            parents_of(&staying),
            describe_keys(&parents)
        );
    }
    let keys = keys_of(&changing);
    let issue_type = subtask_type(to, choices.issue_type)?;
    let name = &issue_type.name;
    let statuses = if choices.status_map.is_empty() {
        BTreeMap::new()
    } else {
        map_statuses(client, &changing, project, issue_type, choices.status_map).await?
    };
    let fields = if choices.fields.is_empty() {
        BTreeMap::new()
    } else {
        let meta = client
            .get_project_create_meta(project, name)
            .await
            .with_context(|| {
                format!("Failed to read what project {project} requires of a \"{name}\"")
            })?;
        let fields = plan_field_mappings(choices.fields, &meta.fields)
            .with_context(|| format!("Cannot give the sub-tasks, as \"{name}\", their fields"))?;
        if let Some(id) = ["project", "issuetype", "parent"]
            .into_iter()
            .find(|id| fields.contains_key(*id))
        {
            bail!(
                "Cannot give the sub-tasks a value for `{id}`: the move sets it, taking them to \
                 {project} with their parents, as the type `--subtask-type` (MCP: \
                 `subtask_type`) names"
            );
        }
        fields
    };
    Ok(SubtaskMapping {
        issue_type_id: issue_type.id.clone(),
        keys,
        statuses,
        fields,
    })
}

/// Maps the statuses of the sub-tasks `changing` to those of the workflow
/// `issue_type` has in `project`, as `pairs` say.
async fn map_statuses(
    client: &AtlassianClient,
    changing: &[&Subtask],
    project: &str,
    issue_type: &ProjectIssueType,
    pairs: &[(String, String)],
) -> Result<BTreeMap<String, Vec<String>>> {
    let workflows = client
        .get_project_statuses(project)
        .await
        .context("Failed to read the statuses the sub-tasks can be mapped to")?;
    let Some(workflow) = workflows
        .into_iter()
        .find(|w| w.issue_type_id == issue_type.id)
    else {
        bail!(
            "Project {project} lists no statuses for issue type \"{}\"",
            issue_type.name
        );
    };
    // A status left out would escape the check that each one lacked is mapped.
    let unread: Vec<&Subtask> = changing
        .iter()
        .copied()
        .filter(|s| s.status.is_none())
        .collect();
    if !unread.is_empty() {
        bail!(
            "Cannot map the statuses of the sub-tasks: Jira gave none for {}",
            describe_keys(&keys_of(&unread))
        );
    }
    let current: Vec<IssueStatus> = changing
        .iter()
        .filter_map(|s| {
            s.status.as_ref().map(|status| IssueStatus {
                key: s.key.clone(),
                status_id: status.id.clone(),
                status_name: status.name.clone(),
            })
        })
        .collect();
    plan_status_mappings(
        pairs,
        &current,
        &workflow.statuses,
        project,
        &issue_type.name,
    )
    .with_context(|| {
        format!(
            "Cannot map the statuses of the sub-tasks, as \"{}\"",
            issue_type.name
        )
    })
}

/// The subtask type of the destination `wanted` names, or its only one.
fn subtask_type<'a>(
    to: &MoveDestination<'a>,
    wanted: Option<&str>,
) -> Result<&'a ProjectIssueType> {
    let project = to.project;
    let types: Vec<&ProjectIssueType> = to.types.iter().filter(|t| t.subtask).collect();
    if types.is_empty() {
        bail!("Project {project} has no subtask type for the sub-tasks");
    }
    let Some(wanted) = wanted else {
        let [only] = types.as_slice() else {
            bail!(
                "Project {project} has more than one subtask type ({}): name the sub-tasks' with \
                 `--subtask-type` (MCP: `subtask_type`)",
                quoted_names(&types)
            );
        };
        return Ok(only);
    };
    let found = resolve_issue_type(project, wanted, to.types)?;
    if !found.subtask {
        bail!(
            "\"{}\" is not a subtask type of project {project}, whose subtask types are: {}",
            found.name,
            quoted_names(&types)
        );
    }
    Ok(found)
}

/// `"Sub-task", "Bug task"`.
fn quoted_names(types: &[&ProjectIssueType]) -> String {
    types
        .iter()
        .map(|t| format!("\"{}\"", t.name))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The keys of `subtasks`.
fn keys_of(subtasks: &[&Subtask]) -> Vec<String> {
    subtasks.iter().map(|s| s.key.clone()).collect()
}

/// The sub-tasks of `selected` that are not selected themselves, each marked
/// with whether the move `to` takes it out of its project. A selection Jira
/// takes in no move is refused ([`refuse_mixed_selection`]).
async fn read_subtasks(
    client: &AtlassianClient,
    selected: &[String],
    to: &MoveDestination<'_>,
) -> Result<Vec<Subtask>> {
    let project = to.project;
    // A sub-task that is selected itself moves as the selection says, so the
    // read leaves it out.
    let fields = ["issuetype", "parent", "project"].map(str::to_string);
    let read = client
        .read_current_subtasks(selected, &fields)
        .await
        .context("Failed to read the issues' sub-tasks")?;
    if !read.missing.is_empty() {
        let one = read.missing.len() == 1;
        bail!(
            "Cannot read the sub-tasks of {}: {} not exist or you cannot see {}",
            describe_keys(&read.missing),
            if one { "it does" } else { "they do" },
            if one { "it" } else { "them" }
        );
    }
    let mut issues = read.issues;
    let mut named = Vec::with_capacity(issues.len());
    for (issue, _) in &mut issues {
        let issue_type: Option<TypeRaw> = field_of(issue, "issuetype")?;
        let parent: Option<ParentRaw> = field_of(issue, "parent")?;
        named.push(Selected {
            key: issue.key.clone(),
            subtask: issue_type.map(|t| t.subtask),
            parent: parent.map(|p| p.key),
        });
    }
    refuse_mixed_selection(&named, to)?;
    let mut subtasks = Vec::new();
    let mut destination: Option<String> = None;
    for (mut issue, entries) in issues {
        if entries.is_empty() {
            continue;
        }
        let own: ProjectRaw = field_of(&mut issue, "project")?;
        let mut changes_project = !(own.key.eq_ignore_ascii_case(project) || own.id == project);
        if changes_project {
            // A renamed project still answers to its former key, which none
            // of its issues read as, so the IDs decide.
            let id = match &destination {
                Some(id) => id,
                None => destination.insert(project_id(client, project).await?),
            };
            changes_project = id.is_empty() || *id != own.id;
        }
        subtasks.extend(entries.into_iter().map(|s| Subtask {
            key: s.key,
            parent: issue.key.clone(),
            status: s.fields.status,
            changes_project,
        }));
    }
    Ok(subtasks)
}

/// Refuses a selection that holds both standard issues and sub-tasks, which
/// Jira takes in no move: "Both standard and subtask issue types cannot be
/// part of the same source list" (rust-works/jiraiya#741). The sub-tasks of
/// the issues named are said to go along with them when left out, unless the
/// move `to` takes those where they cannot have any.
fn refuse_mixed_selection(selected: &[Selected], to: &MoveDestination<'_>) -> Result<()> {
    let of_kind = |subtask: bool| -> Vec<&Selected> {
        selected
            .iter()
            .filter(|s| s.subtask == Some(subtask))
            .collect()
    };
    let (subtasks, standard) = (of_kind(true), of_kind(false));
    if subtasks.is_empty() || standard.is_empty() {
        return Ok(());
    }
    let keys =
        |issues: &[&Selected]| -> Vec<String> { issues.iter().map(|s| s.key.clone()).collect() };
    let named = Named::new(&keys(&subtasks));
    let along: Vec<&Selected> = subtasks
        .iter()
        .copied()
        .filter(|s| {
            !to.above_tasks()
                && s.parent
                    .as_ref()
                    .is_some_and(|p| standard.iter().any(|i| i.key.eq_ignore_ascii_case(p)))
        })
        .collect();
    let along = if along.is_empty() {
        String::new()
    } else {
        let along = Named::new(&keys(&along));
        format!(
            " {} {} under an issue also named, and {} along with it when left out.",
            along.text,
            along.pick("is", "are"),
            along.pick("goes", "go")
        )
    };
    bail!(
        "{} cannot move in one move with {}: Jira refuses a move of both standard issues and \
         sub-tasks. Move the two apart.{along} A query leaves sub-tasks out as `(<query>) AND \
         issuetype in standardIssueTypes()`, with any `ORDER BY` after that",
        named.text,
        describe_keys(&keys(&standard))
    )
}

/// The ID of the project `project` names.
async fn project_id(client: &AtlassianClient, project: &str) -> Result<String> {
    let url = client.jira_api_url(&format!(
        "project/{}",
        path_segment("project key", project)?
    ));
    let response = client.get_json(&url).await?;
    let read: ProjectRaw = AtlassianClient::parse_json(
        AtlassianClient::ensure_success(response)
            .await
            .with_context(|| format!("Failed to read project {project}"))?,
        "Failed to parse JIRA project response",
    )
    .await?;
    Ok(read.id)
}

/// What becomes of the sub-tasks that leave their project for `to`'s, as
/// `mapping` maps them, if it does.
async fn project_change_notes(
    client: &AtlassianClient,
    changing: &[&Subtask],
    to: &MoveDestination<'_>,
    mapping: Option<&SubtaskMapping>,
    choosable: Choosable,
) -> Result<Vec<String>> {
    let keys = keys_of(changing);
    let named = Named::new(&keys);
    let project = to.project;
    // Of the subtask types, only a chosen one is of interest.
    let types: Vec<&ProjectIssueType> = to
        .types
        .iter()
        .filter(|t| t.subtask && mapping.is_none_or(|m| m.issue_type_id == t.id))
        .collect();
    let new_keys = named.pick("gets a new key", "get new keys");
    let mut notes = Vec::new();
    match types.as_slice() {
        [] => {
            return Ok(vec![format!(
                "Project {project} has no subtask type for {}, so expect Jira to refuse the move.",
                describe_keys(&keys)
            )]);
        }
        [only] => notes.push(format!(
            "In {project}, {} {new_keys} and the type \"{}\".",
            describe_keys(&keys),
            only.name
        )),
        several => notes.push(format!(
            "In {project}, {} {new_keys} and one of its subtask types ({}). Jira does not say \
             which, so each is described{}.",
            describe_keys(&keys),
            quoted_names(several),
            if choosable == Choosable::Yes {
                "; name one with `--subtask-type` (MCP: `subtask_type`)"
            } else {
                ""
            }
        )),
    }

    let workflows = client
        .get_project_statuses(project)
        .await
        .context("Failed to read the statuses the sub-tasks can keep")?;
    let mut required = Vec::with_capacity(types.len());
    for issue_type in &types {
        let meta = client
            .get_project_create_meta(project, &issue_type.name)
            .await
            .with_context(|| {
                format!(
                    "Failed to read what project {project} requires of a \"{}\"",
                    issue_type.name
                )
            })?;
        required.push(
            meta.fields
                .into_iter()
                .filter(|f| {
                    f.required
                        && f.default_value.is_none()
                        && !ALWAYS_SET.contains(&f.field_id.as_str())
                        && !mapping.is_some_and(|m| m.fields.contains_key(&f.field_id))
                })
                .collect::<Vec<_>>(),
        );
    }
    let mut fields: Vec<String> = PROJECT_FIELDS
        .iter()
        .map(|(id, _)| (*id).to_string())
        .collect();
    for field in required.iter().flatten() {
        if !fields.contains(&field.field_id) {
            fields.push(field.field_id.clone());
        }
    }
    let read = client
        .read_current_issues(&keys, &fields)
        .await
        .context("Failed to read the sub-tasks' fields")?;
    if !read.missing.is_empty() {
        notes.push(format!(
            "Could not read the fields of {}, so the required fields left empty and the \
             components and versions lost are not told for {}.",
            describe_keys(&read.missing),
            if read.missing.len() == 1 {
                "it"
            } else {
                "them"
            }
        ));
    }
    let values = read.issues;

    for (issue_type, required) in types.iter().zip(&required) {
        let prefix = if types.len() > 1 {
            format!("As \"{}\": ", issue_type.name)
        } else {
            String::new()
        };
        if let Some(note) = status_note(changing, &workflows, issue_type, to, mapping, choosable) {
            notes.push(format!("{prefix}{note}"));
        }
        if let Some(note) = required_note(&values, required, issue_type, project, choosable) {
            notes.push(format!("{prefix}{note}"));
        }
    }
    notes.push(cleared_note(&values, project));
    Ok(notes)
}

/// Which of the sub-tasks keep their status as an `issue_type` of `project`,
/// and where the others go, as `mapping` maps them, if it does. `None` when
/// the project lists no workflow for the type.
fn status_note(
    changing: &[&Subtask],
    workflows: &[JiraIssueTypeStatuses],
    issue_type: &ProjectIssueType,
    to: &MoveDestination<'_>,
    mapping: Option<&SubtaskMapping>,
    choosable: Choosable,
) -> Option<String> {
    let project = to.project;
    let workflow = workflows
        .iter()
        .find(|w| w.issue_type_id == issue_type.id)?;
    // The lacking statuses by ID, in the order met, each with who is in it.
    let mut lacking: Vec<(&str, &str, Vec<String>)> = Vec::new();
    for subtask in changing {
        let Some(status) = &subtask.status else {
            continue;
        };
        if workflow.statuses.iter().any(|s| s.id == status.id) {
            continue;
        }
        match lacking.iter_mut().find(|(id, ..)| *id == status.id) {
            Some((.., keys)) => keys.push(subtask.key.clone()),
            None => lacking.push((&status.id, &status.name, vec![subtask.key.clone()])),
        }
    }
    if lacking.is_empty() {
        let named = Named::new(&keys_of(changing));
        return Some(format!(
            "{} {}.",
            named.text,
            named.pick("keeps its status", "keep their statuses")
        ));
    }
    let listed = lacking
        .iter()
        .map(|(_, name, keys)| format!("\"{name}\" ({})", describe_keys(keys)))
        .collect::<Vec<_>>()
        .join(", ");
    let count: usize = lacking.iter().map(|(.., keys)| keys.len()).sum();
    let one = count == 1;
    let lacks = format!(
        "The \"{}\" workflow of {project} lacks {listed}",
        issue_type.name
    );
    if let Some(statuses) = mapping.map(|m| &m.statuses).filter(|s| !s.is_empty()) {
        // Every status the workflow lacks is mapped, or the plan is refused.
        let mapped = lacking
            .iter()
            .filter_map(|(id, name, _)| {
                let (target, _) = statuses
                    .iter()
                    .find(|(_, from)| from.iter().any(|f| f == id))?;
                let target = workflow.statuses.iter().find(|s| s.id == *target)?;
                Some(format!("\"{name}\" to \"{}\"", target.name))
            })
            .collect::<Vec<_>>()
            .join(", ");
        return Some(format!("{lacks}: as mapped, {mapped}."));
    }
    let map = "`--subtask-status-map` (MCP: `subtask_status_map`)";
    let once = if choosable == Choosable::Alone {
        ", once the issues already there are left to a move of their own"
    } else {
        ""
    };
    // Jira refuses this only of sub-tasks it moves by itself: one mapped by
    // name goes to the initial status.
    if to.issue_type.subtask && mapping.is_none() {
        return Some(format!(
            "{lacks}. Expect Jira to refuse the whole move unless {map} maps each such \
             status{once}; `--status-map` (MCP: `status_map`) does not reach sub-tasks."
        ));
    }
    let goes = if one {
        "that sub-task goes"
    } else {
        "those sub-tasks go"
    };
    let instead = if choosable == Choosable::No {
        String::new()
    } else {
        format!(" {map} can choose another{once}.")
    };
    Some(format!(
        "{lacks}: {goes} to its initial status, whatever `--status-map` (MCP: `status_map`) \
         says.{instead}"
    ))
}

/// Whether a field has no value.
fn is_empty(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.trim().is_empty(),
        Some(Value::Array(a)) => a.is_empty(),
        // Unset time tracking is `{}`.
        Some(Value::Object(o)) => o.is_empty(),
        Some(_) => false,
    }
}

/// The sub-tasks whose field `id` has no value, or has one.
fn keys_where(values: &[JiraIssueEnvelope], id: &str, empty: bool) -> Vec<String> {
    values
        .iter()
        .filter(|i| is_empty(i.fields.get(id)) == empty)
        .map(|i| i.key.clone())
        .collect()
}

/// The fields `project` requires of an `issue_type` that some sub-task leaves
/// empty, if any. Components and versions are left empty by the move itself.
fn required_note(
    values: &[JiraIssueEnvelope],
    required: &[CreateMetaField],
    issue_type: &ProjectIssueType,
    project: &str,
    choosable: Choosable,
) -> Option<String> {
    let empty: Vec<String> = required
        .iter()
        .filter_map(|f| {
            let cleared = PROJECT_FIELDS.iter().any(|(id, _)| *id == f.field_id);
            let keys: Vec<String> = if cleared {
                values.iter().map(|i| i.key.clone()).collect()
            } else {
                keys_where(values, &f.field_id, true)
            };
            (!keys.is_empty()).then(|| {
                format!(
                    "\"{}\" ({}; {} on {})",
                    f.name,
                    f.field_id,
                    if cleared {
                        "cleared by the move or empty"
                    } else {
                        "empty"
                    },
                    describe_keys(&keys)
                )
            })
        })
        .collect();
    let expect = match choosable {
        Choosable::Yes => {
            "Expect Jira to refuse the whole move unless `--subtask-field` (MCP: \
             `subtask_fields`) gives each a value; `--field` (MCP: `fields`) values do not reach \
             sub-tasks."
        }
        Choosable::Alone => {
            "Expect Jira to refuse the whole move; `--field` (MCP: `fields`) values do not reach \
             sub-tasks. `--subtask-field` (MCP: `subtask_fields`) can give each a value once the \
             issues already there are left to a move of their own."
        }
        Choosable::No => {
            "Expect Jira to refuse the whole move; field values given for the move do not reach \
             sub-tasks."
        }
    };
    (!empty.is_empty()).then(|| {
        format!(
            "{project} requires of a \"{}\" what sub-tasks leave empty: {}. {expect}",
            issue_type.name,
            empty.join(", ")
        )
    })
}

/// What the sub-tasks lose by leaving their project for `project`.
fn cleared_note(values: &[JiraIssueEnvelope], project: &str) -> String {
    let own: Vec<String> = PROJECT_FIELDS
        .iter()
        .filter_map(|(id, name)| {
            let keys = keys_where(values, id, false);
            (!keys.is_empty()).then(|| format!("{name} ({})", describe_keys(&keys)))
        })
        .collect();
    let others = format!("the values of sub-task fields that {project} does not have");
    if own.is_empty() {
        format!("Expect Jira to clear {others}.")
    } else {
        format!(
            "Expect Jira to clear what belongs to the old project: {}; and {others}.",
            own.join(", ")
        )
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{body_json, body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "u@t.com", "tok").unwrap()
    }

    /// A selected issue of project `project`, with the sub-tasks given as
    /// `(key, status ID, status name)`.
    pub(crate) fn parent(
        key: &str,
        project: &str,
        subtasks: &[(&str, &str, &str)],
    ) -> serde_json::Value {
        let subtasks: Vec<_> = subtasks
            .iter()
            .map(|(key, id, name)| {
                json!({"id": format!("9{key}"), "key": key,
                       "fields": {"status": {"id": id, "name": name}}})
            })
            .collect();
        json!({"id": format!("1{key}"), "key": key, "fields": {
            "project": {"id": format!("id-{project}"), "key": project},
            "subtasks": subtasks,
        }})
    }

    /// Answers the read of the selected issues' sub-tasks with `issues`.
    pub(crate) async fn mount_parents(server: &MockServer, issues: Vec<serde_json::Value>) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_partial_json(
                json!({"fields": ["issuetype", "parent", "project", "subtasks"]}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"issues": issues})))
            .mount(server)
            .await;
    }

    /// Answers the read of `key`, a parent a move names, as an issue of
    /// `project` at `level` of the hierarchy.
    pub(crate) async fn mount_place(server: &MockServer, key: &str, project: &str, level: i32) {
        let name = match level {
            1 => "Epic",
            0 => "Task",
            _ => "Sub-task",
        };
        Mock::given(method("GET"))
            .and(path(format!("/rest/api/3/issue/{key}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"key": key, "fields": {
                    "issuetype": {"name": name, "subtask": level < 0, "hierarchyLevel": level},
                    "project": {"key": project},
                }})),
            )
            .mount(server)
            .await;
    }

    /// `GET /rest/api/3/project/DEST`, which a move out of another project
    /// reads the destination's ID from.
    async fn mount_dest_project(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/DEST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"id": "id-DEST", "key": "DEST"})),
            )
            .mount(server)
            .await;
    }

    /// The workflows and create screens of `DEST`'s subtask types, given as
    /// `(type ID, name, status IDs, create screen fields)`.
    async fn mount_destination(
        server: &MockServer,
        types: &[(&str, &str, &[&str], serde_json::Value)],
    ) {
        mount_dest_project(server).await;
        let workflows: Vec<_> = types
            .iter()
            .map(|(id, name, statuses, _)| {
                let statuses: Vec<_> = statuses
                    .iter()
                    .map(|s| json!({"id": s, "name": format!("S{s}")}))
                    .collect();
                json!({"id": id, "name": name, "subtask": true, "statuses": statuses})
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/DEST/statuses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(workflows))
            .mount(server)
            .await;
        let listed: Vec<_> = types
            .iter()
            .map(|(id, name, ..)| json!({"id": id, "name": name, "subtask": true}))
            .collect();
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/createmeta/DEST/issuetypes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "startAt": 0, "maxResults": 100, "total": listed.len(), "issueTypes": listed,
            })))
            .mount(server)
            .await;
        for (id, _, _, fields) in types {
            Mock::given(method("GET"))
                .and(path(format!(
                    "/rest/api/3/issue/createmeta/DEST/issuetypes/{id}"
                )))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "startAt": 0, "maxResults": 100,
                    "total": fields.as_array().unwrap().len(), "fields": fields,
                })))
                .mount(server)
                .await;
        }
    }

    fn field(id: &str, name: &str, required: bool) -> serde_json::Value {
        json!({"fieldId": id, "name": name, "required": required, "schema": {"type": "string"}})
    }

    fn issue_type(id: &str, name: &str, level: i32) -> ProjectIssueType {
        ProjectIssueType {
            id: id.to_string(),
            name: name.to_string(),
            subtask: level < 0,
            hierarchy_level: Some(level),
        }
    }

    /// `DEST`'s issue types: a task, an epic and the subtask types named.
    fn types(subtask_types: &[(&str, &str)]) -> Vec<ProjectIssueType> {
        let mut types = vec![issue_type("1", "Task", 0), issue_type("2", "Epic", 1)];
        types.extend(
            subtask_types
                .iter()
                .map(|(id, name)| issue_type(id, name, -1)),
        );
        types
    }

    fn keys(list: &[&str]) -> Vec<String> {
        list.iter().map(|k| (*k).to_string()).collect()
    }

    async fn plan(
        server: &MockServer,
        selected: &[&str],
        types: &[ProjectIssueType],
        target: &str,
        parent: Option<&str>,
    ) -> Result<MoveSubtasks> {
        let issue_type = types.iter().find(|t| t.name == target).unwrap();
        plan_move_subtasks(
            &mock_client(&server.uri()),
            &keys(selected),
            MoveDestination {
                project: "DEST",
                issue_type,
                types,
                parent,
            },
            SubtaskChoices::default(),
            true,
        )
        .await
    }

    async fn requests(server: &MockServer) -> usize {
        server.received_requests().await.unwrap().len()
    }

    #[tokio::test]
    async fn issues_without_subtasks_need_one_read_and_say_nothing() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_json(json!({
                "issueIdsOrKeys": ["P-1", "P-2"],
                "fields": ["issuetype", "parent", "project", "subtasks"],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"issues": [
                parent("P-1", "P", &[]),
                {"id": "1P-2", "key": "P-2", "fields": {"subtasks": null}},
            ]})))
            .mount(&server)
            .await;
        let types = types(&[("5", "Sub-task")]);
        let found = plan(&server, &["P-1", "P-2"], &types, "Task", None)
            .await
            .unwrap();
        assert_eq!(found, MoveSubtasks::default());
        assert_eq!(requests(&server).await, 1);
        assert_eq!(
            found.describe_moved("2 issues", &keys(&["P-1", "P-2"])),
            "2 issues (P-1, P-2)"
        );
    }

    #[tokio::test]
    async fn subtasks_stay_under_a_parent_that_keeps_its_project() {
        let server = MockServer::start().await;
        mount_parents(
            &server,
            vec![parent("DEST-1", "DEST", &[("DEST-2", "3", "Doing")])],
        )
        .await;
        let types = types(&[("5", "Sub-task")]);
        let found = plan(&server, &["DEST-1"], &types, "Task", None)
            .await
            .unwrap();
        assert_eq!(found.keys, keys(&["DEST-2"]));
        assert!(found.moved.is_empty(), "{found:?}");
        assert_eq!(found.notes, ["Sub-task DEST-2 stays under its parent."]);
        assert_eq!(requests(&server).await, 1);
    }

    #[tokio::test]
    async fn a_project_named_by_id_is_the_same_project() {
        let server = MockServer::start().await;
        mount_parents(
            &server,
            vec![
                parent("A-1", "A", &[("A-2", "3", "Doing")]),
                parent("A-3", "A", &[("A-4", "3", "Doing")]),
            ],
        )
        .await;
        let types = types(&[("5", "Sub-task")]);
        let found = plan_move_subtasks(
            &mock_client(&server.uri()),
            &keys(&["A-1", "A-3"]),
            MoveDestination {
                project: "id-A",
                issue_type: &types[0],
                types: &types,
                parent: None,
            },
            SubtaskChoices::default(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            found.notes,
            ["Sub-tasks A-2, A-4 stay under their parents."]
        );
        assert_eq!(requests(&server).await, 1);
    }

    #[tokio::test]
    async fn a_conversion_to_a_subtask_takes_the_subtasks_under_the_new_parent() {
        let server = MockServer::start().await;
        mount_parents(
            &server,
            vec![parent(
                "DEST-1",
                "DEST",
                &[("DEST-2", "3", "Doing"), ("DEST-3", "3", "Doing")],
            )],
        )
        .await;
        mount_place(&server, "DEST-9", "DEST", 0).await;
        let types = types(&[("5", "Sub-task")]);
        let found = plan(&server, &["DEST-1"], &types, "Sub-task", Some("DEST-9"))
            .await
            .unwrap();
        assert_eq!(found.moved, keys(&["DEST-2", "DEST-3"]));
        assert_eq!(
            found.notes,
            [
                "Sub-tasks DEST-2, DEST-3 move under DEST-9 as well, since a sub-task cannot have \
              sub-tasks of its own."
            ]
        );
        assert_eq!(
            found.describe_moved("1 issue", &keys(&["DEST-1"])),
            "1 issue (DEST-1) and its 2 sub-tasks (DEST-2, DEST-3)"
        );
        // The sub-tasks, and the parent.
        assert_eq!(requests(&server).await, 2);
    }

    #[tokio::test]
    async fn a_conversion_to_an_epic_warns_that_subtasks_can_lose_their_parent() {
        let server = MockServer::start().await;
        mount_parents(
            &server,
            vec![parent("DEST-1", "DEST", &[("DEST-2", "3", "Doing")])],
        )
        .await;
        let types = types(&[("5", "Sub-task")]);
        let found = plan(&server, &["DEST-1"], &types, "Epic", None)
            .await
            .unwrap();
        assert_eq!(
            found.notes,
            [
                "Sub-task DEST-2 cannot sit under an issue of type \"Epic\": Jira does not refuse \
              the move, and can leave it with no parent."
            ]
        );
        assert!(found.moved.is_empty(), "{found:?}");
    }

    #[tokio::test]
    async fn a_move_to_another_project_tells_what_the_subtasks_lose_and_lack() {
        let server = MockServer::start().await;
        mount_parents(
            &server,
            vec![
                parent(
                    "P-1",
                    "P",
                    &[
                        ("P-2", "3", "Review"),
                        ("P-3", "4", "Done"),
                        ("P-4", "3", "Review"),
                    ],
                ),
                // DEST-1 is already there: its sub-task stays.
                parent("DEST-1", "DEST", &[("DEST-2", "3", "Review")]),
            ],
        )
        .await;
        let mut priority = field("priority", "Priority", true);
        priority["defaultValue"] = json!({"id": "3"});
        mount_destination(
            &server,
            &[(
                "5",
                "Sub-task",
                &["4"],
                json!([
                    field("summary", "Summary", true),
                    field("reporter", "Reporter", true),
                    field("parent", "Parent", true),
                    priority,
                    field("customfield_1", "Team", true),
                    field("customfield_2", "Target", true),
                    field("customfield_3", "Notes", true),
                    field("labels", "Labels", false),
                ]),
            )],
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_json(json!({
                "issueIdsOrKeys": ["P-2", "P-3", "P-4"],
                "fields": ["components", "fixVersions", "versions", "customfield_3",
                           "customfield_2", "customfield_1"],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"issues": [
                {"id": "2", "key": "P-2", "fields": {
                    "components": [{"id": "1"}], "fixVersions": [], "versions": null,
                    "customfield_1": null, "customfield_2": {"id": "7"}, "customfield_3": "x",
                }},
                {"id": "3", "key": "P-3", "fields": {
                    "components": [], "fixVersions": [{"id": "2"}],
                    "customfield_2": {"id": "7"}, "customfield_3": "x",
                }},
                {"id": "4", "key": "P-4", "fields": {
                    "components": [{"id": "1"}], "customfield_1": {"id": "8"},
                    "customfield_2": [], "customfield_3": " ",
                }},
            ]})))
            .mount(&server)
            .await;
        let types = types(&[("5", "Sub-task")]);
        let found = plan(&server, &["P-1", "DEST-1"], &types, "Task", None)
            .await
            .unwrap();
        assert_eq!(found.keys, keys(&["P-2", "P-3", "P-4", "DEST-2"]));
        assert_eq!(found.moved, keys(&["P-2", "P-3", "P-4"]));
        assert_eq!(
            found.notes,
            [
                "Sub-task DEST-2 stays under its parent.",
                "Sub-tasks P-2, P-3, P-4 move to DEST with their parent.",
                "In DEST, P-2, P-3, P-4 get new keys and the type \"Sub-task\".",
                "The \"Sub-task\" workflow of DEST lacks \"Review\" (P-2, P-4): those sub-tasks \
                 go to its initial status, whatever `--status-map` (MCP: `status_map`) says. \
                 `--subtask-status-map` (MCP: `subtask_status_map`) can choose another, once \
                 the issues already there are left to a move of their own.",
                "DEST requires of a \"Sub-task\" what sub-tasks leave empty: \"Notes\" \
                 (customfield_3; empty on P-4), \"Target\" (customfield_2; empty on P-4), \
                 \"Team\" (customfield_1; empty on P-2, P-3). Expect Jira to refuse the whole \
                 move; `--field` (MCP: `fields`) values do not reach sub-tasks. \
                 `--subtask-field` (MCP: `subtask_fields`) can give each a value once the issues \
                 already there are left to a move of their own.",
                "Expect Jira to clear what belongs to the old project: components (P-2, P-4), \
                 fix versions (P-3); and the values of sub-task fields that DEST does not have.",
            ]
        );
    }

    #[tokio::test]
    async fn each_subtask_type_of_the_destination_is_described() {
        let server = MockServer::start().await;
        mount_parents(&server, vec![parent("P-1", "P", &[("P-2", "3", "Review")])]).await;
        mount_destination(
            &server,
            &[
                ("5", "Sub-task", &["3"], json!([])),
                (
                    "6",
                    "Chore",
                    &["4"],
                    json!([field("customfield_1", "Team", true)]),
                ),
            ],
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_partial_json(json!({"issueIdsOrKeys": ["P-2"]})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"issues": [
                {"id": "2", "key": "P-2", "fields": {}},
            ]})))
            .mount(&server)
            .await;
        let types = types(&[("5", "Sub-task"), ("6", "Chore")]);
        let found = plan(&server, &["P-1"], &types, "Task", None).await.unwrap();
        assert_eq!(
            found.notes,
            [
                "Sub-task P-2 moves to DEST with its parent.",
                "In DEST, P-2 gets a new key and one of its subtask types (\"Sub-task\", \
                 \"Chore\"). Jira does not say which, so each is described; name one with \
                 `--subtask-type` (MCP: `subtask_type`).",
                "As \"Sub-task\": Sub-task P-2 keeps its status.",
                "As \"Chore\": The \"Chore\" workflow of DEST lacks \"Review\" (P-2): that \
                 sub-task goes to its initial status, whatever `--status-map` (MCP: \
                 `status_map`) says. `--subtask-status-map` (MCP: `subtask_status_map`) can \
                 choose another.",
                "As \"Chore\": DEST requires of a \"Chore\" what sub-tasks leave empty: \
                 \"Team\" (customfield_1; empty on P-2). Expect Jira to refuse the whole move \
                 unless `--subtask-field` (MCP: `subtask_fields`) gives each a value; `--field` \
                 (MCP: `fields`) values do not reach sub-tasks.",
                "Expect Jira to clear the values of sub-task fields that DEST does not have.",
            ]
        );
    }

    #[tokio::test]
    async fn a_conversion_in_another_project_says_both() {
        let server = MockServer::start().await;
        mount_dest_project(&server).await;
        mount_parents(&server, vec![parent("P-1", "P", &[("P-2", "3", "Review")])]).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/DEST/statuses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"id": "5", "name": "Sub-task", "subtask": true,
                 "statuses": [{"id": "4", "name": "Done"}]},
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/createmeta/DEST/issuetypes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "startAt": 0, "maxResults": 100, "total": 1,
                "issueTypes": [{"id": "5", "name": "Sub-task", "subtask": true}],
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/createmeta/DEST/issuetypes/5"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "startAt": 0, "maxResults": 100, "total": 0, "fields": [],
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_partial_json(json!({"issueIdsOrKeys": ["P-2"]})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"issues": [
                {"id": "2", "key": "P-2", "fields": {}},
            ]})))
            .mount(&server)
            .await;
        mount_place(&server, "DEST-9", "DEST", 0).await;
        let types = types(&[("5", "Sub-task")]);
        let found = plan(&server, &["P-1"], &types, "Sub-task", Some("DEST-9"))
            .await
            .unwrap();
        assert_eq!(found.moved, keys(&["P-2"]));
        assert_eq!(
            found.notes,
            [
                "Sub-task P-2 moves under DEST-9 as well, since a sub-task cannot have sub-tasks \
                 of its own.",
                "In DEST, P-2 gets a new key and the type \"Sub-task\".",
                "The \"Sub-task\" workflow of DEST lacks \"Review\" (P-2). Expect Jira to \
                 refuse the whole move unless `--subtask-status-map` (MCP: \
                 `subtask_status_map`) maps each such status; `--status-map` (MCP: \
                 `status_map`) does not reach sub-tasks.",
                "Expect Jira to clear the values of sub-task fields that DEST does not have.",
            ]
        );
    }

    #[tokio::test]
    async fn a_destination_without_a_subtask_type_is_told() {
        let server = MockServer::start().await;
        mount_dest_project(&server).await;
        mount_parents(&server, vec![parent("P-1", "P", &[("P-2", "3", "Review")])]).await;
        let found = plan(&server, &["P-1"], &types(&[]), "Task", None)
            .await
            .unwrap();
        assert_eq!(
            found.notes,
            [
                "Sub-task P-2 moves to DEST with its parent.",
                "Project DEST has no subtask type for P-2, so expect Jira to refuse the move.",
            ]
        );
        assert_eq!(requests(&server).await, 2);
    }

    #[tokio::test]
    async fn a_selected_subtask_moves_as_selected() {
        let server = MockServer::start().await;
        // P-2 is selected by key in another case, P-3 by its ID.
        let mut third = parent("P-3", "P", &[]);
        third["id"] = json!("9P-3");
        mount_parents(
            &server,
            vec![
                parent(
                    "P-1",
                    "P",
                    &[("P-2", "3", "Review"), ("P-3", "3", "Review")],
                ),
                parent("P-2", "P", &[]),
                third,
            ],
        )
        .await;
        let types = types(&[("5", "Sub-task")]);
        let found = plan(&server, &["P-1", "p-2", "9P-3"], &types, "Task", None).await;
        assert_eq!(found.unwrap(), MoveSubtasks::default());
    }

    #[tokio::test]
    async fn a_selected_issue_that_cannot_be_read_is_an_error() {
        let server = MockServer::start().await;
        mount_parents(&server, vec![]).await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let types = types(&[]);
        let e = plan(&server, &["P-1"], &types, "Task", None)
            .await
            .unwrap_err();
        assert_eq!(
            e.to_string(),
            "Cannot read the sub-tasks of P-1: it does not exist or you cannot see it"
        );
        let e = plan(&server, &["P-1", "P-2"], &types, "Task", None)
            .await
            .unwrap_err();
        assert_eq!(
            e.to_string(),
            "Cannot read the sub-tasks of P-1, P-2: they do not exist or you cannot see them"
        );
    }

    #[tokio::test]
    async fn a_former_key_of_the_issues_project_is_the_same_project() {
        let server = MockServer::start().await;
        mount_parents(
            &server,
            vec![parent("DEST-1", "NEW", &[("DEST-2", "3", "Doing")])],
        )
        .await;
        // The project renamed from DEST to NEW answers to both.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/DEST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"id": "id-NEW", "key": "NEW"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let types = types(&[("5", "Sub-task")]);
        let found = plan(&server, &["DEST-1"], &types, "Task", None)
            .await
            .unwrap();
        assert_eq!(found.notes, ["Sub-task DEST-2 stays under its parent."]);
    }

    #[tokio::test]
    async fn required_fields_the_move_clears_and_unread_subtasks_are_told() {
        let server = MockServer::start().await;
        mount_parents(
            &server,
            vec![parent(
                "P-1",
                "P",
                &[("P-2", "3", "Review"), ("P-3", "3", "Review")],
            )],
        )
        .await;
        let mut tracking = field("timetracking", "Time tracking", true);
        tracking["schema"] = json!({"type": "timetracking"});
        mount_destination(
            &server,
            &[(
                "5",
                "Sub-task",
                &["3"],
                json!([field("components", "Components", true), tracking]),
            )],
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_partial_json(json!({"issueIdsOrKeys": ["P-2", "P-3"]})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"issues": [
                {"id": "2", "key": "P-2", "fields": {
                    "components": [{"id": "1"}], "timetracking": {},
                }},
            ]})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/P-3"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let types = types(&[("5", "Sub-task")]);
        let found = plan(&server, &["P-1"], &types, "Task", None).await.unwrap();
        assert_eq!(
            found.notes[2..],
            [
                "Could not read the fields of P-3, so the required fields left empty and the \
                 components and versions lost are not told for it.",
                "Sub-tasks P-2, P-3 keep their statuses.",
                "DEST requires of a \"Sub-task\" what sub-tasks leave empty: \"Components\" \
                 (components; cleared by the move or empty on P-2), \"Time tracking\" \
                 (timetracking; empty on P-2). Expect Jira to refuse the whole move unless \
                 `--subtask-field` (MCP: `subtask_fields`) gives each a value; `--field` (MCP: \
                 `fields`) values do not reach sub-tasks.",
                "Expect Jira to clear what belongs to the old project: components (P-2); and \
                 the values of sub-task fields that DEST does not have.",
            ]
        );
    }

    #[tokio::test]
    async fn gaps_in_what_jira_answers_leave_out_only_what_they_hide() {
        let server = MockServer::start().await;
        // Asked once for both parents that leave their projects.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/DEST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "id-DEST"})))
            .expect(1)
            .mount(&server)
            .await;
        let mut first = parent(
            "P-1",
            "P",
            &[("P-2", "3", "Review"), ("P-3", "3", "Review")],
        );
        // One sub-task is listed without its status.
        first["fields"]["subtasks"][0]["fields"] = json!({});
        mount_parents(
            &server,
            vec![first, parent("Q-1", "Q", &[("Q-2", "3", "Review")])],
        )
        .await;
        // Only the first subtask type has a workflow listed.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/DEST/statuses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"id": "5", "name": "Sub-task", "subtask": true,
                 "statuses": [{"id": "3", "name": "Review"}]},
            ])))
            .mount(&server)
            .await;
        mount_destination(
            &server,
            &[
                (
                    "5",
                    "Sub-task",
                    &["3"],
                    json!([field("customfield_1", "Points", true)]),
                ),
                ("6", "Chore", &["3"], json!([])),
            ],
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_partial_json(
                json!({"issueIdsOrKeys": ["P-2", "P-3", "Q-2"]}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"issues": [
                {"id": "2", "key": "P-2", "fields": {"customfield_1": 5}},
            ]})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let types = types(&[("5", "Sub-task"), ("6", "Chore")]);
        let found = plan(&server, &["P-1", "Q-1"], &types, "Task", None)
            .await
            .unwrap();
        assert_eq!(
            found.notes,
            [
                "Sub-tasks P-2, P-3, Q-2 move to DEST with their parents.",
                "In DEST, P-2, P-3, Q-2 get new keys and one of its subtask types (\"Sub-task\", \
                 \"Chore\"). Jira does not say which, so each is described; name one with \
                 `--subtask-type` (MCP: `subtask_type`).",
                "Could not read the fields of P-3, Q-2, so the required fields left empty and the \
                 components and versions lost are not told for them.",
                "As \"Sub-task\": Sub-tasks P-2, P-3, Q-2 keep their statuses.",
                "Expect Jira to clear the values of sub-task fields that DEST does not have.",
            ]
        );
    }

    #[tokio::test]
    async fn failed_or_unreadable_answers_are_errors() {
        let server = MockServer::start().await;
        let types = types(&[("5", "Sub-task")]);
        let e = plan(&server, &["P-1"], &types, "Task", None)
            .await
            .unwrap_err();
        assert!(
            format!("{e:#}").starts_with("Failed to read the issues' sub-tasks"),
            "{e:#}"
        );
        mount_parents(
            &server,
            vec![json!({"id": "1", "key": "P-1", "fields": {"subtasks": 3}})],
        )
        .await;
        let e = plan(&server, &["P-1"], &types, "Task", None)
            .await
            .unwrap_err();
        assert!(
            format!("{e:#}").contains("Failed to parse the subtasks of issue P-1"),
            "{e:#}"
        );

        // The destination cannot be read.
        let server = MockServer::start().await;
        mount_parents(&server, vec![parent("P-1", "P", &[("P-2", "3", "Review")])]).await;
        let e = plan(&server, &["P-1"], &types, "Task", None)
            .await
            .unwrap_err();
        assert!(
            format!("{e:#}").starts_with("Failed to read project DEST"),
            "{e:#}"
        );
        mount_dest_project(&server).await;
        let e = plan(&server, &["P-1"], &types, "Task", None)
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("statuses"), "{e:#}");
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/DEST/statuses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;
        let e = plan(&server, &["P-1"], &types, "Task", None)
            .await
            .unwrap_err();
        assert!(
            format!("{e:#}").contains("what project DEST requires of a \"Sub-task\""),
            "{e:#}"
        );
    }

    // ── chosen sub-task types and fields (rust-works/jiraiya#658) ───────────

    async fn plan_with(
        server: &MockServer,
        selected: &[&str],
        types: &[ProjectIssueType],
        target: &str,
        issue_type: Option<&str>,
        fields: &[(&str, &str)],
    ) -> Result<MoveSubtasks> {
        let destination = types.iter().find(|t| t.name == target).unwrap();
        let fields: Vec<(String, serde_norway::Value)> = fields
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).into()))
            .collect();
        plan_move_subtasks(
            &mock_client(&server.uri()),
            &keys(selected),
            MoveDestination {
                project: "DEST",
                issue_type: destination,
                types,
                parent: None,
            },
            SubtaskChoices {
                issue_type,
                status_map: &[],
                fields: &fields,
            },
            true,
        )
        .await
    }

    /// Answers the read of the sub-tasks' fields with `issues`. Mounted after
    /// [`mount_parents`], which answers the read of the selected issues.
    async fn mount_values(server: &MockServer, issues: Vec<serde_json::Value>) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"issues": issues})))
            .mount(server)
            .await;
    }

    /// `P-1` with the sub-task `P-2`, and `DEST`'s subtask types `Sub-task`
    /// and `Bug task`, whose create screens require `Team` and `Size`.
    async fn mount_choosable(server: &MockServer) {
        mount_parents(server, vec![parent("P-1", "P", &[("P-2", "3", "Doing")])]).await;
        let screen = || {
            json!([
                field("parent", "Parent", true),
                field("customfield_1", "Team", true),
                field("customfield_2", "Size", true),
                field("customfield_3", "Note", false),
            ])
        };
        mount_destination(
            server,
            &[
                ("5", "Sub-task", &["3"], screen()),
                ("6", "Bug task", &["3"], screen()),
            ],
        )
        .await;
        mount_values(server, vec![json!({"id": "1", "key": "P-2", "fields": {}})]).await;
    }

    #[tokio::test]
    async fn a_chosen_type_and_fields_map_the_subtasks_and_are_described() {
        let server = MockServer::start().await;
        mount_choosable(&server).await;
        let types = types(&[("5", "Sub-task"), ("6", "Bug task")]);

        let found = plan_with(
            &server,
            &["P-1"],
            &types,
            "Task",
            Some("bug task"),
            &[("team", "Red")],
        )
        .await
        .unwrap();

        assert_eq!(
            found.mapping,
            Some(SubtaskMapping {
                issue_type_id: "6".to_string(),
                keys: keys(&["P-2"]),
                statuses: BTreeMap::new(),
                fields: BTreeMap::from([(
                    "customfield_1".to_string(),
                    json!({"retain": true, "type": "raw", "value": ["Red"]}),
                )]),
            })
        );
        assert_eq!(
            found.notes,
            [
                "Sub-task P-2 moves to DEST with its parent.",
                "In DEST, P-2 gets a new key and the type \"Bug task\".",
                "Sub-task P-2 keeps its status.",
                "DEST requires of a \"Bug task\" what sub-tasks leave empty: \"Size\" \
                 (customfield_2; empty on P-2). Expect Jira to refuse the whole move unless \
                 `--subtask-field` (MCP: `subtask_fields`) gives each a value; `--field` (MCP: \
                 `fields`) values do not reach sub-tasks.",
                "Expect Jira to clear the values of sub-task fields that DEST does not have.",
            ]
        );
    }

    #[tokio::test]
    async fn several_subtask_types_are_described_with_how_to_name_one() {
        let server = MockServer::start().await;
        mount_choosable(&server).await;
        let types = types(&[("5", "Sub-task"), ("6", "Bug task")]);

        let found = plan(&server, &["P-1"], &types, "Task", None).await.unwrap();

        assert_eq!(
            found.notes[1],
            "In DEST, P-2 gets a new key and one of its subtask types (\"Sub-task\", \"Bug \
             task\"). Jira does not say which, so each is described; name one with \
             `--subtask-type` (MCP: `subtask_type`)."
        );
        assert_eq!(found.mapping, None);
    }

    #[tokio::test]
    async fn several_subtask_types_are_not_offered_a_choice_that_would_be_refused() {
        // DEST-1 is there already, so `--subtask-type` cannot be given.
        let server = MockServer::start().await;
        mount_parents(
            &server,
            vec![
                parent("P-1", "P", &[("P-2", "3", "Doing")]),
                parent("DEST-1", "DEST", &[("DEST-2", "3", "Doing")]),
            ],
        )
        .await;
        mount_dest_project(&server).await;
        mount_destination(
            &server,
            &[
                ("5", "Sub-task", &["3"], json!([])),
                ("6", "Bug task", &["3"], json!([])),
            ],
        )
        .await;
        mount_values(
            &server,
            vec![json!({"id": "1", "key": "P-2", "fields": {}})],
        )
        .await;
        let types = types(&[("5", "Sub-task"), ("6", "Bug task")]);

        let found = plan(&server, &["P-1", "DEST-1"], &types, "Task", None)
            .await
            .unwrap();

        assert!(
            found.notes.contains(
                &"In DEST, P-2 gets a new key and one of its subtask types (\"Sub-task\", \"Bug \
                  task\"). Jira does not say which, so each is described."
                    .to_string()
            ),
            "{:?}",
            found.notes
        );
    }

    #[tokio::test]
    async fn the_only_subtask_type_is_taken_for_fields_alone() {
        let server = MockServer::start().await;
        mount_parents(&server, vec![parent("P-1", "P", &[("P-2", "3", "Doing")])]).await;
        mount_destination(
            &server,
            &[(
                "5",
                "Sub-task",
                &["3"],
                json!([field("customfield_1", "Team", true)]),
            )],
        )
        .await;
        mount_values(
            &server,
            vec![json!({"id": "1", "key": "P-2", "fields": {}})],
        )
        .await;
        let types = types(&[("5", "Sub-task")]);

        let found = plan_with(&server, &["P-1"], &types, "Task", None, &[("Team", "Red")])
            .await
            .unwrap();

        let mapping = found.mapping.unwrap();
        assert_eq!(mapping.issue_type_id, "5");
        assert!(mapping.fields.contains_key("customfield_1"));
        assert!(
            !found.notes.iter().any(|n| n.contains("requires")),
            "{:?}",
            found.notes
        );
    }

    #[tokio::test]
    async fn choices_the_subtasks_cannot_take_are_refused() {
        let server = MockServer::start().await;
        mount_choosable(&server).await;
        let two = types(&[("5", "Sub-task"), ("6", "Bug task")]);
        for (issue_type, fields, wanted) in [
            (
                None,
                &[("Team", "Red")][..],
                "Project DEST has more than one subtask type (\"Sub-task\", \"Bug task\"): name \
                 the sub-tasks' with `--subtask-type` (MCP: `subtask_type`)",
            ),
            (
                Some("Task"),
                &[][..],
                "\"Task\" is not a subtask type of project DEST, whose subtask types are: \
                 \"Sub-task\", \"Bug task\"",
            ),
            (
                Some("Chore"),
                &[][..],
                "Project DEST has no issue type \"Chore\"",
            ),
            (
                Some("5"),
                &[("Note", "x")][..],
                "Cannot give the sub-tasks, as \"Sub-task\", their fields: Field \"Note\" \
                 (customfield_3) is not required in the destination",
            ),
            (
                Some("5"),
                &[("Parent", "DEST-1")][..],
                "Cannot give the sub-tasks a value for `parent`",
            ),
        ] {
            let err = plan_with(&server, &["P-1"], &two, "Task", issue_type, fields)
                .await
                .unwrap_err();
            let err = format!("{err:#}");
            assert!(err.contains(wanted), "{err}");
        }
        let none = types(&[]);
        let err = plan_with(&server, &["P-1"], &none, "Task", Some("Sub-task"), &[])
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Project DEST has no subtask type for the sub-tasks"
        );
    }

    #[tokio::test]
    async fn untold_choices_read_only_what_maps_the_subtasks() {
        let server = MockServer::start().await;
        mount_parents(&server, vec![parent("P-1", "P", &[("P-2", "3", "Doing")])]).await;
        mount_dest_project(&server).await;
        let types = types(&[("5", "Sub-task")]);

        let found = plan_move_subtasks(
            &mock_client(&server.uri()),
            &keys(&["P-1"]),
            MoveDestination {
                project: "DEST",
                issue_type: &types[0],
                types: &types,
                parent: None,
            },
            SubtaskChoices {
                issue_type: Some("5"),
                status_map: &[],
                fields: &[],
            },
            false,
        )
        .await
        .unwrap();

        assert_eq!(found.mapping.unwrap().keys, keys(&["P-2"]));
        // The selected issue and the destination's ID.
        assert_eq!(requests(&server).await, 2);
    }

    #[tokio::test]
    async fn an_unread_create_screen_stops_the_fields() {
        let server = MockServer::start().await;
        mount_parents(&server, vec![parent("P-1", "P", &[("P-2", "3", "Doing")])]).await;
        mount_dest_project(&server).await;
        let types = types(&[("5", "Sub-task")]);

        let err = plan_with(&server, &["P-1"], &types, "Task", None, &[("Team", "Red")])
            .await
            .unwrap_err();

        assert!(
            err.to_string()
                .starts_with("Failed to read what project DEST requires of a \"Sub-task\""),
            "{err}"
        );
    }

    #[tokio::test]
    async fn choices_need_a_destination_that_keeps_the_subtasks() {
        // Refused before anything is read.
        let server = MockServer::start().await;
        let types = types(&[("5", "Sub-task")]);
        let err = plan_with(&server, &["P-1"], &types, "Epic", Some("Sub-task"), &[])
            .await
            .unwrap_err();
        assert!(
            err.to_string().ends_with(
                "are for sub-tasks that stay sub-tasks, which an issue of type \"Epic\" cannot \
                 have"
            ),
            "{err}"
        );
        assert_eq!(requests(&server).await, 0);
    }

    #[tokio::test]
    async fn choices_need_every_subtask_to_leave_its_project() {
        // Jira refuses a mapping that leaves out the sub-tasks of an issue
        // already in the destination.
        let types = types(&[("5", "Sub-task")]);
        for (selected, parents, wanted) in [
            (
                &["P-1"][..],
                vec![parent("P-1", "P", &[])],
                "None of the issues has a sub-task that leaves its project for DEST, so",
            ),
            (
                &["DEST-1"][..],
                vec![parent("DEST-1", "DEST", &[("DEST-2", "3", "Doing")])],
                "None of the issues has a sub-task that leaves its project for DEST, so",
            ),
            (
                &["P-1", "DEST-1"][..],
                vec![
                    parent("P-1", "P", &[("P-2", "3", "Doing")]),
                    parent(
                        "DEST-1",
                        "DEST",
                        &[("DEST-2", "3", "Doing"), ("DEST-3", "3", "Doing")],
                    ),
                ],
                "Sub-tasks DEST-2, DEST-3 are already in DEST with their parent, and Jira takes \
                 `--subtask-type`, `--subtask-status-map` and `--subtask-field` (MCP: \
                 `subtask_type`, `subtask_status_map` and `subtask_fields`) only when every \
                 sub-task of the issues moved leaves its project: move DEST-1 in a move of its \
                 own, without them",
            ),
        ] {
            let server = MockServer::start().await;
            mount_parents(&server, parents).await;
            mount_dest_project(&server).await;
            let err = plan_with(&server, selected, &types, "Task", Some("Sub-task"), &[])
                .await
                .unwrap_err();
            assert!(err.to_string().starts_with(wanted), "{err}");
        }
    }

    /// A selected issue of project `P`: a sub-task of `parent`, or else a
    /// standard issue with the sub-tasks `subtasks`.
    fn selected_as(key: &str, parent: Option<&str>, subtasks: &[&str]) -> serde_json::Value {
        let subtasks: Vec<_> = subtasks
            .iter()
            .map(|key| json!({"id": format!("9{key}"), "key": key}))
            .collect();
        json!({"id": format!("1{key}"), "key": key, "fields": {
            "project": {"id": "id-P", "key": "P"},
            "issuetype": {"subtask": parent.is_some()},
            "parent": parent.map(|key| json!({"key": key})),
            "subtasks": subtasks,
        }})
    }

    #[tokio::test]
    async fn a_selection_of_standard_issues_and_subtasks_is_refused() {
        // rust-works/jiraiya#741: Jira refuses any such mix, to a standard or a
        // subtask type, whether or not the sub-task is one of theirs.
        const REFUSED: &str =
            "Jira refuses a move of both standard issues and sub-tasks. Move the two apart.";
        const QUERY: &str = " A query leaves sub-tasks out as `(<query>) AND issuetype in \
                             standardIssueTypes()`, with any `ORDER BY` after that";
        let types = types(&[("5", "Sub-task")]);
        for (issues, wanted) in [
            (
                vec![
                    selected_as("P-1", None, &["P-2"]),
                    selected_as("P-2", Some("P-1"), &[]),
                ],
                format!(
                    "Sub-task P-2 cannot move in one move with P-1: {REFUSED} Sub-task P-2 is \
                     under an issue also named, and goes along with it when left out.{QUERY}"
                ),
            ),
            (
                vec![
                    selected_as("P-1", None, &[]),
                    selected_as("P-3", Some("P-9"), &[]),
                    selected_as("P-4", Some("P-9"), &[]),
                ],
                format!("Sub-tasks P-3, P-4 cannot move in one move with P-1: {REFUSED}{QUERY}"),
            ),
            (
                vec![
                    selected_as("P-1", None, &[]),
                    selected_as("P-2", Some("p-1"), &[]),
                    selected_as("P-3", Some("P-1"), &[]),
                ],
                format!(
                    "Sub-tasks P-2, P-3 cannot move in one move with P-1: {REFUSED} Sub-tasks \
                     P-2, P-3 are under an issue also named, and go along with it when left \
                     out.{QUERY}"
                ),
            ),
        ] {
            for target in ["Task", "Sub-task"] {
                let server = MockServer::start().await;
                mount_parents(&server, issues.clone()).await;
                let named: Vec<&str> = issues.iter().map(|i| i["key"].as_str().unwrap()).collect();
                let err = plan(&server, &named, &types, target, Some("P-8"))
                    .await
                    .unwrap_err();
                assert_eq!(err.to_string(), wanted);
                assert_eq!(requests(&server).await, 1);
            }
        }
    }

    #[tokio::test]
    async fn a_mix_moved_above_tasks_is_not_told_to_leave_subtasks_to_their_parents() {
        // An epic cannot keep them.
        let server = MockServer::start().await;
        mount_parents(
            &server,
            vec![
                selected_as("P-1", None, &[]),
                selected_as("P-2", Some("P-1"), &[]),
            ],
        )
        .await;
        let types = types(&[("5", "Sub-task")]);
        let err = plan(&server, &["P-1", "P-2"], &types, "Epic", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Move the two apart. A query"), "{err}");
    }

    #[tokio::test]
    async fn subtasks_alone_are_not_a_mix() {
        let server = MockServer::start().await;
        mount_parents(
            &server,
            vec![
                selected_as("P-2", Some("P-1"), &[]),
                selected_as("P-3", Some("P-1"), &[]),
            ],
        )
        .await;
        let types = types(&[("5", "Sub-task")]);
        let found = plan(&server, &["P-2", "P-3"], &types, "Task", None)
            .await
            .unwrap();
        assert_eq!(found, MoveSubtasks::default());
    }

    #[tokio::test]
    async fn a_parent_is_checked_only_when_the_move_is_told() {
        let server = MockServer::start().await;
        mount_parents(&server, vec![selected_as("P-1", None, &[])]).await;
        mount_place(&server, "DEST-9", "DEST", 0).await;
        let types = types(&[("5", "Sub-task")]);
        let err = plan(&server, &["P-1"], &types, "Task", Some("DEST-9"))
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("DEST-9 cannot be the parent of a Task"),
            "{err}"
        );
        let found = plan_move_subtasks(
            &mock_client(&server.uri()),
            &keys(&["P-1"]),
            MoveDestination {
                project: "DEST",
                issue_type: &types[0],
                types: &types,
                parent: Some("DEST-9"),
            },
            SubtaskChoices::default(),
            false,
        )
        .await
        .unwrap();
        assert_eq!(found, MoveSubtasks::default());
        assert_eq!(requests(&server).await, 3);
    }

    /// `P-1` with the sub-tasks `P-2` and `P-3`, in statuses `DEST`'s subtask
    /// type lacks, and `P-4`, in one it has.
    async fn mount_lacking(server: &MockServer) {
        mount_parents(
            server,
            vec![parent(
                "P-1",
                "P",
                &[
                    ("P-2", "3", "Review"),
                    ("P-3", "4", "Doing"),
                    ("P-4", "7", "S7"),
                ],
            )],
        )
        .await;
        mount_destination(server, &[("5", "Sub-task", &["7", "8"], json!([]))]).await;
        mount_values(server, vec![json!({"id": "1", "key": "P-2", "fields": {}})]).await;
    }

    async fn plan_mapped(
        server: &MockServer,
        target: &str,
        issue_type: Option<&str>,
        status_map: &[(&str, &str)],
    ) -> Result<MoveSubtasks> {
        let types = types(&[("5", "Sub-task")]);
        let destination = types.iter().find(|t| t.name == target).unwrap();
        let status_map: Vec<(String, String)> = status_map
            .iter()
            .map(|(from, to)| ((*from).to_string(), (*to).to_string()))
            .collect();
        plan_move_subtasks(
            &mock_client(&server.uri()),
            &keys(&["P-1"]),
            MoveDestination {
                project: "DEST",
                issue_type: destination,
                types: &types,
                parent: None,
            },
            SubtaskChoices {
                issue_type,
                status_map: &status_map,
                fields: &[],
            },
            true,
        )
        .await
    }

    #[tokio::test]
    async fn a_status_map_maps_the_subtasks_conversions_included() {
        // rust-works/jiraiya#742: Jira took such an entry live, both ways.
        for target in ["Task", "Sub-task"] {
            let server = MockServer::start().await;
            mount_lacking(&server).await;
            let found = plan_mapped(&server, target, None, &[("review", "S8"), ("4", "7")])
                .await
                .unwrap();
            assert_eq!(
                found.mapping,
                Some(SubtaskMapping {
                    issue_type_id: "5".to_string(),
                    keys: keys(&["P-2", "P-3", "P-4"]),
                    statuses: BTreeMap::from([
                        ("7".to_string(), vec!["4".to_string()]),
                        ("8".to_string(), vec!["3".to_string()]),
                    ]),
                    fields: BTreeMap::new(),
                })
            );
            assert!(
                found.notes.contains(
                    &"The \"Sub-task\" workflow of DEST lacks \"Review\" (P-2), \"Doing\" \
                      (P-3): as mapped, \"Review\" to \"S8\", \"Doing\" to \"S7\"."
                        .to_string()
                ),
                "{:?}",
                found.notes
            );
        }
    }

    #[tokio::test]
    async fn subtasks_converted_with_a_chosen_type_alone_go_to_the_initial_status() {
        let server = MockServer::start().await;
        mount_lacking(&server).await;
        let found = plan_mapped(&server, "Sub-task", Some("Sub-task"), &[])
            .await
            .unwrap();
        assert!(found.mapping.unwrap().statuses.is_empty());
        assert!(
            found.notes.contains(
                &"The \"Sub-task\" workflow of DEST lacks \"Review\" (P-2), \"Doing\" (P-3): \
                  those sub-tasks go to its initial status, whatever `--status-map` (MCP: \
                  `status_map`) says. `--subtask-status-map` (MCP: `subtask_status_map`) can \
                  choose another."
                    .to_string()
            ),
            "{:?}",
            found.notes
        );
    }

    #[tokio::test]
    async fn a_move_above_tasks_offers_no_status_map() {
        // An epic cannot keep the sub-tasks, so nothing can be chosen for them.
        let server = MockServer::start().await;
        mount_parents(&server, vec![parent("P-1", "P", &[("P-2", "3", "Review")])]).await;
        mount_destination(&server, &[("5", "Sub-task", &["7"], json!([]))]).await;
        mount_values(
            &server,
            vec![json!({"id": "1", "key": "P-2", "fields": {}})],
        )
        .await;
        let types = types(&[("5", "Sub-task")]);
        let found = plan(&server, &["P-1"], &types, "Epic", None).await.unwrap();
        assert!(
            found.notes.contains(
                &"The \"Sub-task\" workflow of DEST lacks \"Review\" (P-2): that sub-task goes \
                  to its initial status, whatever `--status-map` (MCP: `status_map`) says."
                    .to_string()
            ),
            "{:?}",
            found.notes
        );
    }

    #[tokio::test]
    async fn a_status_map_must_fit_the_subtasks() {
        for (status_map, wanted) in [
            (
                &[("Review", "S8")][..],
                "Once a status is mapped, Jira needs a mapping for every status the Sub-task \
                 workflow of project DEST lacks. Map these too: \"Doing\" (id: 4; P-3)",
            ),
            (
                &[("Blocked", "S8")][..],
                "None of the issues is in status \"Blocked\"",
            ),
            (
                &[("Review", "Nowhere")][..],
                "The Sub-task workflow of project DEST has no status \"Nowhere\"",
            ),
        ] {
            let server = MockServer::start().await;
            mount_lacking(&server).await;
            let err = plan_mapped(&server, "Task", None, status_map)
                .await
                .unwrap_err();
            let err = format!("{err:#}");
            assert!(
                err.starts_with("Cannot map the statuses of the sub-tasks, as \"Sub-task\": "),
                "{err}"
            );
            assert!(err.contains(wanted), "{err}");
        }
    }

    #[tokio::test]
    async fn a_status_map_needs_the_workflow_and_every_status() {
        // A project that lists no workflow for the type, and a sub-task whose
        // status Jira leaves out.
        for (statuses, subtask, wanted) in [
            (
                json!([]),
                json!({"id": "9", "key": "P-2", "fields": {"status": {"id": "3"}}}),
                "Project DEST lists no statuses for issue type \"Sub-task\"",
            ),
            (
                json!([{"id": "5", "name": "Sub-task", "subtask": true, "statuses": []}]),
                json!({"id": "9", "key": "P-2"}),
                "Cannot map the statuses of the sub-tasks: Jira gave none for P-2",
            ),
        ] {
            let server = MockServer::start().await;
            mount_parents(
                &server,
                vec![json!({"id": "1", "key": "P-1", "fields": {
                    "project": {"id": "id-P", "key": "P"}, "subtasks": [subtask],
                }})],
            )
            .await;
            mount_dest_project(&server).await;
            Mock::given(method("GET"))
                .and(path("/rest/api/3/project/DEST/statuses"))
                .respond_with(ResponseTemplate::new(200).set_body_json(statuses))
                .mount(&server)
                .await;
            let err = plan_mapped(&server, "Task", None, &[("3", "7")])
                .await
                .unwrap_err();
            assert!(format!("{err:#}").contains(wanted), "{err:#}");
        }
    }
}
