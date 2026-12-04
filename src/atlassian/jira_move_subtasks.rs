//! What a bulk move does to the sub-tasks of the issues it selects, which the
//! move's prompt and dry run say before anything is submitted
//! (rust-works/jiraiya#659).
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
//!   one of its sub-tasks is in a status the workflow there lacks, even with a
//!   status mapping of it. Moving it there first, then converting it, works.
//! - When that project requires a field a sub-task leaves empty, Jira refuses
//!   the whole move, and field mappings do not reach sub-tasks.
//!
//! The sub-tasks come from the `subtasks` field of each selected issue, read
//! with `AtlassianClient::read_current_issues`: a JQL search misses a
//! sub-task just created.
//!
//! All of it is told, not enforced: a create screen does not prove what Jira
//! will require of a move, and a wrong refusal would block a valid one.

use std::collections::HashSet;

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::Value;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_bulk::{describe_keys, subtask_count, ProjectIssueType};
use crate::atlassian::jira_bulk_move::StatusRaw;
use crate::atlassian::jira_deployment::ServerDcGap;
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

/// A project, as a selected issue's `project` field or the project itself
/// gives it.
#[derive(Debug, Default, Deserialize)]
struct ProjectRaw {
    #[serde(default)]
    id: String,
    #[serde(default)]
    key: String,
}

/// An entry of a `subtasks` field.
#[derive(Debug, Deserialize)]
struct SubtaskRaw {
    #[serde(default)]
    id: String,
    key: String,
    #[serde(default)]
    fields: SubtaskFieldsRaw,
}

#[derive(Debug, Default, Deserialize)]
struct SubtaskFieldsRaw {
    #[serde(default)]
    status: Option<StatusRaw>,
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

/// Reads the sub-tasks of the issues `selected` (keys or IDs) and works out
/// what a move to `to` does to them. Nothing more is read when there are
/// none, or when they stay in their project.
///
/// # Errors
///
/// When a request fails, or one of `selected` names no issue the caller can
/// see, since its sub-tasks would go unmentioned.
pub async fn plan_move_subtasks(
    client: &AtlassianClient,
    selected: &[String],
    to: MoveDestination<'_>,
) -> Result<MoveSubtasks> {
    client.require_jira_cloud("A Jira bulk operation", ServerDcGap::CloudOnly)?;
    let subtasks = read_subtasks(client, selected, to.project).await?;
    if subtasks.is_empty() {
        return Ok(MoveSubtasks::default());
    }
    let converting = to.issue_type.subtask;
    let above_tasks = !converting && to.issue_type.hierarchy_level.is_some_and(|l| l > 0);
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
    if !changing.is_empty() {
        notes.extend(project_change_notes(client, &changing, &to).await?);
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
    })
}

/// The keys of `subtasks`.
fn keys_of(subtasks: &[&Subtask]) -> Vec<String> {
    subtasks.iter().map(|s| s.key.clone()).collect()
}

/// The sub-tasks of `selected` that are not selected themselves, each marked
/// with whether a move to `project` takes it out of its project.
async fn read_subtasks(
    client: &AtlassianClient,
    selected: &[String],
    project: &str,
) -> Result<Vec<Subtask>> {
    let fields = ["project".to_string(), "subtasks".to_string()];
    let read = client
        .read_current_issues(selected, &fields)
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
    // A sub-task that is selected itself moves as the selection says.
    let named: HashSet<String> = selected
        .iter()
        .cloned()
        .chain(
            read.issues
                .iter()
                .flat_map(|i| [i.key.clone(), i.id.clone()]),
        )
        .map(|k| k.to_ascii_uppercase())
        .collect();
    let mut subtasks = Vec::new();
    let mut destination: Option<String> = None;
    for mut issue in read.issues {
        let own: ProjectRaw = field_of(&mut issue, "project")?;
        let mut entries: Vec<SubtaskRaw> = field_of(&mut issue, "subtasks")?;
        entries.retain(|s| !named.contains(&s.key.to_ascii_uppercase()) && !named.contains(&s.id));
        if entries.is_empty() {
            continue;
        }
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

/// Takes the field `name` out of `issue`; one left out reads as empty.
fn field_of<T: Default + serde::de::DeserializeOwned>(
    issue: &mut JiraIssueEnvelope,
    name: &str,
) -> Result<T> {
    match issue.fields.remove(name) {
        None | Some(Value::Null) => Ok(T::default()),
        Some(value) => serde_json::from_value(value)
            .with_context(|| format!("Failed to parse the {name} of issue {}", issue.key)),
    }
}

/// What becomes of the sub-tasks that leave their project for `to`'s.
async fn project_change_notes(
    client: &AtlassianClient,
    changing: &[&Subtask],
    to: &MoveDestination<'_>,
) -> Result<Vec<String>> {
    let keys = keys_of(changing);
    let named = Named::new(&keys);
    let project = to.project;
    let types: Vec<&ProjectIssueType> = to.types.iter().filter(|t| t.subtask).collect();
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
             which, so each is described.",
            describe_keys(&keys),
            several
                .iter()
                .map(|t| format!("\"{}\"", t.name))
                .collect::<Vec<_>>()
                .join(", ")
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
        if let Some(note) = status_note(changing, &workflows, issue_type, to) {
            notes.push(format!("{prefix}{note}"));
        }
        if let Some(note) = required_note(&values, required, issue_type, project) {
            notes.push(format!("{prefix}{note}"));
        }
    }
    notes.push(cleared_note(&values, project));
    Ok(notes)
}

/// Which of the sub-tasks keep their status as an `issue_type` of `project`.
/// `None` when the project lists no workflow for the type.
fn status_note(
    changing: &[&Subtask],
    workflows: &[JiraIssueTypeStatuses],
    issue_type: &ProjectIssueType,
    to: &MoveDestination<'_>,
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
    let lacks = format!(
        "The \"{}\" workflow of {project} lacks {listed}",
        issue_type.name
    );
    if to.issue_type.subtask {
        return Some(format!(
            "{lacks}. Expect Jira to refuse the whole move: converting to a subtask type in \
             another project, it takes no sub-task in such a status, and a status mapping does not \
             help. Move to {project} as another type first, then convert there."
        ));
    }
    Some(format!(
        "{lacks}: {} to its initial status, whatever the status mappings say.",
        if count == 1 {
            "that sub-task goes"
        } else {
            "those sub-tasks go"
        }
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
    (!empty.is_empty()).then(|| {
        format!(
            "{project} requires of a \"{}\" what sub-tasks leave empty: {}. Expect Jira to refuse \
             the whole move; field values given for the move do not reach sub-tasks.",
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
                json!({"fields": ["project", "subtasks"]}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"issues": issues})))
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
                "fields": ["project", "subtasks"],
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
        assert_eq!(requests(&server).await, 1);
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
                 go to its initial status, whatever the status mappings say.",
                "DEST requires of a \"Sub-task\" what sub-tasks leave empty: \"Notes\" \
                 (customfield_3; empty on P-4), \"Target\" (customfield_2; empty on P-4), \
                 \"Team\" (customfield_1; empty on P-2, P-3). Expect Jira to refuse the whole \
                 move; field values given for the move do not reach sub-tasks.",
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
                 \"Chore\"). Jira does not say which, so each is described.",
                "As \"Sub-task\": Sub-task P-2 keeps its status.",
                "As \"Chore\": The \"Chore\" workflow of DEST lacks \"Review\" (P-2): that \
                 sub-task goes to its initial status, whatever the status mappings say.",
                "As \"Chore\": DEST requires of a \"Chore\" what sub-tasks leave empty: \
                 \"Team\" (customfield_1; empty on P-2). Expect Jira to refuse the whole move; \
                 field values given for the move do not reach sub-tasks.",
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
                 refuse the whole move: converting to a subtask type in another project, it \
                 takes no sub-task in such a status, and a status mapping does not help. Move \
                 to DEST as another type first, then convert there.",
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
                 (timetracking; empty on P-2). Expect Jira to refuse the whole move; field \
                 values given for the move do not reach sub-tasks.",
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
                 \"Chore\"). Jira does not say which, so each is described.",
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
            e.to_string()
                .contains("Failed to parse the subtasks of issue P-1"),
            "{e}"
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
}
