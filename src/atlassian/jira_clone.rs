//! Cloning a Jira issue: `jiraiya jira clone` and the MCP `jira_clone` tool.
//!
//! A clone goes the way of a `jira read --all-fields` document fed to
//! `jira create`: the original is read with every field, rendered as a JFM
//! document, and created again through [`resolve_jira_create`] and
//! [`plan_create_fields`]. So the create screen decides what is copied, by the
//! same rules (user fields by account ID, version pickers by name or ID, an
//! empty `--set-field` clearing a field), and a field it cannot copy is named
//! in a warning.
//!
//! Every issue a clone creates is planned before anything is written, so a
//! value, type or parent the target rejects, or a field it requires that would
//! be left empty, stops the clone with nothing created, and a dry run checks
//! what the clone itself would. The clone is then created and
//! linked to its original with a `Cloners` link; issue links, attachments and
//! sub-tasks are copied when asked for. Comments, worklogs, history, watchers,
//! votes and remote links are never copied.

use std::collections::{BTreeMap, HashSet};
use std::io::Write as _;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::atlassian::attachment_refs::{refused_by, RefusedBy};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::create::{
    create_planned_jira_issue, plan_create_fields, resolve_jira_create, ResolvedJiraCreate,
};
use crate::atlassian::document::{issue_to_jfm_document, JfmFrontmatter, NamedItem};
use crate::atlassian::interrupt::{self, Cancelled, NOTHING_SUBMITTED, NOT_SENT};
use crate::atlassian::jira_create_check::required_left_empty;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_hierarchy::{
    check_new_issue, check_under, find_issue_type, holds_subtasks, project_types, ParentIssue,
    ParentUnread,
};
use crate::atlassian::jira_types::{
    CreateScreen, EditMeta, FieldSelection, JiraIssue, JiraIssueType,
};
use crate::atlassian::unconfirmed_create::is_unconfirmed;
use crate::utils::path::{id_component, upload_filename};

/// The link type that ties a clone to its original: the clone *clones* the
/// original, which *is cloned by* it.
pub const CLONERS_LINK_TYPE: &str = "Cloners";

/// What a clone's summary starts with unless `--summary` or `--summary-prefix`
/// says otherwise, as in Jira's own clone.
pub const DEFAULT_SUMMARY_PREFIX: &str = "CLONE - ";

/// What the call that refuses a clone under a personal access token is called.
const CLONING: &str = "Cloning a Jira issue";

/// Fields a clone never copies as fields: those it sets itself (the project,
/// type, summary, description, labels, priority, people and parent come from
/// the document's own keys), those it copies another way when asked
/// (attachments, links, sub-tasks), and those it never copies (comments,
/// worklogs).
const NOT_COPIED_AS_FIELDS: &[&str] = &[
    "assignee",
    "attachment",
    "comment",
    "description",
    "issuelinks",
    "issuetype",
    "labels",
    "parent",
    "priority",
    "project",
    "reporter",
    "subtasks",
    "summary",
    "worklog",
];

/// System fields that only Jira sets. They are left out, without a warning,
/// when the original's edit screen could not tell which fields are set by
/// people.
const READ_ONLY_SYSTEM_FIELDS: &[&str] = &[
    "aggregateprogress",
    "aggregatetimeestimate",
    "aggregatetimeoriginalestimate",
    "aggregatetimespent",
    "created",
    "creator",
    "issuerestriction",
    "lastViewed",
    "progress",
    "resolution",
    "resolutiondate",
    "status",
    "statusCategory",
    "statuscategorychangedate",
    "thumbnail",
    "timeestimate",
    "timeoriginalestimate",
    "timespent",
    "updated",
    "votes",
    "watches",
    "workratio",
];

/// The schema type of Jira Software's Rank field. A clone is ranked by Jira
/// like any new issue, so the original's rank is neither copied nor reported.
const RANK_CUSTOM_TYPE: &str = "com.pyxis.greenhopper.jira:gh-lexo-rank";

/// What to clone and how.
#[derive(Debug, Clone, Default)]
pub struct CloneOptions {
    /// The clone's summary, in place of the original's.
    pub summary: Option<String>,
    /// What the original's summary is prefixed with; `None` for
    /// [`DEFAULT_SUMMARY_PREFIX`]. Not with `summary`.
    pub summary_prefix: Option<String>,
    /// The project to clone into; the original's when `None`.
    pub project: Option<String>,
    /// The clone's issue type; the original's when `None`.
    pub issue_type: Option<String>,
    /// `NAME=VALUE` fields set on the clone (not its sub-tasks), over the
    /// copied values, as `jira create --set-field` sets them.
    pub set_fields: Vec<(String, serde_norway::Value)>,
    /// Clone each sub-task under the clone.
    pub with_subtasks: bool,
    /// The issue type of every sub-task's clone; each original's when `None`,
    /// or the project's only sub-task type where it has no sub-task type of
    /// that name. Only with `with_subtasks`.
    pub subtask_type: Option<String>,
    /// `NAME=VALUE` fields set on every sub-task's clone, as `set_fields` are
    /// on the clone. Only with `with_subtasks`.
    pub subtask_fields: Vec<(String, serde_norway::Value)>,
    /// Copy each issue link to the clone.
    pub with_links: bool,
    /// Copy each attachment to the clone.
    pub with_attachments: bool,
}

/// An issue link of an original, to be made again with the clone in its place.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CopiedLink {
    /// The link type's name.
    link_type: String,
    /// The issue at the other end.
    other: String,
    /// Whether the original is the link's inward issue, the one the type's
    /// outward description is said of ("PROJ-1 *blocks* PROJ-2").
    original_is_inward: bool,
}

/// An attachment of an original, to be copied to the clone.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CopiedAttachment {
    id: String,
    filename: String,
    size: u64,
    content_url: String,
}

/// One issue a clone creates.
#[derive(Debug)]
struct PlannedIssue {
    /// The key of the issue it is a clone of.
    original: String,
    /// The create, resolved from the original's document.
    create: ResolvedJiraCreate,
    /// The fields resolved against the create screen.
    fields: BTreeMap<String, serde_json::Value>,
    /// The create screen, if resolving them read it.
    screen: Option<CreateScreen>,
    /// The links to copy.
    links: Vec<CopiedLink>,
    /// The attachments to copy.
    attachments: Vec<CopiedAttachment>,
}

/// Every issue a clone would create, checked against the site, and what it
/// would link and copy.
#[derive(Debug)]
pub struct ClonePlan {
    /// The clone of the original first, then those of its sub-tasks.
    issues: Vec<PlannedIssue>,
    /// What will not be copied, one sentence each, without a `warning: `
    /// prefix.
    pub warnings: Vec<String>,
}

/// Plans a clone of `key`: reads it, and with `--with-subtasks` each of its
/// sub-tasks, and resolves each create against its create screen. Sends no
/// write.
///
/// # Errors
///
/// Under a personal access token (Jira Server or Data Center), or with a
/// sub-task type or sub-task fields but not `with_subtasks`, before anything is
/// sent; when the original cannot be read; when a copied or explicit value
/// cannot be created, naming the field; when Jira would refuse a clone for its
/// issue type, its parent or a required field it leaves empty, the sub-tasks'
/// clones included; or when the type of a sub-task's clone cannot be told.
pub async fn plan_clone(
    client: &AtlassianClient,
    key: &str,
    options: &CloneOptions,
) -> Result<ClonePlan> {
    client.require_jira_cloud(CLONING, ServerDcGap::RichText)?;
    if options.summary.is_some() && options.summary_prefix.is_some() {
        anyhow::bail!("give the clone's summary or a prefix for it, not both");
    }
    let for_subtasks = options.subtask_type.is_some() || !options.subtask_fields.is_empty();
    if for_subtasks && !options.with_subtasks {
        anyhow::bail!(
            "`--subtask-type` and `--subtask-field` (MCP: `subtask_type` and \
             `subtask_custom_fields`) are for the sub-tasks' clones: give them with \
             `--with-subtasks` (MCP: `with_subtasks`)"
        );
    }

    let mut warnings = Vec::new();
    let original = read_original(client, key).await?;
    let subtasks = if options.with_subtasks {
        subtask_keys(&original.issue)
    } else {
        Vec::new()
    };
    let mut issues = vec![plan_issue(client, original, options, None, &mut warnings).await?];
    // The sub-tasks' clones go where the clone does.
    let project = issues[0].create.project.clone();
    let types = project_types(client, &project).await?;
    check_clone(client, &types, &issues[0]).await?;
    check_required(client, &types, &mut issues[0], None).await?;
    let chosen = options
        .subtask_type
        .as_deref()
        .map(|name| chosen_subtask_type(&types, &project, name))
        .transpose()
        .with_context(|| format!("Failed to clone the sub-tasks of {key}"))?;
    if for_subtasks && subtasks.is_empty() {
        warnings.push(format!(
            "{key}: it has no sub-tasks, so `--subtask-type` and `--subtask-field` (MCP: \
             `subtask_type` and `subtask_custom_fields`) apply to nothing"
        ));
    }

    let placeholder = clone_placeholder(key);
    let clone = if subtasks.is_empty() {
        None
    } else {
        Some(parent_of_subtask_clones(
            &types,
            &issues[0],
            subtasks.len(),
        )?)
    };
    if let Some(clone) = clone {
        for subtask in subtasks {
            let original = read_original(client, &subtask).await?;
            let issue_type = match chosen {
                Some(chosen) => Some(chosen.name.clone()),
                None => subtask_clone_type(&types, &project, &original.issue, &mut warnings)
                    .with_context(|| format!("Failed to clone {subtask}"))?,
            };
            let as_subtask = AsSubtask {
                parent: &placeholder,
                issue_type,
            };
            let mut planned =
                plan_issue(client, original, options, Some(as_subtask), &mut warnings).await?;
            check_subtask_fields(&planned, &placeholder)
                .with_context(|| format!("Failed to clone {subtask}"))?;
            check_subtask_clone(&types, &planned, &clone)
                .with_context(|| format!("Failed to clone {subtask}"))?;
            check_required(client, &types, &mut planned, Some(&subtask)).await?;
            issues.push(planned);
        }
    }
    Ok(ClonePlan { issues, warnings })
}

/// Refuses the clone of the original when Jira would refuse it for its issue
/// type or its parent, saying how to change either.
async fn check_clone(
    client: &AtlassianClient,
    types: &[JiraIssueType],
    planned: &PlannedIssue,
) -> Result<()> {
    let PlannedIssue {
        original,
        create,
        fields,
        ..
    } = planned;
    let child = find_issue_type(types, &create.project, &create.issue_type).with_context(|| {
        format!(
            "Failed to clone {original}: give the clone a type the project has with `--type` \
             (MCP: `issue_type`)"
        )
    })?;
    let parent = fields.get("parent");
    check_new_issue(client, types, &create.project, &create.issue_type, parent)
        .await
        .map_err(|err| {
            // The parent the clone copies, rather than one it was given. One
            // that only could not be read may well be fine.
            let copied = create.parent.as_deref().filter(|copied| {
                err.downcast_ref::<ParentUnread>().is_none()
                    && parent
                        .and_then(|value| value.get("key"))
                        .and_then(serde_json::Value::as_str)
                        == Some(*copied)
            });
            let context = match copied {
                Some(copied) if child.subtask => format!(
                "Failed to clone {original}, whose parent {copied} the clone keeps: give another \
                 with `--set-field parent=<KEY>` (MCP: `custom_fields`)"
            ),
                Some(copied) => format!(
                    "Failed to clone {original}, whose parent {copied} the clone keeps: remove it \
                 with `--set-field parent=` (MCP: `custom_fields` {{\"parent\": null}}), or give \
                 another"
                ),
                None => format!("Failed to clone {original}"),
            };
            err.context(context)
        })
}

/// Refuses a planned clone that leaves empty a field its create screen
/// requires, saying how to fill it: `subtask` is the original of a sub-task's
/// clone, and `None` for the clone of the original itself. A clone that passes
/// takes the site's spelling of its issue type.
async fn check_required(
    client: &AtlassianClient,
    types: &[JiraIssueType],
    planned: &mut PlannedIssue,
    subtask: Option<&str>,
) -> Result<()> {
    let found = find_issue_type(types, &planned.create.project, &planned.create.issue_type)?;
    let issue = planned
        .create
        .new_issue(&planned.fields, planned.screen.as_ref());
    if let Some(refusal) = required_left_empty(client, found, &issue).await? {
        let original = &planned.original;
        match subtask {
            None => anyhow::bail!(
                "Failed to clone {original}: {refusal}. Give them to the clone with `--set-field \
                 NAME=VALUE` (MCP: `custom_fields`)"
            ),
            Some(subtask) => anyhow::bail!(
                "Failed to clone {subtask}: {refusal}. Give them to the sub-tasks' clones with \
                 `--subtask-field NAME=VALUE` (MCP: `subtask_custom_fields`); `--set-field` gives \
                 them no value"
            ),
        }
    }
    planned.create.issue_type.clone_from(&found.name);
    Ok(())
}

/// The clone of the original as the parent of its sub-tasks' clones, of which
/// there are `count`. Refuses a clone that could not have them, so that none is
/// left without them.
fn parent_of_subtask_clones(
    types: &[JiraIssueType],
    top: &PlannedIssue,
    count: usize,
) -> Result<ParentIssue> {
    let create = &top.create;
    let issue_type = find_issue_type(types, &create.project, &create.issue_type)?;
    let original = &top.original;
    if !holds_subtasks(issue_type) {
        anyhow::bail!(
            "the {count} sub-task(s) of {original} cannot be cloned under a clone that is a {}: \
             clone it as a standard issue type with `--type` (MCP: `issue_type`), or without \
             `--with-subtasks` (MCP: `with_subtasks`)",
            issue_type.name
        );
    }
    Ok(ParentIssue {
        name: format!("the clone of {original}"),
        project: create.project.clone(),
        issue_type: issue_type.name.clone(),
        subtask: issue_type.subtask,
        level: issue_type.hierarchy_level,
    })
}

/// The sub-task type of `project` that `name` names, for the sub-tasks' clones.
fn chosen_subtask_type<'a>(
    types: &'a [JiraIssueType],
    project: &str,
    name: &str,
) -> Result<&'a JiraIssueType> {
    let found = find_issue_type(types, project, name)?;
    if !found.subtask {
        anyhow::bail!(
            "{:?} is not a sub-task type of project {project}; {}",
            found.name,
            subtask_types_of(types)
        );
    }
    Ok(found)
}

/// The type the clone of the sub-task `issue` takes in `project` when none is
/// chosen: its own where `project` has a sub-task type of that name, or else
/// the project's only sub-task type, which is warned of. With no sub-task type
/// there at all, its own, for [`check_subtask_clone`] to judge.
fn subtask_clone_type(
    types: &[JiraIssueType],
    project: &str,
    issue: &JiraIssue,
    warnings: &mut Vec<String>,
) -> Result<Option<String>> {
    let Some(own) = issue.issue_type.as_deref() else {
        return Ok(None);
    };
    let subtask_types: Vec<&JiraIssueType> = types.iter().filter(|t| t.subtask).collect();
    let has_own = subtask_types
        .iter()
        .any(|t| t.name.eq_ignore_ascii_case(own));
    match subtask_types.as_slice() {
        [only] if !has_own => {
            warnings.push(format!(
                "{}: its clone is a {:?}, the only sub-task type of project {project} you may \
                 create, as it has none called {own:?}",
                issue.key, only.name
            ));
            Ok(Some(only.name.clone()))
        }
        [_, _, ..] if !has_own => anyhow::bail!(
            "project {project} has no sub-task type {own:?}; {}. Name one for the sub-tasks' \
             clones with `--subtask-type` (MCP: `subtask_type`)",
            subtask_types_of(types)
        ),
        _ => Ok(Some(own.to_string())),
    }
}

/// Says which sub-task types are among `types`.
fn subtask_types_of(types: &[JiraIssueType]) -> String {
    let names: Vec<&str> = types
        .iter()
        .filter(|t| t.subtask)
        .map(|t| t.name.as_str())
        .collect();
    if names.is_empty() {
        "it has no sub-task type you may create".to_string()
    } else {
        format!("its sub-task types are: {}", names.join(", "))
    }
}

/// Refuses sub-task fields that set what the clone decides itself: the project,
/// the type, which `--subtask-type` names, and the parent, `parent`.
fn check_subtask_fields(planned: &PlannedIssue, parent: &str) -> Result<()> {
    // The clone's own values are not among the fields, but for the parent.
    let moved = planned
        .fields
        .get("parent")
        .is_some_and(|value| *value != serde_json::json!({ "key": parent }));
    let set = ["project", "issuetype"]
        .into_iter()
        .find(|id| planned.fields.contains_key(*id))
        .or(moved.then_some("parent"));
    if let Some(id) = set {
        anyhow::bail!(
            "`--subtask-field` (MCP: `subtask_custom_fields`) cannot set `{id}`: the sub-tasks' \
             clones go under the clone, in its project, as the type `--subtask-type` (MCP: \
             `subtask_type`) names"
        );
    }
    Ok(())
}

/// Refuses a sub-task's clone that Jira would refuse under `parent`, the clone
/// of the original.
fn check_subtask_clone(
    types: &[JiraIssueType],
    planned: &PlannedIssue,
    parent: &ParentIssue,
) -> Result<()> {
    let create = &planned.create;
    let child = find_issue_type(types, &create.project, &create.issue_type)?;
    if planned.fields.contains_key("parent") {
        return check_under(child, &create.project, parent);
    }
    if child.subtask {
        anyhow::bail!(
            "the create screen of {} {} has no parent field, so the clone cannot be put under {}",
            create.project,
            child.name,
            parent.name
        );
    }
    Ok(())
}

/// What stands in a dry run for the key of the clone of `key`, not yet made.
fn clone_placeholder(key: &str) -> String {
    format!("<clone of {key}>")
}

/// An original as read for cloning.
struct Original {
    issue: JiraIssue,
    /// The original's edit screen, which says which fields people set.
    editable: EditMeta,
}

/// Reads `key` with every field, and its edit screen.
async fn read_original(client: &AtlassianClient, key: &str) -> Result<Original> {
    let issue = client
        .get_issue_with_fields(key, FieldSelection::All)
        .await
        .with_context(|| format!("Failed to read {key}, to clone it"))?;
    let editable = client
        .get_editmeta(key)
        .await
        .with_context(|| format!("Failed to read the edit screen of {key}, to clone it"))?;
    Ok(Original { issue, editable })
}

/// What differs for the clone of a sub-task.
struct AsSubtask<'a> {
    /// The parent it is created under.
    parent: &'a str,
    /// The type it is created as; the default when `None`.
    issue_type: Option<String>,
}

/// Plans the clone of one original. `subtask` is `None` for the clone of the
/// original itself, which keeps the original's parent while it stays in the
/// same project.
async fn plan_issue(
    client: &AtlassianClient,
    original: Original,
    options: &CloneOptions,
    subtask: Option<AsSubtask<'_>>,
    warnings: &mut Vec<String>,
) -> Result<PlannedIssue> {
    let Original {
        mut issue,
        editable,
    } = original;
    let key = issue.key.clone();
    let is_top = subtask.is_none();
    let links = if options.with_links {
        issue_links(&issue)
    } else {
        Vec::new()
    };
    let attachments = if options.with_attachments {
        issue_attachments(&issue)
    } else {
        Vec::new()
    };

    let own_project = project_of(&key).to_string();
    // The sub-tasks' clones go where the clone does.
    let project = options
        .project
        .clone()
        .unwrap_or_else(|| own_project.clone());
    let parent = match &subtask {
        Some(subtask) => Some(subtask.parent.to_string()),
        None => match issue.parent.take() {
            Some(parent)
                if project_of(&parent).eq_ignore_ascii_case(&project)
                    || project.eq_ignore_ascii_case(&own_project) =>
            {
                Some(parent)
            }
            Some(parent) => {
                warnings.push(format!(
                    "{key}: `parent` {parent} is not copied, as the clone is in project \
                     {project}; set one with --set-field parent=<KEY> (MCP: `custom_fields`)"
                ));
                None
            }
            None => None,
        },
    };
    let issue_type = match subtask {
        Some(subtask) => subtask.issue_type,
        None => options
            .issue_type
            .clone()
            .or_else(|| issue.issue_type.clone()),
    };
    let summary = if is_top {
        match (&options.summary, &options.summary_prefix) {
            (Some(summary), _) => summary.clone(),
            (None, prefix) => format!(
                "{}{}",
                prefix.as_deref().unwrap_or(DEFAULT_SUMMARY_PREFIX),
                issue.summary
            ),
        }
    } else {
        issue.summary.clone()
    };

    keep_copyable_fields(&mut issue, &editable);
    // The copied description is the document's body, which a field may not
    // set as well. The sub-tasks' documents cannot be edited, and one field is
    // for all of them, those with a description and those without.
    if !is_top && sets_field(&options.subtask_fields, "description") {
        issue.description_adf = None;
    }
    if !project.eq_ignore_ascii_case(&own_project) {
        give_by_name_alone(&mut issue);
    }
    if !is_top {
        // A field cleared on the clone is left out of its sub-tasks' clones
        // too, whose create screens it is not checked against.
        let cleared = cleared_fields(&options.set_fields);
        issue.custom_fields.retain(|field| {
            !cleared.iter().any(|name| {
                name.eq_ignore_ascii_case(&field.id) || name.eq_ignore_ascii_case(&field.name)
            })
        });
    }
    let mut document = issue_to_jfm_document(&issue, "")?;
    if let JfmFrontmatter::Jira(frontmatter) = &mut document.frontmatter {
        frontmatter.key.clear();
        frontmatter.status = None;
        frontmatter.project = Some(project);
        frontmatter.issue_type = issue_type;
        frontmatter.summary = summary;
        frontmatter.parent = parent;
    } // patchcov: coverage ignore-line reason="unreachable: issue_to_jfm_document always gives Jira frontmatter; llvm-cov counts this brace as the untaken else"
    let text = document.render()?;
    let set_fields = if is_top {
        options.set_fields.clone()
    } else {
        options.subtask_fields.clone()
    };
    let explicit_summary = options.summary.as_deref().filter(|_| is_top);
    let mut create = resolve_jira_create(&text, None, explicit_summary, None, set_fields)
        .map_err(|err| refused_by(err, RefusedBy::Clone))
        .with_context(|| format!("Failed to clone {key}"))?;
    // Replacing a copied value is asked for, not something to warn of.
    create.warn_overrides = false;
    // The document keys most fields by name alone. The clone also knows which
    // field each was read from, so that a value is not copied into another
    // field of its name. (Fields that share a name are keyed by ID.)
    create.source_ids = issue
        .custom_fields
        .iter()
        .map(|field| (field.name.clone(), field.id.clone()))
        .collect();
    let plan = plan_create_fields(client, &create)
        .await
        .map_err(|err| refused_by(err, RefusedBy::Clone))
        .with_context(|| format!("Failed to clone {key}"))?;
    warnings.extend(
        create
            .warnings()
            .into_iter()
            .chain(plan.warnings)
            .map(|warning| format!("{key}: {warning}")),
    );
    Ok(PlannedIssue {
        original: key,
        create,
        fields: plan.fields,
        screen: plan.screen,
        links,
        attachments,
    })
}

/// Whether one of `set_fields` names the field `name`, in any case.
fn sets_field(set_fields: &[(String, serde_norway::Value)], name: &str) -> bool {
    set_fields
        .iter()
        .any(|(given, _)| given.eq_ignore_ascii_case(name))
}

/// The names of the fields `set_fields` clears: those given null, or text
/// that is empty or only whitespace.
fn cleared_fields(set_fields: &[(String, serde_norway::Value)]) -> Vec<&str> {
    set_fields
        .iter()
        .filter(|(_, value)| match value {
            serde_norway::Value::Null => true,
            serde_norway::Value::String(text) => text.trim().is_empty(),
            _ => false,
        })
        .map(|(name, _)| name.as_str())
        .collect()
}

/// The project key of an issue key, the part before its last `-`.
fn project_of(key: &str) -> &str {
    key.rsplit_once('-').map_or(key, |(project, _)| project)
}

/// Leaves among the issue's fields those a clone copies as fields: the ones on
/// the original's edit screen (those people set) that the clone does not set
/// another way. When the edit screen lists nothing, as when the caller may
/// not edit the original, Jira's own read-only fields are left out instead.
/// The rank, and a "Restrict to" that restricts nothing, are left out too.
fn keep_copyable_fields(issue: &mut JiraIssue, editable: &EditMeta) {
    issue.custom_fields.retain(|field| {
        let id = field.id.as_str();
        if NOT_COPIED_AS_FIELDS.contains(&id) || is_unrestricted(id, &field.value) {
            return false;
        }
        if editable.fields.is_empty() {
            return !READ_ONLY_SYSTEM_FIELDS.contains(&id) && field.name != "Rank";
        }
        editable
            .fields
            .get(id)
            .is_some_and(|meta| meta.schema.custom.as_deref() != Some(RANK_CUSTOM_TYPE))
    });
}

/// Whether `id` is the issue's "Restrict to" field and it restricts nothing,
/// so there is nothing to report. A restriction the clone cannot copy is
/// reported, since the clone is then visible to more people than the original.
fn is_unrestricted(id: &str, value: &serde_json::Value) -> bool {
    id == "issuerestriction"
        && value
            .get("issuerestrictions")
            .and_then(serde_json::Value::as_object)
            .is_some_and(serde_json::Map::is_empty)
}

/// Gives components and versions, listed or single, as `{name}` alone, for a
/// clone in another project. Their IDs are the original project's: the clone's
/// create screen must have one of that name, or the plan refuses it before
/// anything is created.
fn give_by_name_alone(issue: &mut JiraIssue) {
    let by_name = |item: NamedItem<'_>| serde_json::json!({ "name": item.name });
    for field in &mut issue.custom_fields {
        if let Some(items) = NamedItem::list(&field.value) {
            field.value = items.into_iter().map(by_name).collect();
        } else if let Some(item) = NamedItem::from_json(&field.value) {
            field.value = by_name(item);
        }
    }
}

/// A field of the issue as read, by ID.
fn raw_field<'a>(issue: &'a JiraIssue, id: &str) -> Option<&'a serde_json::Value> {
    issue
        .custom_fields
        .iter()
        .find(|field| field.id == id)
        .map(|field| &field.value)
}

/// The keys of the issue's sub-tasks, in Jira's order.
fn subtask_keys(issue: &JiraIssue) -> Vec<String> {
    raw_field(issue, "subtasks")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|subtask| subtask.get("key")?.as_str().map(str::to_string))
        .collect()
}

/// The issue links of the issue, but for its `Cloners` links: what the
/// original was cloned from or into is not so of its clone, which has a
/// `Cloners` link of its own.
fn issue_links(issue: &JiraIssue) -> Vec<CopiedLink> {
    raw_field(issue, "issuelinks")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|link| {
            let link_type = link.get("type")?.get("name")?.as_str()?.to_string();
            if link_type.eq_ignore_ascii_case(CLONERS_LINK_TYPE) {
                return None;
            }
            let key_of = |end: &str| {
                link.get(end)
                    .and_then(|issue| issue.get("key"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            };
            // An issue's link names the issue at its other end: an
            // `outwardIssue` is one the original points at.
            match (key_of("outwardIssue"), key_of("inwardIssue")) {
                (Some(other), _) => Some(CopiedLink {
                    link_type,
                    other,
                    original_is_inward: true,
                }),
                (None, Some(other)) => Some(CopiedLink {
                    link_type,
                    other,
                    original_is_inward: false,
                }),
                (None, None) => None,
            }
        })
        .collect()
}

/// The attachments of the issue.
fn issue_attachments(issue: &JiraIssue) -> Vec<CopiedAttachment> {
    raw_field(issue, "attachment")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|attachment| {
            let text = |name: &str| {
                attachment
                    .get(name)
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            };
            Some(CopiedAttachment {
                id: text("id")?,
                filename: text("filename")?,
                size: attachment
                    .get("size")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or_default(),
                content_url: text("content")?,
            })
        })
        .collect()
}

// ── output ─────────────────────────────────────────────────────────────────

/// A link a clone makes, as `jira link create` takes one: the `inward` issue
/// is the one the type's outward description is said of.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, Hash)]
pub struct CloneLink {
    /// The link type's name.
    #[serde(rename = "type")]
    pub link_type: String,
    /// The link's inward issue.
    pub inward: String,
    /// The link's outward issue.
    pub outward: String,
}

/// Every link each issue's clone gets, in the order of `issues`: the
/// `Cloners` link to its original first, then the copied ones. `clone_of`
/// gives the key of the clone of an original that has one, so a link between
/// two issues of the clone (an issue and its sub-task, or two sub-tasks) joins
/// their clones, and is made once, though both ends list it. An issue with no
/// clone gets no links.
fn tree_links(
    issues: &[PlannedIssue],
    clone_of: impl Fn(&str) -> Option<String>,
) -> Vec<Vec<CloneLink>> {
    let mut made = HashSet::new();
    issues
        .iter()
        .map(|planned| {
            let Some(clone) = clone_of(&planned.original) else {
                return Vec::new();
            };
            let cloners = CloneLink {
                link_type: CLONERS_LINK_TYPE.to_string(),
                inward: clone.clone(),
                outward: planned.original.clone(),
            };
            let copied = planned.links.iter().map(|link| {
                let other = clone_of(&link.other).unwrap_or_else(|| link.other.clone());
                let (inward, outward) = if link.original_is_inward {
                    (clone.clone(), other)
                } else {
                    (other, clone.clone())
                };
                CloneLink {
                    link_type: link.link_type.clone(),
                    inward,
                    outward,
                }
            });
            std::iter::once(cloners)
                .chain(copied)
                .filter(|link| made.insert(link.clone()))
                .collect()
        })
        .collect()
}

/// A request a dry run shows.
#[derive(Debug, Serialize)]
struct RequestPreview {
    method: &'static str,
    path: String,
    body: serde_json::Value,
}

/// An attachment a dry run would copy.
#[derive(Debug, Serialize)]
struct AttachmentPreview {
    filename: String,
    size: u64,
}

/// One clone a dry run would create.
#[derive(Debug, Serialize)]
struct ClonePreview {
    original: String,
    create: RequestPreview,
    links: Vec<CloneLink>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<AttachmentPreview>,
}

/// What a dry run shows.
#[derive(Debug, Serialize)]
struct ClonePlanPreview<'a> {
    dry_run: bool,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    warnings: &'a [String],
    clones: Vec<ClonePreview>,
}

impl ClonePlan {
    /// The issues, links and attachments the clone would create, as YAML.
    ///
    /// # Errors
    ///
    /// When the preview cannot be serialized.
    pub fn dry_run_yaml(&self) -> Result<String> {
        serde_norway::to_string(&self.preview()?)
            .context("Failed to serialize the clone preview as YAML")
    }

    /// What a dry run shows, to serialize.
    pub(crate) fn preview(&self) -> Result<impl Serialize + '_> {
        let originals: HashSet<&str> = self.issues.iter().map(|i| i.original.as_str()).collect();
        let links = tree_links(&self.issues, |key| {
            originals.contains(key).then(|| clone_placeholder(key))
        });
        let clones = self
            .issues
            .iter()
            .zip(links)
            .map(|(planned, links)| {
                Ok(ClonePreview {
                    original: planned.original.clone(),
                    create: RequestPreview {
                        method: "POST",
                        path: "/rest/api/3/issue".to_string(),
                        body: create_body(planned)?,
                    },
                    links,
                    attachments: planned
                        .attachments
                        .iter()
                        .map(|a| AttachmentPreview {
                            filename: a.filename.clone(),
                            size: a.size,
                        })
                        .collect(),
                })
            })
            .collect::<Result<Vec<_>>>()?; // patchcov: coverage ignore-line reason="create_body fails only if serializing a JSON value fails, which it cannot"
        Ok(ClonePlanPreview {
            dry_run: true,
            warnings: &self.warnings,
            clones,
        })
    }
}

/// The body of the create request for `planned`, as
/// [`AtlassianClient::create_issue_with_custom_fields`] sends it.
fn create_body(planned: &PlannedIssue) -> Result<serde_json::Value> {
    let create = &planned.create;
    let mut fields = serde_json::Map::new();
    fields.insert(
        "project".to_string(),
        serde_json::json!({ "key": create.project }),
    );
    fields.insert(
        "issuetype".to_string(),
        serde_json::json!({ "name": create.issue_type }),
    );
    if let Some(summary) = create.summary_for(&planned.fields) {
        fields.insert("summary".to_string(), summary.into());
    }
    if let Some(adf) = create.description_adf(&planned.fields) {
        fields.insert(
            "description".to_string(),
            serde_json::to_value(adf).context("Failed to serialize ADF document")?,
        );
    }
    if !create.labels.is_empty() {
        fields.insert("labels".to_string(), serde_json::to_value(&create.labels)?);
    }
    for (id, value) in &planned.fields {
        fields.insert(id.clone(), value.clone());
    }
    Ok(serde_json::json!({ "fields": fields }))
}

/// One issue a clone created.
#[derive(Debug, Clone, Serialize)]
pub struct ClonedIssue {
    /// The key of the issue it is a clone of.
    pub original: String,
    /// The clone's key.
    pub key: String,
    /// The clone's API URL.
    pub self_url: String,
    /// The links made: the `Cloners` link and the copied ones.
    pub links: Vec<CloneLink>,
    /// The file names of the attachments copied.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<String>,
}

/// What a clone did.
#[derive(Debug, Clone, Serialize)]
pub struct CloneReport {
    /// What was not copied, one sentence each.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// What failed after the clone was created, one sentence each. Jira has
    /// no transactions, so what was made stays.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<String>,
    /// The issues created: the clone, then its sub-tasks' clones.
    pub clones: Vec<ClonedIssue>,
}

impl CloneReport {
    /// The report as YAML.
    ///
    /// # Errors
    ///
    /// When it cannot be serialized.
    pub fn to_yaml(&self) -> Result<String> {
        serde_norway::to_string(self).context("Failed to serialize the clone report as YAML")
    }

    /// What the clone made and what it did not, in one line: the record of a
    /// cancelled call.
    #[must_use]
    pub fn progress(&self) -> String {
        let clones: Vec<String> = self
            .clones
            .iter()
            .map(|clone| {
                let mut made = format!("{} as a clone of {}", clone.key, clone.original);
                let links: Vec<String> = clone
                    .links
                    .iter()
                    .map(|link| format!("{} {} {}", link.inward, link.link_type, link.outward))
                    .collect();
                if !links.is_empty() {
                    made.push_str(&format!(", linked {}", links.join(" and ")));
                }
                if !clone.attachments.is_empty() {
                    made.push_str(&format!(", attached {}", clone.attachments.join(" and ")));
                }
                made
            })
            .collect();
        let mut progress = format!("Created {}.", clones.join("; "));
        if !self.failed.is_empty() {
            progress.push_str(&format!(" Not done: {}", self.failed.join("; ")));
        }
        progress
    }
}

// ── the clone ──────────────────────────────────────────────────────────────

/// Creates every issue of `plan`, then links each to its original and copies
/// its links and attachments.
///
/// A cancelled clone ([`interrupt::requested`]) sends no further write: what
/// it did not make is listed in [`CloneReport::failed`].
///
/// # Errors
///
/// When the first clone cannot be created, or the clone is cancelled before
/// it is sent ([`Cancelled`]); nothing was created then. Any later failure (a
/// sub-task's clone, a link, an attachment) is listed in
/// [`CloneReport::failed`], and the rest goes on.
pub async fn run_clone(client: &AtlassianClient, plan: ClonePlan) -> Result<CloneReport> {
    let ClonePlan {
        mut issues,
        warnings,
    } = plan;
    let mut report = CloneReport {
        warnings,
        failed: Vec::new(),
        clones: Vec::new(),
    };

    // Every issue first, so that links between them can join their clones.
    let mut created: Vec<Option<ClonedIssue>> = Vec::with_capacity(issues.len());
    for planned in &mut issues {
        if interrupt::requested() {
            if created.is_empty() {
                return Err(Cancelled(NOTHING_SUBMITTED.to_string()).into());
            }
            report.failed.push(format!(
                "sub-task {} was not cloned: {NOT_SENT}",
                planned.original
            ));
            created.push(None);
            continue;
        }
        if let Some(top) = created.first().and_then(Option::as_ref) {
            if planned.fields.contains_key("parent") {
                planned
                    .fields
                    .insert("parent".to_string(), serde_json::json!({ "key": top.key }));
            }
        }
        let create = &planned.create;
        match create_planned_jira_issue(client, create, &create.issue_type, &planned.fields).await {
            Ok(issue) => created.push(Some(ClonedIssue {
                original: planned.original.clone(),
                key: issue.key,
                self_url: issue.self_url,
                links: Vec::new(),
                attachments: Vec::new(),
            })),
            Err(err) if created.is_empty() => {
                return Err(err.context(format!("Failed to clone {}", planned.original)));
            }
            Err(err) => {
                report.failed.push(format!(
                    "sub-task {} {}: {err:#}",
                    planned.original,
                    if is_unconfirmed(&err) {
                        "may or may not have been cloned"
                    } else {
                        "was not cloned"
                    }
                ));
                created.push(None);
            }
        }
    }

    let clone_of = |key: &str| {
        issues
            .iter()
            .zip(&created)
            .find(|(planned, _)| planned.original == key)
            .and_then(|(_, clone)| clone.as_ref().map(|c| c.key.clone()))
    };
    let links = tree_links(&issues, clone_of);
    for ((planned, clone), links) in issues.iter().zip(created).zip(links) {
        let Some(mut clone) = clone else {
            continue;
        };
        for link in links {
            let made = if interrupt::requested() {
                Err(anyhow::anyhow!(NOT_SENT))
            } else {
                client
                    .create_issue_link(&link.link_type, &link.inward, &link.outward)
                    .await
            };
            match made {
                Ok(()) => clone.links.push(link),
                Err(err) => report.failed.push(format!(
                    "link {} {} {} was not made: {err:#}",
                    link.inward, link.link_type, link.outward
                )),
            }
        }
        if !planned.attachments.is_empty() {
            let (names, failed) =
                copy_attachments(client, &planned.attachments, &planned.original, &clone.key).await;
            clone.attachments = names;
            report.failed.extend(failed);
        }
        report.clones.push(clone);
    }
    Ok(report)
}

/// Downloads each attachment into a temporary directory and uploads those
/// downloaded to `key` in one request, each under its own name. Returns the names
/// uploaded, and what failed, one sentence each. A cancelled copy downloads
/// no more and uploads nothing.
async fn copy_attachments(
    client: &AtlassianClient,
    attachments: &[CopiedAttachment],
    original: &str,
    key: &str,
) -> (Vec<String>, Vec<String>) {
    let mut failed = Vec::new();
    let dir = match tempfile::tempdir() {
        Ok(dir) => dir,
        Err(err) => {
            // patchcov: coverage ignore reason="creating a temporary directory fails only if the OS temp dir is unusable, which a test cannot arrange without breaking every other test"
            failed.push(format!(
                "the attachments of {original} were not copied to {key}: Failed to create a \
                 temporary directory: {err}"
            ));
            return (Vec::new(), failed);
            // patchcov: coverage end
        }
    };
    let mut files: Vec<(PathBuf, String)> = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        if interrupt::requested() {
            break;
        }
        match download_attachment(client, attachment, dir.path()).await {
            Ok(path) => files.push((path, upload_filename(&attachment.filename, &attachment.id))),
            Err(err) => failed.push(format!(
                "attachment {} of {original} was not copied to {key}: {err:#}",
                attachment.filename
            )),
        }
    }
    if interrupt::requested() {
        failed.push(format!(
            "the attachments of {original} were not copied to {key}: {NOT_SENT}"
        ));
        return (Vec::new(), failed);
    }
    if files.is_empty() {
        return (Vec::new(), failed);
    }
    match client.upload_attachments_named(key, &files).await {
        Ok(uploaded) => (uploaded.into_iter().map(|a| a.filename).collect(), failed),
        Err(err) => {
            let copied = if is_unconfirmed(&err) {
                "may or may not have been copied"
            } else {
                "were not copied"
            };
            failed.push(format!(
                "the attachments of {original} {copied} to {key}: {err:#}"
            ));
            (Vec::new(), failed)
        }
    }
}

/// Downloads `attachment` into `dir`, to a file named after its ID, and
/// returns the file's path. Its name stays off the disk: not every filesystem
/// can hold it, and Windows reads some as a device or as part of another file
/// (rust-works/jiraiya#619).
async fn download_attachment(
    client: &AtlassianClient,
    attachment: &CopiedAttachment,
    dir: &std::path::Path,
) -> Result<PathBuf> {
    let bytes = client.get_bytes(&attachment.content_url).await?;
    let path = dir.join(id_component(&attachment.id));
    std::fs::File::create_new(&path)
        .and_then(|mut file| file.write_all(&bytes))
        .with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod test_mocks {
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Mocks a Task `PROJ-1` summarised "Original", with nothing else on it,
    /// its create screen, and its clone's create (as `PROJ-10`, answered with
    /// `create_status`) and links (answered with `link_status`).
    pub(crate) async fn mount_plain_clone(
        server: &MockServer,
        create_status: u16,
        link_status: u16,
    ) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(query_param("fields", "*all"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "key": "PROJ-1",
                "fields": {"summary": "Original", "issuetype": {"name": "Task"}}
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"fields": {}})))
            .mount(server)
            .await;
        crate::test_support::mount_create_screen(
            server,
            "PROJ",
            "Task",
            json!({"summary": {"name": "Summary", "schema": {"type": "string"}}}),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .respond_with(ResponseTemplate::new(create_status).set_body_json(json!({
                "id": "100", "key": "PROJ-10",
                "self": "https://example.atlassian.net/rest/api/3/issue/100"
            })))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issueLink"))
            .respond_with(ResponseTemplate::new(link_status))
            .mount(server)
            .await;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::interrupt::test_support::{cancelled, CancelOnRequest};
    use crate::atlassian::jira_deployment::ServerDcUnsupported;
    use crate::atlassian::jira_types::JiraCustomField;
    use crate::test_support::mount_issue_place;
    use serde_json::{json, Value};
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{body_partial_json, method, path, query_param};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    const ACCOUNT: &str = "5b10ac8d82e05b22cc7d4ef5";
    const REVIEWER: &str = "5b10a2844c20165700ede21f";

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap()
    }

    /// A field of a create or edit screen.
    fn screen_field(name: &str, schema: Value) -> Value {
        json!({ "name": name, "schema": schema, "required": false })
    }

    /// The create screen of a Task.
    fn task_screen() -> Value {
        json!({
            "summary": screen_field("Summary", json!({"type": "string", "system": "summary"})),
            "description": screen_field("Description", json!({"type": "string", "system": "description"})),
            "labels": screen_field("Labels", json!({"type": "array", "items": "string", "system": "labels"})),
            "priority": screen_field("Priority", json!({"type": "priority", "system": "priority"})),
            "assignee": screen_field("Assignee", json!({"type": "user", "system": "assignee"})),
            "parent": screen_field("Parent", json!({"type": "issuelink", "system": "parent"})),
            "customfield_100": screen_field("Story Points", json!({
                "type": "number",
                "custom": "com.atlassian.jira.plugin.system.customfieldtypes:float",
                "customId": 100
            })),
            "customfield_101": screen_field("Reviewer", json!({
                "type": "user",
                "custom": "com.atlassian.jira.plugin.system.customfieldtypes:userpicker",
                "customId": 101
            })),
            "fixVersions": {
                "name": "Fix versions",
                "schema": {"type": "array", "items": "version", "system": "fixVersions"},
                "allowedValues": [{"id": "10", "name": "1.0"}]
            },
            "components": {
                "name": "Components",
                "schema": {"type": "array", "items": "component", "system": "components"},
                "allowedValues": [{"id": "20", "name": "Backend"}]
            }
        })
    }

    /// The create screen of a Sub-task.
    fn subtask_screen() -> Value {
        json!({
            "summary": screen_field("Summary", json!({"type": "string", "system": "summary"})),
            "description": screen_field("Description", json!({"type": "string", "system": "description"})),
            "parent": screen_field("Parent", json!({"type": "issuelink", "system": "parent"})),
        })
    }

    /// Mocks the create screens of `project`: each `(type, id, fields)`.
    async fn mount_screens(server: &MockServer, project: &str, types: &[(&str, &str, Value)]) {
        let listed: Vec<Value> = types
            .iter()
            .map(|(name, id, _)| {
                let subtask = name.replace('-', "").to_lowercase().ends_with("subtask");
                json!({"id": id, "name": name, "subtask": subtask})
            })
            .collect();
        Mock::given(method("GET"))
            .and(path(format!(
                "/rest/api/3/issue/createmeta/{project}/issuetypes"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "startAt": 0, "maxResults": 100, "total": listed.len(), "issueTypes": listed
            })))
            .mount(server)
            .await;
        for (_, id, fields) in types {
            let fields: Vec<Value> = fields
                .as_object()
                .unwrap()
                .iter()
                .map(|(field_id, field)| {
                    let mut field = field.clone();
                    field["fieldId"] = json!(field_id);
                    field
                })
                .collect();
            Mock::given(method("GET"))
                .and(path(format!(
                    "/rest/api/3/issue/createmeta/{project}/issuetypes/{id}"
                )))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "startAt": 0, "maxResults": 100, "total": fields.len(), "fields": fields
                })))
                .mount(server)
                .await;
        }
    }

    /// Mocks the read of issue `key` with every field, and its edit screen.
    async fn mount_issue(server: &MockServer, key: &str, fields: Value, editable: Value) {
        let names: serde_json::Map<String, Value> = fields
            .as_object()
            .unwrap()
            .keys()
            .map(|id| (id.clone(), json!(display_name(id))))
            .collect();
        Mock::given(method("GET"))
            .and(path(format!("/rest/api/3/issue/{key}")))
            .and(query_param("fields", "*all"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "1", "key": key, "fields": fields, "names": names
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/rest/api/3/issue/{key}/editmeta")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "fields": editable })))
            .mount(server)
            .await;
    }

    /// The display name the mocks give field `id`.
    fn display_name(id: &str) -> &str {
        match id {
            "customfield_100" => "Story Points",
            "customfield_101" => "Reviewer",
            "customfield_102" | "customfield_105" => "Team notes",
            "customfield_103" => "Old rank",
            "customfield_104" | "customfield_9" => "Rank",
            "issuerestriction" => "Restrict to",
            "fixVersions" => "Fix versions",
            "components" => "Components",
            "created" => "Created",
            "issuelinks" => "Linked Issues",
            "attachment" => "Attachment",
            "subtasks" => "Sub-tasks",
            "timetracking" => "Time tracking",
            "customfield_106" => "Region",
            "customfield_107" => "Sprint",
            "customfield_10500" => "Team",
            other => other,
        }
    }

    /// The edit screen of the original: the fields people set on it.
    fn original_edit_screen() -> Value {
        json!({
            "summary": screen_field("Summary", json!({"type": "string"})),
            "customfield_100": screen_field("Story Points", json!({"type": "number"})),
            "customfield_101": screen_field("Reviewer", json!({"type": "user"})),
            "customfield_102": screen_field("Team notes", json!({"type": "string"})),
            "customfield_104": screen_field("Rank", json!({
                "type": "any", "custom": "com.pyxis.greenhopper.jira:gh-lexo-rank"
            })),
            "issuerestriction": screen_field("Restrict to", json!({"type": "issuerestriction"})),
            "fixVersions": screen_field("Fix versions", json!({"type": "array", "items": "version"})),
            "components": screen_field("Components", json!({"type": "array", "items": "component"})),
            "issuelinks": screen_field("Linked Issues", json!({"type": "array", "items": "issuelinks"})),
            "attachment": screen_field("Attachment", json!({"type": "array", "items": "attachment"})),
        })
    }

    fn adf(text: &str) -> Value {
        json!({"type": "doc", "version": 1, "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": text}]}
        ]})
    }

    /// The fields of the original, `PROJ-1`.
    fn original_fields(server: &MockServer) -> Value {
        json!({
            "summary": "Original",
            "description": adf("The body"),
            "issuetype": {"name": "Task"},
            "status": {"name": "In Progress"},
            "project": {"key": "PROJ"},
            "labels": ["backend"],
            "priority": {"name": "Medium"},
            "assignee": {"accountId": ACCOUNT, "displayName": "Ann", "accountType": "atlassian"},
            "customfield_100": 5,
            "customfield_101": {"accountId": REVIEWER, "displayName": "Rev", "accountType": "atlassian"},
            "customfield_102": "notes",
            "customfield_103": "0|i0000:",
            "customfield_104": "0|i0001:",
            "issuerestriction": {"issuerestrictions": {}, "shouldDisplay": true},
            "created": "2026-01-01T00:00:00.000+0000",
            "fixVersions": [{
                "id": "10", "name": "1.0", "released": false,
                "self": format!("{}/rest/api/3/version/10", server.uri())
            }],
            "components": [{
                "id": "20", "name": "Backend",
                "self": format!("{}/rest/api/3/component/20", server.uri())
            }],
            "issuelinks": [
                {"id": "1", "type": {"name": "Blocks"}, "outwardIssue": {"key": "PROJ-5"}},
                {"id": "2", "type": {"name": "Relates"}, "inwardIssue": {"key": "PROJ-6"}},
                {"id": "3", "type": {"name": "Cloners"}, "inwardIssue": {"key": "PROJ-7"}}
            ],
            "attachment": [{
                "id": "30", "filename": "note.txt", "size": 5, "mimeType": "text/plain",
                "content": format!("{}/rest/api/3/attachment/content/30", server.uri())
            }],
            "subtasks": [{"key": "PROJ-2", "fields": {"summary": "Sub"}}]
        })
    }

    /// Mocks everything a clone of `PROJ-1` with its sub-task `PROJ-2` reads.
    async fn mount_original(server: &MockServer) {
        mount_issue(
            server,
            "PROJ-1",
            original_fields(server),
            original_edit_screen(),
        )
        .await;
        mount_issue(
            server,
            "PROJ-2",
            json!({
                "summary": "Sub",
                "issuetype": {"name": "Sub-task"},
                "parent": {"key": "PROJ-1", "fields": {"summary": "Original"}},
                "created": "2026-01-01T00:00:00.000+0000"
            }),
            json!({}),
        )
        .await;
        mount_screens(
            server,
            "PROJ",
            &[
                ("Task", "10001", task_screen()),
                ("Sub-task", "10002", subtask_screen()),
            ],
        )
        .await;
        crate::test_support::mount_project_priorities(server, "PROJ", &["High", "Medium"]).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"id": "customfield_102", "name": "Team notes", "custom": true},
                {"id": "customfield_103", "name": "Rank", "custom": true}
            ])))
            .mount(server)
            .await;
    }

    /// Mocks the create of the issue whose summary is `summary` as `key`.
    async fn mount_create(server: &MockServer, summary: &str, key: &str) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(body_partial_json(json!({"fields": {"summary": summary}})))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "id": "100", "key": key, "self": format!("https://example.atlassian.net/rest/api/3/issue/{key}")
            })))
            .mount(server)
            .await;
    }

    async fn mount_links(server: &MockServer, status: u16) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issueLink"))
            .respond_with(ResponseTemplate::new(status))
            .mount(server)
            .await;
    }

    async fn mount_attachment_copy(server: &MockServer, key: &str) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/attachment/content/30"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello".to_vec()))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/rest/api/3/issue/{key}/attachments")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                "id": "31", "filename": "note.txt", "size": 5, "mimeType": "text/plain",
                "content": "https://example.atlassian.net/rest/api/3/attachment/content/31"
            }])))
            .mount(server)
            .await;
    }

    fn everything() -> CloneOptions {
        CloneOptions {
            with_subtasks: true,
            with_links: true,
            with_attachments: true,
            ..CloneOptions::default()
        }
    }

    async fn requests(server: &MockServer, verb: &str, at: &str) -> Vec<Request> {
        server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method.as_str() == verb && r.url.path() == at)
            .collect()
    }

    async fn json_bodies(server: &MockServer, verb: &str, at: &str) -> Vec<Value> {
        requests(server, verb, at)
            .await
            .iter()
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn clones_an_issue_with_its_subtasks_links_and_attachments() {
        let server = MockServer::start().await;
        mount_original(&server).await;
        mount_create(&server, "CLONE - Original", "PROJ-10").await;
        mount_create(&server, "Sub", "PROJ-11").await;
        mount_links(&server, 201).await;
        mount_attachment_copy(&server, "PROJ-10").await;
        let client = client(&server);

        let plan = plan_clone(&client, "PROJ-1", &everything()).await.unwrap();
        let report = run_clone(&client, plan).await.unwrap();

        let creates = json_bodies(&server, "POST", "/rest/api/3/issue").await;
        assert_eq!(creates.len(), 2);
        assert_eq!(
            creates[0],
            json!({"fields": {
                "project": {"key": "PROJ"},
                "issuetype": {"name": "Task"},
                "summary": "CLONE - Original",
                "description": adf("The body"),
                "labels": ["backend"],
                "priority": {"name": "Medium"},
                "assignee": {"accountId": ACCOUNT},
                "customfield_100": 5,
                "customfield_101": {"accountId": REVIEWER},
                "fixVersions": [{"id": "10"}],
                "components": [{"id": "20"}]
            }})
        );
        assert_eq!(
            creates[1],
            json!({"fields": {
                "project": {"key": "PROJ"},
                "issuetype": {"name": "Sub-task"},
                "summary": "Sub",
                // As `jira create` sends a document with no body.
                "description": {"type": "doc", "version": 1, "content": []},
                "parent": {"key": "PROJ-10"}
            }})
        );

        let links = json_bodies(&server, "POST", "/rest/api/3/issueLink").await;
        let link = |kind: &str, inward: &str, outward: &str| json!({"type": {"name": kind}, "inwardIssue": {"key": inward}, "outwardIssue": {"key": outward}});
        assert_eq!(
            links,
            vec![
                link("Cloners", "PROJ-10", "PROJ-1"),
                link("Blocks", "PROJ-10", "PROJ-5"),
                link("Relates", "PROJ-6", "PROJ-10"),
                link("Cloners", "PROJ-11", "PROJ-2"),
            ]
        );

        let uploads = requests(&server, "POST", "/rest/api/3/issue/PROJ-10/attachments").await;
        assert_eq!(uploads.len(), 1);
        let upload = String::from_utf8_lossy(&uploads[0].body);
        assert!(upload.contains("filename=\"note.txt\""), "{upload}");
        assert!(upload.contains("hello"), "{upload}");
        assert_eq!(
            uploads[0].headers.get("X-Atlassian-Token").unwrap(),
            "no-check"
        );

        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert_eq!(report.clones.len(), 2);
        assert_eq!(report.clones[0].key, "PROJ-10");
        assert_eq!(report.clones[0].attachments, vec!["note.txt"]);
        assert_eq!(report.clones[0].links.len(), 3);
        assert_eq!(report.clones[1].original, "PROJ-2");
        assert_eq!(report.clones[1].key, "PROJ-11");
        // A field off the create screen is named; read-only ones are not.
        let warnings = report.warnings.join("\n");
        assert!(warnings.contains("`Team notes`"), "{warnings}");
        assert!(!warnings.contains("Rank"), "{warnings}");
        assert!(!warnings.contains("Created"), "{warnings}");
        assert!(!warnings.contains("Restrict to"), "{warnings}");
        let yaml = report.to_yaml().unwrap();
        assert!(yaml.contains("key: PROJ-10"), "{yaml}");
        assert!(!yaml.contains("failed"), "{yaml}");
    }

    #[tokio::test]
    async fn a_copied_attachment_keeps_the_characters_of_its_name() {
        let server = MockServer::start().await;
        mount_attachment_copy(&server, "PROJ-10").await;
        // A download saved for the user would drop the mark
        // (rust-works/jiraiya#587); the copy on the site keeps it.
        let attachment = CopiedAttachment {
            id: "30".to_string(),
            filename: "a\u{200f}b.txt".to_string(),
            size: 5,
            content_url: format!("{}/rest/api/3/attachment/content/30", server.uri()),
        };

        let (_, failed) =
            copy_attachments(&client(&server), &[attachment], "PROJ-1", "PROJ-10").await;

        assert!(failed.is_empty(), "{failed:?}");
        let uploads = requests(&server, "POST", "/rest/api/3/issue/PROJ-10/attachments").await;
        let upload = String::from_utf8_lossy(&uploads[0].body);
        assert!(upload.contains("filename=\"a\u{200f}b.txt\""), "{upload}");
    }

    #[tokio::test]
    async fn a_copied_attachment_keeps_a_name_windows_cannot_give_a_file() {
        let server = MockServer::start().await;
        mount_attachment_copy(&server, "PROJ-10").await;
        let attachments: Vec<CopiedAttachment> = ["NUL", "ab:c?.png", "a.txt."]
            .iter()
            .enumerate()
            .map(|(n, filename)| CopiedAttachment {
                id: format!("3{n}"),
                filename: (*filename).to_string(),
                size: 5,
                content_url: format!("{}/rest/api/3/attachment/content/30", server.uri()),
            })
            .collect();

        let (_, failed) =
            copy_attachments(&client(&server), &attachments, "PROJ-1", "PROJ-10").await;

        assert!(failed.is_empty(), "{failed:?}");
        let uploads = requests(&server, "POST", "/rest/api/3/issue/PROJ-10/attachments").await;
        let upload = String::from_utf8_lossy(&uploads[0].body);
        for name in ["NUL", "ab:c?.png", "a.txt."] {
            assert!(upload.contains(&format!("filename=\"{name}\"")), "{upload}");
        }
        // The type still comes from the name, and each part carries the bytes.
        assert!(upload.contains("Content-Type: image/png"), "{upload}");
        assert_eq!(upload.matches("hello").count(), 3, "{upload}");
    }

    #[tokio::test]
    async fn an_attachment_whose_temporary_file_cannot_be_written_is_reported() {
        let server = MockServer::start().await;
        mount_attachment_copy(&server, "PROJ-10").await;
        // Two of one ID share a temporary file, which is never written twice.
        let attachments: Vec<CopiedAttachment> = ["one.txt", "two.txt"]
            .iter()
            .map(|filename| CopiedAttachment {
                id: "30".to_string(),
                filename: (*filename).to_string(),
                size: 5,
                content_url: format!("{}/rest/api/3/attachment/content/30", server.uri()),
            })
            .collect();

        let (_, failed) =
            copy_attachments(&client(&server), &attachments, "PROJ-1", "PROJ-10").await;

        assert_eq!(failed.len(), 1, "{failed:?}");
        assert!(
            failed[0].starts_with("attachment two.txt of PROJ-1 was not copied to PROJ-10: ")
                && failed[0].contains("Failed to write"),
            "{failed:?}"
        );
        let uploads = requests(&server, "POST", "/rest/api/3/issue/PROJ-10/attachments").await;
        let upload = String::from_utf8_lossy(&uploads[0].body);
        assert!(upload.contains("filename=\"one.txt\""), "{upload}");
        assert!(!upload.contains("two.txt"), "{upload}");
    }

    #[tokio::test]
    async fn a_dry_run_shows_the_clone_and_creates_nothing() {
        let server = MockServer::start().await;
        mount_original(&server).await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let client = client(&server);

        let plan = plan_clone(&client, "PROJ-1", &everything()).await.unwrap();
        let yaml = plan.dry_run_yaml().unwrap();

        let preview: Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(preview["dry_run"], json!(true));
        let clones = preview["clones"].as_array().unwrap();
        assert_eq!(clones.len(), 2);
        assert_eq!(clones[0]["original"], "PROJ-1");
        assert_eq!(clones[0]["create"]["method"], "POST");
        assert_eq!(clones[0]["create"]["path"], "/rest/api/3/issue");
        assert_eq!(
            clones[0]["create"]["body"]["fields"]["summary"],
            "CLONE - Original"
        );
        assert_eq!(
            clones[0]["links"][0],
            json!({"type": "Cloners", "inward": "<clone of PROJ-1>", "outward": "PROJ-1"})
        );
        assert_eq!(
            clones[0]["links"][2],
            json!({"type": "Relates", "inward": "PROJ-6", "outward": "<clone of PROJ-1>"})
        );
        assert_eq!(
            clones[0]["attachments"],
            json!([{"filename": "note.txt", "size": 5}])
        );
        assert_eq!(
            clones[1]["create"]["body"]["fields"]["parent"],
            json!({"key": "<clone of PROJ-1>"})
        );
        assert!(clones[1].get("attachments").is_none());
        assert!(preview["warnings"][0]
            .as_str()
            .unwrap()
            .starts_with("PROJ-1: "));
    }

    #[tokio::test]
    async fn without_the_flags_nothing_but_the_issue_and_its_cloners_link_is_made() {
        let server = MockServer::start().await;
        mount_original(&server).await;
        mount_create(&server, "CLONE - Original", "PROJ-10").await;
        mount_links(&server, 201).await;
        let client = client(&server);

        let plan = plan_clone(&client, "PROJ-1", &CloneOptions::default())
            .await
            .unwrap();
        let report = run_clone(&client, plan).await.unwrap();

        assert_eq!(report.clones.len(), 1);
        assert_eq!(
            json_bodies(&server, "POST", "/rest/api/3/issueLink").await,
            vec![
                json!({"type": {"name": "Cloners"}, "inwardIssue": {"key": "PROJ-10"}, "outwardIssue": {"key": "PROJ-1"}})
            ]
        );
        // The sub-task was not read, nor an attachment.
        assert!(requests(&server, "GET", "/rest/api/3/issue/PROJ-2")
            .await
            .is_empty());
        assert!(
            requests(&server, "GET", "/rest/api/3/attachment/content/30")
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn explicit_values_replace_the_copied_ones() {
        let server = MockServer::start().await;
        mount_original(&server).await;
        mount_create(&server, "Another", "PROJ-10").await;
        mount_links(&server, 201).await;
        let client = client(&server);
        let options = CloneOptions {
            summary: Some("Another".to_string()),
            set_fields: vec![
                ("Story Points".to_string(), "8".into()),
                // Clearing a copied value (#414).
                ("Fix versions".to_string(), "".into()),
                // A field copied under its name, given by ID, and one copied
                // as a frontmatter key.
                ("customfield_101".to_string(), ACCOUNT.into()),
                ("Labels".to_string(), "frontend".into()),
            ],
            ..CloneOptions::default()
        };

        let plan = plan_clone(&client, "PROJ-1", &options).await.unwrap();
        // Replacing a copied value is what was asked for (issue #507).
        assert!(
            !plan.warnings.iter().any(|w| w.contains("overrides it")),
            "{:?}",
            plan.warnings
        );
        run_clone(&client, plan).await.unwrap();

        let fields = &json_bodies(&server, "POST", "/rest/api/3/issue").await[0]["fields"];
        assert_eq!(fields["summary"], "Another");
        assert_eq!(fields["customfield_100"], 8);
        assert_eq!(fields["fixVersions"], json!([]));
        assert_eq!(fields["customfield_101"], json!({"accountId": ACCOUNT}));
        assert_eq!(fields["labels"], json!(["frontend"]));
    }

    #[tokio::test]
    async fn an_empty_prefix_keeps_the_summary() {
        let server = MockServer::start().await;
        mount_original(&server).await;
        let client = client(&server);
        let options = CloneOptions {
            summary_prefix: Some(String::new()),
            ..CloneOptions::default()
        };

        let plan = plan_clone(&client, "PROJ-1", &options).await.unwrap();

        let preview: Value = serde_norway::from_str(&plan.dry_run_yaml().unwrap()).unwrap();
        assert_eq!(
            preview["clones"][0]["create"]["body"]["fields"]["summary"],
            "Original"
        );
    }

    #[tokio::test]
    async fn a_summary_and_a_prefix_are_refused_before_anything_is_read() {
        let server = MockServer::start().await;
        let options = CloneOptions {
            summary: Some("A".to_string()),
            summary_prefix: Some("B".to_string()),
            ..CloneOptions::default()
        };

        let err = plan_clone(&client(&server), "PROJ-1", &options)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("not both"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_clone_is_refused_under_a_personal_access_token() {
        let server = MockServer::start().await;
        let client = crate::test_support::pat_client(&server.uri());

        let err = plan_clone(&client, "PROJ-1", &everything())
            .await
            .unwrap_err();

        let refused = err.downcast_ref::<ServerDcUnsupported>().unwrap();
        assert_eq!(refused.what, "Cloning a Jira issue");
        assert_eq!(refused.gap, ServerDcGap::RichText);
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_parent_is_not_copied_into_another_project() {
        let server = MockServer::start().await;
        mount_issue(
            &server,
            "PROJ-3",
            json!({
                "summary": "Story",
                "issuetype": {"name": "Task"},
                "parent": {"key": "PROJ-9", "fields": {"summary": "Epic"}}
            }),
            json!({}),
        )
        .await;
        mount_screens(&server, "OTHER", &[("Task", "10001", task_screen())]).await;
        let client = client(&server);
        let options = CloneOptions {
            project: Some("OTHER".to_string()),
            ..CloneOptions::default()
        };

        let plan = plan_clone(&client, "PROJ-3", &options).await.unwrap();

        let preview: Value = serde_norway::from_str(&plan.dry_run_yaml().unwrap()).unwrap();
        let fields = &preview["clones"][0]["create"]["body"]["fields"];
        assert_eq!(fields["project"], json!({"key": "OTHER"}));
        assert!(fields.get("parent").is_none(), "{fields}");
        assert!(
            plan.warnings[0].contains("`parent` PROJ-9 is not copied"),
            "{:?}",
            plan.warnings
        );
    }

    #[tokio::test]
    async fn the_parent_is_copied_within_the_project_and_the_type_can_change() {
        let server = MockServer::start().await;
        mount_issue(
            &server,
            "PROJ-3",
            json!({
                "summary": "Story",
                "issuetype": {"name": "Story"},
                "parent": {"key": "PROJ-9", "fields": {"summary": "Epic"}}
            }),
            json!({}),
        )
        .await;
        mount_screens(&server, "PROJ", &[("Task", "10001", task_screen())]).await;
        mount_issue_place(&server, "PROJ-9", "Epic").await;
        let client = client(&server);
        let options = CloneOptions {
            issue_type: Some("Task".to_string()),
            ..CloneOptions::default()
        };

        let plan = plan_clone(&client, "PROJ-3", &options).await.unwrap();

        let preview: Value = serde_norway::from_str(&plan.dry_run_yaml().unwrap()).unwrap();
        let fields = &preview["clones"][0]["create"]["body"]["fields"];
        assert_eq!(fields["issuetype"], json!({"name": "Task"}));
        assert_eq!(fields["parent"], json!({"key": "PROJ-9"}));
    }

    #[tokio::test]
    async fn without_an_edit_screen_only_jira_s_own_fields_are_left_out() {
        let server = MockServer::start().await;
        mount_issue(
            &server,
            "PROJ-3",
            json!({
                "summary": "Story",
                "issuetype": {"name": "Task"},
                "created": "2026-01-01T00:00:00.000+0000",
                "customfield_100": 3,
                "customfield_102": "notes"
            }),
            json!({}),
        )
        .await;
        mount_screens(&server, "PROJ", &[("Task", "10001", task_screen())]).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"id": "customfield_102", "name": "Team notes", "custom": true}
            ])))
            .mount(&server)
            .await;
        let client = client(&server);

        let plan = plan_clone(&client, "PROJ-3", &CloneOptions::default())
            .await
            .unwrap();

        let preview: Value = serde_norway::from_str(&plan.dry_run_yaml().unwrap()).unwrap();
        assert_eq!(
            preview["clones"][0]["create"]["body"]["fields"]["customfield_100"],
            3
        );
        let warnings = plan.warnings.join("\n");
        assert!(warnings.contains("`Team notes`"), "{warnings}");
        assert!(!warnings.contains("Created"), "{warnings}");
    }

    #[tokio::test]
    async fn a_value_the_target_rejects_stops_the_clone_before_anything_is_created() {
        let server = MockServer::start().await;
        mount_original(&server).await;
        // The other project has no version 1.0.
        let mut screen = task_screen();
        screen["fixVersions"]["allowedValues"] = json!([{"id": "11", "name": "2.0"}]);
        mount_screens(&server, "OTHER", &[("Task", "10001", screen)]).await;
        crate::test_support::mount_project_priorities(&server, "OTHER", &["Medium"]).await;
        let client = client(&server);
        let options = CloneOptions {
            project: Some("OTHER".to_string()),
            ..CloneOptions::default()
        };

        let err = plan_clone(&client, "PROJ-1", &options).await.unwrap_err();

        assert!(format!("{err:#}").contains("Fix versions"), "{err:#}");
        assert!(requests(&server, "POST", "/rest/api/3/issue")
            .await
            .is_empty());
    }

    #[tokio::test]
    async fn an_archived_version_goes_by_id_in_its_project_and_by_name_elsewhere() {
        // Issue #525. The create screen of the original's project leaves the
        // archived version out, so it is sent by ID, for Jira to judge. Another
        // project's version of that name is the one meant there, and a project
        // with none refuses the clone before anything is created.
        for (project, listed, expected) in [
            (None, json!([{"id": "11", "name": "2.0"}]), Some("10")),
            (
                Some("OTHER"),
                json!([{"id": "12", "name": "1.0"}]),
                Some("12"),
            ),
            (Some("OTHER"), json!([{"id": "11", "name": "2.0"}]), None),
        ] {
            let server = MockServer::start().await;
            let mut fields = original_fields(&server);
            fields["fixVersions"][0]["archived"] = json!(true);
            mount_issue(&server, "PROJ-1", fields, original_edit_screen()).await;
            let key = project.unwrap_or("PROJ");
            let mut screen = task_screen();
            screen["fixVersions"]["allowedValues"] = listed;
            mount_screens(&server, key, &[("Task", "10001", screen)]).await;
            crate::test_support::mount_project_priorities(&server, key, &["Medium"]).await;
            Mock::given(method("GET"))
                .and(path("/rest/api/3/field"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                    {"id": "customfield_102", "name": "Team notes", "custom": true}
                ])))
                .mount(&server)
                .await;
            let options = CloneOptions {
                project: project.map(str::to_string),
                ..CloneOptions::default()
            };

            let plan = plan_clone(&client(&server), "PROJ-1", &options).await;

            let sent = plan.map(|plan| plan.issues[0].fields["fixVersions"].clone());
            if let Some(id) = expected {
                assert_eq!(sent.unwrap(), json!([{ "id": id }]), "{project:?}");
            } else {
                let err = format!("{:#}", sent.unwrap_err());
                assert!(err.contains("\"1.0\" is not one of its options"), "{err}");
            }
            assert!(requests(&server, "POST", "/rest/api/3/issue")
                .await
                .is_empty());
        }
    }

    #[tokio::test]
    async fn a_clone_does_not_copy_a_value_into_another_field_of_its_name() {
        // Issue #729: the original holds `Team notes` in `customfield_105`,
        // which the create screen lacks; it has `customfield_102` of the name.
        for (source_project, copied) in [(None, false), (Some("10002"), true)] {
            let server = MockServer::start().await;
            mount_issue(
                &server,
                "PROJ-1",
                json!({
                    "summary": "Original",
                    "issuetype": {"name": "Task"},
                    "customfield_105": "mine"
                }),
                json!({"customfield_105": screen_field("Team notes", json!({"type": "string"}))}),
            )
            .await;
            let mut screen = task_screen();
            screen["customfield_102"] = screen_field("Team notes", json!({"type": "string"}));
            mount_screens(&server, "PROJ", &[("Task", "10001", screen)]).await;
            let mut tagged = json!({"id": "customfield_105", "name": "Team notes", "custom": true});
            if let Some(project) = source_project {
                tagged["scope"] = json!({"type": "PROJECT", "project": {"id": project}});
            }
            Mock::given(method("GET"))
                .and(path("/rest/api/3/field"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                    {"id": "customfield_102", "name": "Team notes", "custom": true},
                    tagged
                ])))
                .mount(&server)
                .await;

            let plan = plan_clone(&client(&server), "PROJ-1", &CloneOptions::default())
                .await
                .unwrap();

            let sent = plan.issues[0].fields.get("customfield_102");
            assert_eq!(sent, copied.then(|| json!("mine")).as_ref());
            let warned = plan
                .warnings
                .iter()
                .any(|warning| warning.contains("`Team notes (customfield_105)`"));
            assert_eq!(warned, !copied, "{:?}", plan.warnings);
        }
    }

    #[tokio::test]
    async fn a_clone_copies_a_value_into_its_own_field_among_two_of_its_name() {
        // The create screen has two fields called `Team notes`: the clone
        // knows which one it read (issue #729).
        let server = MockServer::start().await;
        mount_issue(
            &server,
            "PROJ-1",
            json!({
                "summary": "Original",
                "issuetype": {"name": "Task"},
                "customfield_105": "mine"
            }),
            json!({"customfield_105": screen_field("Team notes", json!({"type": "string"}))}),
        )
        .await;
        let mut screen = task_screen();
        for id in ["customfield_102", "customfield_105"] {
            screen[id] = screen_field("Team notes", json!({"type": "string"}));
        }
        mount_screens(&server, "PROJ", &[("Task", "10001", screen)]).await;

        let plan = plan_clone(&client(&server), "PROJ-1", &CloneOptions::default())
            .await
            .unwrap();

        assert_eq!(plan.issues[0].fields["customfield_105"], json!("mine"));
        assert!(!plan.issues[0].fields.contains_key("customfield_102"));
        assert!(requests(&server, "GET", "/rest/api/3/field")
            .await
            .is_empty());
    }

    #[test]
    fn a_clone_in_another_project_gives_components_and_versions_by_name_alone() {
        let item = |kind: &str, id: &str, name: &str| {
            json!({
                "self": format!("https://example.atlassian.net/rest/api/3/{kind}/{id}"),
                "id": id, "name": name
            })
        };
        let field = |id: &str, value: Value| JiraCustomField {
            id: id.to_string(),
            name: id.to_string(),
            value,
        };
        let mut issue = JiraIssue {
            key: "PROJ-1".to_string(),
            summary: String::new(),
            description_adf: None,
            status: None,
            issue_type: None,
            parent: None,
            assignee: None,
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: None,
            labels: Vec::new(),
            custom_fields: vec![
                field("fixVersions", json!([item("version", "10", "2024")])),
                // A single version picker.
                field("customfield_30", item("version", "11", "1.0")),
                field("customfield_31", json!({"id": "1", "value": "Red"})),
            ],
        };

        give_by_name_alone(&mut issue);

        let values: Vec<_> = issue.custom_fields.iter().map(|f| &f.value).collect();
        assert_eq!(
            values,
            [
                &json!([{"name": "2024"}]),
                &json!({"name": "1.0"}),
                &json!({"id": "1", "value": "Red"}),
            ]
        );
    }

    #[tokio::test]
    async fn failures_after_the_clone_is_created_are_reported_and_the_rest_goes_on() {
        let server = MockServer::start().await;
        mount_original(&server).await;
        mount_create(&server, "CLONE - Original", "PROJ-10").await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(body_partial_json(json!({"fields": {"summary": "Sub"}})))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "errorMessages": [], "errors": {"parent": "Bad parent"}
            })))
            .mount(&server)
            .await;
        mount_links(&server, 404).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/attachment/content/30"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let client = client(&server);

        let plan = plan_clone(&client, "PROJ-1", &everything()).await.unwrap();
        let report = run_clone(&client, plan).await.unwrap();

        assert_eq!(report.clones.len(), 1);
        assert!(report.clones[0].links.is_empty());
        let failed = report.failed.join("\n");
        assert_eq!(report.failed.len(), 5, "{failed}");
        assert!(
            failed.contains("link PROJ-10 Cloners PROJ-1 was not made"),
            "{failed}"
        );
        assert!(
            failed.contains("attachment note.txt of PROJ-1 was not copied to PROJ-10"),
            "{failed}"
        );
        assert!(
            failed.contains("sub-task PROJ-2 was not cloned"),
            "{failed}"
        );
        assert!(report.to_yaml().unwrap().contains("failed:"));
    }

    /// A lost response does not say a clone or its attachments were not made
    /// (rust-works/jiraiya#778).
    #[tokio::test]
    async fn a_lost_response_after_the_clone_does_not_say_what_was_not_made() {
        let server = MockServer::start().await;
        mount_original(&server).await;
        mount_create(&server, "CLONE - Original", "PROJ-10").await;
        mount_links(&server, 201).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/attachment/content/30"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello".to_vec()))
            .mount(&server)
            .await;
        let reset =
            |_: &wiremock::Request| std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(body_partial_json(json!({"fields": {"summary": "Sub"}})))
            .respond_with_err(reset)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-10/attachments"))
            .respond_with_err(reset)
            .expect(1)
            .mount(&server)
            .await;
        let client = client(&server);

        let plan = plan_clone(&client, "PROJ-1", &everything()).await.unwrap();
        let report = run_clone(&client, plan).await.unwrap();

        let failed = report.failed.join("\n");
        assert!(
            failed.contains("sub-task PROJ-2 may or may not have been cloned: The issue"),
            "{failed}"
        );
        assert!(
            failed.contains(
                "the attachments of PROJ-1 may or may not have been copied to PROJ-10: The \
                 attachment(s) \"note.txt\" may have been added to PROJ-10"
            ),
            "{failed}"
        );
    }

    #[tokio::test]
    async fn a_failed_first_create_is_an_error() {
        let server = MockServer::start().await;
        mount_original(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "errorMessages": ["No"], "errors": {}
            })))
            .mount(&server)
            .await;
        let client = client(&server);

        let plan = plan_clone(&client, "PROJ-1", &everything()).await.unwrap();
        let err = run_clone(&client, plan).await.unwrap_err();

        assert!(err.to_string().contains("Failed to clone PROJ-1"), "{err}");
        assert!(requests(&server, "POST", "/rest/api/3/issueLink")
            .await
            .is_empty());
    }

    #[tokio::test]
    async fn an_unreadable_original_is_named() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let err = plan_clone(&client(&server), "PROJ-1", &CloneOptions::default())
            .await
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("Failed to read PROJ-1, to clone it"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn an_unreadable_edit_screen_is_named() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "key": "PROJ-1", "fields": {"summary": "S"}
            })))
            .mount(&server)
            .await;

        let err = plan_clone(&client(&server), "PROJ-1", &CloneOptions::default())
            .await
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("Failed to read the edit screen of PROJ-1"),
            "{err}"
        );
    }

    /// Mocks `PROJ-1` with sub-tasks `PROJ-2` and `PROJ-3`, linked among
    /// themselves, and `PROJ-3` with two attachments, the second of which
    /// cannot be downloaded.
    async fn mount_linked_tree(server: &MockServer) {
        let link = |kind: &str, end: &str, key: &str| json!({"id": "1", "type": {"name": kind}, end: {"key": key}});
        mount_issue(
            server,
            "PROJ-1",
            json!({
                "summary": "Top",
                "issuetype": {"name": "Task"},
                "issuelinks": [link("Relates", "outwardIssue", "PROJ-2")],
                "subtasks": [{"key": "PROJ-2"}, {"key": "PROJ-3"}]
            }),
            json!({}),
        )
        .await;
        mount_issue(
            server,
            "PROJ-2",
            json!({
                "summary": "Sub A",
                "issuetype": {"name": "Sub-task"},
                "parent": {"key": "PROJ-1"},
                "issuelinks": [
                    link("Blocks", "outwardIssue", "PROJ-3"),
                    link("Relates", "inwardIssue", "PROJ-1")
                ]
            }),
            json!({}),
        )
        .await;
        let attachment = |id: &str, name: &str| {
            json!({
                "id": id, "filename": name, "size": 1, "mimeType": "text/plain",
                "content": format!("{}/rest/api/3/attachment/content/{id}", server.uri())
            })
        };
        mount_issue(
            server,
            "PROJ-3",
            json!({
                "summary": "Sub B",
                "issuetype": {"name": "Sub-task"},
                "parent": {"key": "PROJ-1"},
                "issuelinks": [link("Blocks", "inwardIssue", "PROJ-2")],
                "attachment": [attachment("40", "a.txt"), attachment("41", "b.txt")]
            }),
            json!({}),
        )
        .await;
        mount_screens(
            server,
            "PROJ",
            &[
                ("Task", "10001", task_screen()),
                ("Sub-task", "10002", subtask_screen()),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn links_within_the_clone_join_the_clones_once() {
        let server = MockServer::start().await;
        mount_linked_tree(&server).await;
        mount_create(&server, "CLONE - Top", "PROJ-10").await;
        mount_create(&server, "Sub A", "PROJ-11").await;
        mount_create(&server, "Sub B", "PROJ-12").await;
        mount_links(&server, 201).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/attachment/content/40"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"A".to_vec()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/attachment/content/41"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-12/attachments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                "id": "50", "filename": "a.txt", "size": 1, "mimeType": "text/plain",
                "content": "https://example.atlassian.net/rest/api/3/attachment/content/50"
            }])))
            .mount(&server)
            .await;
        let client = client(&server);

        let plan = plan_clone(&client, "PROJ-1", &everything()).await.unwrap();
        let preview: Value = serde_norway::from_str(&plan.dry_run_yaml().unwrap()).unwrap();
        let report = run_clone(&client, plan).await.unwrap();

        let link = |kind: &str, inward: &str, outward: &str| json!({"type": {"name": kind}, "inwardIssue": {"key": inward}, "outwardIssue": {"key": outward}});
        assert_eq!(
            json_bodies(&server, "POST", "/rest/api/3/issueLink").await,
            vec![
                link("Cloners", "PROJ-10", "PROJ-1"),
                link("Relates", "PROJ-10", "PROJ-11"),
                link("Cloners", "PROJ-11", "PROJ-2"),
                link("Blocks", "PROJ-11", "PROJ-12"),
                link("Cloners", "PROJ-12", "PROJ-3"),
            ]
        );
        assert_eq!(
            preview["clones"][1]["links"],
            json!([
                {"type": "Cloners", "inward": "<clone of PROJ-2>", "outward": "PROJ-2"},
                {"type": "Blocks", "inward": "<clone of PROJ-2>", "outward": "<clone of PROJ-3>"}
            ])
        );
        // The attachment that downloaded is copied; the other is reported.
        let uploads = requests(&server, "POST", "/rest/api/3/issue/PROJ-12/attachments").await;
        let upload = String::from_utf8_lossy(&uploads[0].body);
        assert!(upload.contains("filename=\"a.txt\""), "{upload}");
        assert!(!upload.contains("b.txt"), "{upload}");
        assert_eq!(report.clones[2].attachments, vec!["a.txt"]);
        assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
        assert!(
            report.failed[0].starts_with("attachment b.txt of PROJ-3 was not copied to PROJ-12"),
            "{:?}",
            report.failed
        );
    }

    #[tokio::test]
    async fn a_failed_upload_is_reported() {
        let server = MockServer::start().await;
        mount_original(&server).await;
        mount_create(&server, "CLONE - Original", "PROJ-10").await;
        mount_links(&server, 201).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/attachment/content/30"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello".to_vec()))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-10/attachments"))
            .respond_with(ResponseTemplate::new(413))
            .mount(&server)
            .await;
        let client = client(&server);
        let options = CloneOptions {
            with_attachments: true,
            ..CloneOptions::default()
        };

        let plan = plan_clone(&client, "PROJ-1", &options).await.unwrap();
        let report = run_clone(&client, plan).await.unwrap();

        assert!(report.clones[0].attachments.is_empty());
        assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
        assert!(
            report.failed[0].starts_with("the attachments of PROJ-1 were not copied to PROJ-10"),
            "{:?}",
            report.failed
        );
    }

    #[tokio::test]
    async fn a_field_cleared_on_the_clone_is_left_out_of_its_subtasks() {
        let server = MockServer::start().await;
        mount_issue(
            &server,
            "PROJ-1",
            json!({
                "summary": "Top",
                "issuetype": {"name": "Task"},
                "customfield_100": 5,
                "subtasks": [{"key": "PROJ-2"}]
            }),
            json!({}),
        )
        .await;
        mount_issue(
            &server,
            "PROJ-2",
            json!({
                "summary": "Sub",
                "issuetype": {"name": "Sub-task"},
                "parent": {"key": "PROJ-1"},
                "customfield_100": 2
            }),
            json!({}),
        )
        .await;
        mount_screens(
            &server,
            "PROJ",
            &[
                ("Task", "10001", task_screen()),
                ("Sub-task", "10002", subtask_screen()),
            ],
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"id": "customfield_100", "name": "Story Points", "custom": true}
            ])))
            .mount(&server)
            .await;
        let client = client(&server);
        let mut options = CloneOptions {
            with_subtasks: true,
            ..CloneOptions::default()
        };

        // Without clearing, the sub-task's value is reported as not copied.
        let plan = plan_clone(&client, "PROJ-1", &options).await.unwrap();
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.starts_with("PROJ-2: ") && w.contains("`Story Points`")),
            "{:?}",
            plan.warnings
        );

        options.set_fields = vec![("Story Points".to_string(), " ".into())];
        let plan = plan_clone(&client, "PROJ-1", &options).await.unwrap();
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        let preview: Value = serde_norway::from_str(&plan.dry_run_yaml().unwrap()).unwrap();
        assert_eq!(
            preview["clones"][0]["create"]["body"]["fields"]["customfield_100"],
            Value::Null
        );
    }

    #[tokio::test]
    async fn fields_may_give_the_summary_and_description() {
        let server = MockServer::start().await;
        mount_issue(
            &server,
            "PROJ-3",
            json!({"summary": "Story", "issuetype": {"name": "Task"}}),
            json!({}),
        )
        .await;
        mount_screens(&server, "PROJ", &[("Task", "10001", task_screen())]).await;
        let client = client(&server);
        let options = CloneOptions {
            set_fields: vec![
                ("Summary".to_string(), "From a field".into()),
                ("Description".to_string(), "Text".into()),
            ],
            ..CloneOptions::default()
        };

        let plan = plan_clone(&client, "PROJ-3", &options).await.unwrap();

        let preview: Value = serde_norway::from_str(&plan.dry_run_yaml().unwrap()).unwrap();
        let fields = &preview["clones"][0]["create"]["body"]["fields"];
        assert_eq!(fields["summary"], "From a field");
        assert_eq!(
            fields["description"]["content"][0]["content"][0]["text"],
            "Text"
        );
    }

    #[tokio::test]
    async fn a_summary_given_twice_is_refused() {
        let server = MockServer::start().await;
        mount_original(&server).await;
        let options = CloneOptions {
            summary: Some("A".to_string()),
            set_fields: vec![("Summary".to_string(), "B".into())],
            ..CloneOptions::default()
        };

        let err = plan_clone(&client(&server), "PROJ-1", &options)
            .await
            .unwrap_err();

        assert_eq!(err.to_string(), "Failed to clone PROJ-1");
        assert!(format!("{err:#}").contains("summary"), "{err:#}");
    }

    #[tokio::test]
    async fn a_subtask_screen_without_a_parent_stops_the_clone() {
        let server = MockServer::start().await;
        mount_original(&server).await;
        let mut screen = subtask_screen();
        screen.as_object_mut().unwrap().remove("parent");
        mount_screens(
            &server,
            "OTHER",
            &[
                ("Task", "10001", task_screen()),
                ("Sub-task", "10002", screen),
            ],
        )
        .await;
        crate::test_support::mount_project_priorities(&server, "OTHER", &["Medium"]).await;
        let options = CloneOptions {
            project: Some("OTHER".to_string()),
            with_subtasks: true,
            set_fields: vec![("Fix versions".to_string(), "".into())],
            ..CloneOptions::default()
        };

        let err = plan_clone(&client(&server), "PROJ-1", &options)
            .await
            .unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "Failed to clone PROJ-2: the create screen of OTHER Sub-task has no parent field, so \
             the clone cannot be put under the clone of PROJ-1"
        );
        assert!(requests(&server, "POST", "/rest/api/3/issue")
            .await
            .is_empty());
    }

    /// `screen` with a required custom field, `Team`.
    fn requiring_team(mut screen: Value) -> Value {
        screen["customfield_200"] = json!({
            "name": "Team", "required": true, "schema": {"type": "string"}
        });
        screen
    }

    #[tokio::test]
    async fn a_required_field_left_empty_stops_the_clone_before_anything_is_created() {
        // Issue rust-works/jiraiya#673: the original's clone and its
        // sub-task's are each checked, so none is made if one would be refused.
        for (task_requires, wanted) in [
            (
                true,
                "Failed to clone PROJ-1: Project OTHER requires of a new Task what this create \
                 leaves empty: \"Team\" (customfield_200). Give them to the clone with \
                 `--set-field NAME=VALUE` (MCP: `custom_fields`)",
            ),
            (
                false,
                "Failed to clone PROJ-2: Project OTHER requires of a new Sub-task what this \
                 create leaves empty: \"Team\" (customfield_200). Give them to the sub-tasks' \
                 clones with `--subtask-field NAME=VALUE` (MCP: `subtask_custom_fields`); \
                 `--set-field` gives them no value",
            ),
        ] {
            let server = MockServer::start().await;
            mount_original(&server).await;
            let task = if task_requires {
                requiring_team(task_screen())
            } else {
                task_screen()
            };
            mount_screens(
                &server,
                "OTHER",
                &[
                    ("Task", "10001", task),
                    ("Sub-task", "10002", requiring_team(subtask_screen())),
                ],
            )
            .await;
            crate::test_support::mount_project_priorities(&server, "OTHER", &["Medium"]).await;
            let options = CloneOptions {
                project: Some("OTHER".to_string()),
                with_subtasks: true,
                set_fields: vec![("Fix versions".to_string(), "".into())],
                ..CloneOptions::default()
            };

            let err = plan_clone(&client(&server), "PROJ-1", &options)
                .await
                .unwrap_err();

            assert_eq!(format!("{err:#}"), wanted);
            assert!(requests(&server, "POST", "/rest/api/3/issue")
                .await
                .is_empty());
        }
    }

    #[tokio::test]
    async fn a_given_value_fills_a_required_field_and_the_type_takes_the_sites_spelling() {
        let server = MockServer::start().await;
        mount_original(&server).await;
        mount_screens(
            &server,
            "OTHER",
            &[("Task", "10001", requiring_team(task_screen()))],
        )
        .await;
        crate::test_support::mount_project_priorities(&server, "OTHER", &["Medium"]).await;
        let options = CloneOptions {
            project: Some("OTHER".to_string()),
            issue_type: Some("task".to_string()),
            set_fields: vec![
                ("Fix versions".to_string(), "".into()),
                ("Team".to_string(), "Red".into()),
            ],
            ..CloneOptions::default()
        };

        let plan = plan_clone(&client(&server), "PROJ-1", &options)
            .await
            .unwrap();

        let preview = plan.dry_run_yaml().unwrap();
        assert!(preview.contains("name: Task"), "{preview}");
        assert!(!preview.contains("name: task"), "{preview}");
    }

    #[tokio::test]
    async fn a_standard_issue_listed_as_a_subtask_is_cloned_without_a_parent_field() {
        // Only a sub-task needs one, so its clone is not refused for it.
        let server = MockServer::start().await;
        mount_issue(
            &server,
            "PROJ-1",
            json!({
                "summary": "Top",
                "issuetype": {"name": "Task"},
                "subtasks": [{"key": "PROJ-2"}]
            }),
            json!({}),
        )
        .await;
        mount_issue(
            &server,
            "PROJ-2",
            json!({"summary": "Chore", "issuetype": {"name": "Chore"}}),
            json!({}),
        )
        .await;
        let mut screen = subtask_screen();
        screen.as_object_mut().unwrap().remove("parent");
        mount_screens(
            &server,
            "PROJ",
            &[("Task", "10001", task_screen()), ("Chore", "10002", screen)],
        )
        .await;
        mount_create(&server, "CLONE - Top", "PROJ-10").await;
        mount_create(&server, "Chore", "PROJ-11").await;
        mount_links(&server, 201).await;
        let client = client(&server);
        let options = CloneOptions {
            with_subtasks: true,
            ..CloneOptions::default()
        };

        let plan = plan_clone(&client, "PROJ-1", &options).await.unwrap();
        let report = run_clone(&client, plan).await.unwrap();

        assert!(report.failed.is_empty(), "{:?}", report.failed);
        let creates = requests(&server, "POST", "/rest/api/3/issue").await;
        assert_eq!(creates.len(), 2);
        let sub: Value = creates[1].body_json().unwrap();
        assert!(sub["fields"].get("parent").is_none(), "{sub}");
    }

    /// The screens of the hierarchy mocks' types in `project`, each a Task's.
    async fn mount_hierarchy_screens(server: &MockServer, project: &str) {
        crate::test_support::mount_issue_types(server, project).await;
        let fields: Vec<Value> = subtask_screen()
            .as_object()
            .unwrap()
            .iter()
            .map(|(id, field)| {
                let mut field = field.clone();
                field["fieldId"] = json!(id);
                field
            })
            .collect();
        for id in 1..=crate::test_support::HIERARCHY_TYPES.len() {
            Mock::given(method("GET"))
                .and(path(format!(
                    "/rest/api/3/issue/createmeta/{project}/issuetypes/{id}"
                )))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "startAt": 0, "maxResults": 100, "total": fields.len(), "fields": fields
                })))
                .mount(server)
                .await;
        }
    }

    /// A Task `PROJ-1` with the sub-task `PROJ-2`, and their sites' mocks.
    async fn mount_task_with_subtask(server: &MockServer) {
        mount_issue(
            server,
            "PROJ-1",
            json!({
                "summary": "Top",
                "issuetype": {"name": "Task"},
                "subtasks": [{"key": "PROJ-2"}]
            }),
            json!({}),
        )
        .await;
        mount_issue(
            server,
            "PROJ-2",
            json!({
                "summary": "Sub",
                "issuetype": {"name": "Sub-task"},
                "parent": {"key": "PROJ-1"}
            }),
            json!({}),
        )
        .await;
        mount_hierarchy_screens(server, "PROJ").await;
        mount_hierarchy_screens(server, "OTHER").await;
        mount_issue_place(server, "PROJ-1", "Task").await;
        mount_issue_place(server, "PROJ-3", "Task").await;
        mount_issue_place(server, "PROJ-4", "Epic").await;
    }

    fn clone_as(issue_type: Option<&str>, parent: Option<&str>) -> CloneOptions {
        CloneOptions {
            issue_type: issue_type.map(str::to_string),
            set_fields: parent
                .map(|parent| ("parent".to_string(), parent.into()))
                .into_iter()
                .collect(),
            ..CloneOptions::default()
        }
    }

    #[tokio::test]
    async fn a_kept_parent_that_cannot_be_read_is_not_said_to_need_removing() {
        let server = MockServer::start().await;
        mount_task_with_subtask(&server).await;
        mount_issue(
            &server,
            "PROJ-6",
            json!({
                "summary": "Story",
                "issuetype": {"name": "Story"},
                "parent": {"key": "PROJ-7"}
            }),
            json!({}),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-7"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let err = plan_clone(&client(&server), "PROJ-6", &CloneOptions::default())
            .await
            .unwrap_err();

        let err = format!("{err:#}");
        assert!(
            err.starts_with("Failed to clone PROJ-6: Failed to read the parent PROJ-7"),
            "{err}"
        );
        assert!(!err.contains("--set-field"), "{err}");
    }

    #[tokio::test]
    async fn a_clone_that_cannot_hold_subtasks_is_refused_before_anything_is_created() {
        // Issue #657.
        let server = MockServer::start().await;
        mount_task_with_subtask(&server).await;
        let client = client(&server);

        for (issue_type, parent) in [("Sub-task", Some("PROJ-3")), ("Epic", None)] {
            let options = CloneOptions {
                with_subtasks: true,
                ..clone_as(Some(issue_type), parent)
            };
            let err = plan_clone(&client, "PROJ-1", &options).await.unwrap_err();
            assert_eq!(
                format!("{err:#}"),
                format!(
                    "the 1 sub-task(s) of PROJ-1 cannot be cloned under a clone that is a \
                     {issue_type}: clone it as a standard issue type with `--type` (MCP: \
                     `issue_type`), or without `--with-subtasks` (MCP: `with_subtasks`)"
                )
            );
        }
        // Without its sub-tasks it can be a sub-task of another issue.
        plan_clone(
            &client,
            "PROJ-1",
            &clone_as(Some("Sub-task"), Some("PROJ-3")),
        )
        .await
        .unwrap();
        assert!(requests(&server, "POST", "/rest/api/3/issue")
            .await
            .is_empty());
    }

    #[tokio::test]
    async fn a_clone_jira_refuses_for_its_type_or_parent_says_how_to_change_it() {
        // Issue #657.
        let server = MockServer::start().await;
        mount_task_with_subtask(&server).await;
        let client = client(&server);
        let into_other = |options: CloneOptions| CloneOptions {
            project: Some("OTHER".to_string()),
            ..options
        };

        for (key, options, wanted) in [
            // A sub-task cloned as a task keeps its parent, a task.
            (
                "PROJ-2",
                clone_as(Some("Task"), None),
                vec![
                    "Failed to clone PROJ-2, whose parent PROJ-1 the clone keeps: remove it with \
                     `--set-field parent=` (MCP: `custom_fields` {\"parent\": null})",
                    "PROJ-1 cannot be the parent of a Task",
                ],
            ),
            // As a sub-task it would keep an epic.
            (
                "PROJ-5",
                clone_as(Some("Sub-task"), None),
                vec![
                    "whose parent PROJ-4 the clone keeps: give another with \
                     `--set-field parent=<KEY>`",
                    "PROJ-4 cannot be the parent of a Sub-task",
                ],
            ),
            // A parent it was given is not called the copied one.
            (
                "PROJ-2",
                clone_as(None, Some("PROJ-4")),
                vec!["Failed to clone PROJ-2: PROJ-4 cannot be the parent of a Sub-task"],
            ),
            // A sub-task in another project has no parent.
            (
                "PROJ-2",
                into_other(clone_as(None, None)),
                vec!["Failed to clone PROJ-2: Sub-task is a sub-task type, and a new Sub-task needs a parent"],
            ),
            // Its parent cannot be in another project.
            (
                "PROJ-2",
                into_other(clone_as(None, Some("PROJ-3"))),
                vec!["a sub-task is in its parent's project, which is PROJ"],
            ),
        ] {
            if key == "PROJ-5" {
                mount_issue(
                    &server,
                    "PROJ-5",
                    json!({
                        "summary": "Story",
                        "issuetype": {"name": "Story"},
                        "parent": {"key": "PROJ-4"}
                    }),
                    json!({}),
                )
                .await;
            }
            let err = plan_clone(&client, key, &options).await.unwrap_err();
            let err = format!("{err:#}");
            for part in wanted {
                assert!(err.contains(part), "{key}: {err}");
            }
        }
        assert!(requests(&server, "POST", "/rest/api/3/issue")
            .await
            .is_empty());

        // With the parent removed, the sub-task can be cloned as a task.
        plan_clone(&client, "PROJ-2", &clone_as(Some("Task"), Some("")))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_clone_into_a_project_without_its_type_is_refused() {
        // Issue #657: a lone sub-task, whose create screen is not otherwise
        // read.
        let server = MockServer::start().await;
        mount_issue(
            &server,
            "PROJ-2",
            json!({
                "summary": "Sub",
                "issuetype": {"name": "Subtask"},
                "parent": {"key": "PROJ-1"}
            }),
            json!({}),
        )
        .await;
        mount_hierarchy_screens(&server, "OTHER").await;
        let options = CloneOptions {
            project: Some("OTHER".to_string()),
            ..CloneOptions::default()
        };

        let err = plan_clone(&client(&server), "PROJ-2", &options)
            .await
            .unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "Failed to clone PROJ-2: give the clone a type the project has with `--type` (MCP: \
             `issue_type`): Issue type \"Subtask\" not found in project OTHER; the issue types you \
             may create there are: Epic, Task, Story, Sub-task"
        );
    }

    // ── the sub-tasks' types and fields (rust-works/jiraiya#658) ───────────

    /// [`mount_original`], and the project `OTHER`, whose Task and sub-task
    /// types `subtask_types` require `Team` of a sub-task.
    async fn mount_other(server: &MockServer, subtask_types: &[(&str, &str)]) {
        mount_original(server).await;
        let mut types = vec![("Task", "10001", task_screen())];
        types.extend(
            subtask_types
                .iter()
                .map(|(name, id)| (*name, *id, requiring_team(subtask_screen()))),
        );
        mount_screens(server, "OTHER", &types).await;
        crate::test_support::mount_project_priorities(server, "OTHER", &["Medium"]).await;
    }

    /// A clone of `PROJ-1` and its sub-task into `OTHER`, giving the sub-task's
    /// clone the `fields`.
    fn into_other(subtask_type: Option<&str>, fields: &[(&str, &str)]) -> CloneOptions {
        CloneOptions {
            project: Some("OTHER".to_string()),
            with_subtasks: true,
            set_fields: vec![("Fix versions".to_string(), "".into())],
            subtask_type: subtask_type.map(str::to_string),
            subtask_fields: fields
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).into()))
                .collect(),
            ..CloneOptions::default()
        }
    }

    /// The fields of the sub-task's clone a dry run shows.
    fn subtask_preview(plan: &ClonePlan) -> Value {
        let preview: Value = serde_norway::from_str(&plan.dry_run_yaml().unwrap()).unwrap();
        preview["clones"][1]["create"]["body"]["fields"].clone()
    }

    #[tokio::test]
    async fn the_only_subtask_type_stands_in_for_one_the_project_lacks() {
        let server = MockServer::start().await;
        mount_other(&server, &[("Subtask", "10002")]).await;

        let plan = plan_clone(
            &client(&server),
            "PROJ-1",
            &into_other(None, &[("Team", "Red")]),
        )
        .await
        .unwrap();

        let fields = subtask_preview(&plan);
        assert_eq!(fields["issuetype"], json!({"name": "Subtask"}));
        assert_eq!(fields["customfield_200"], "Red");
        assert!(
            plan.warnings.contains(
                &"PROJ-2: its clone is a \"Subtask\", the only sub-task type of project OTHER \
                  you may create, as it has none called \"Sub-task\""
                    .to_string()
            ),
            "{:?}",
            plan.warnings
        );
    }

    #[tokio::test]
    async fn a_subtask_type_of_the_same_name_is_kept_among_several() {
        let server = MockServer::start().await;
        mount_other(&server, &[("Sub-task", "10002"), ("Bug subtask", "10003")]).await;
        let client = client(&server);

        let plan = plan_clone(&client, "PROJ-1", &into_other(None, &[("Team", "Red")]))
            .await
            .unwrap();
        assert_eq!(
            subtask_preview(&plan)["issuetype"],
            json!({"name": "Sub-task"})
        );
        assert!(
            !plan.warnings.iter().any(|w| w.contains("its clone is a")),
            "{:?}",
            plan.warnings
        );

        // A named one is taken over it, in the site's spelling.
        let plan = plan_clone(
            &client,
            "PROJ-1",
            &into_other(Some("bug SUBTASK"), &[("Team", "Red")]),
        )
        .await
        .unwrap();
        assert_eq!(
            subtask_preview(&plan)["issuetype"],
            json!({"name": "Bug subtask"})
        );
    }

    #[tokio::test]
    async fn a_subtask_type_that_cannot_be_told_or_used_stops_the_clone() {
        let server = MockServer::start().await;
        mount_other(&server, &[("Subtask", "10002"), ("Bug subtask", "10003")]).await;
        let client = client(&server);

        for (subtask_type, wanted) in [
            (
                None,
                "Failed to clone PROJ-2: project OTHER has no sub-task type \"Sub-task\"; its \
                 sub-task types are: Subtask, Bug subtask. Name one for the sub-tasks' clones \
                 with `--subtask-type` (MCP: `subtask_type`)",
            ),
            (
                Some("Task"),
                "Failed to clone the sub-tasks of PROJ-1: \"Task\" is not a sub-task type of \
                 project OTHER; its sub-task types are: Subtask, Bug subtask",
            ),
            (
                Some("Chore"),
                "Failed to clone the sub-tasks of PROJ-1: Issue type \"Chore\" not found",
            ),
        ] {
            let err = plan_clone(&client, "PROJ-1", &into_other(subtask_type, &[]))
                .await
                .unwrap_err();
            let err = format!("{err:#}");
            assert!(err.starts_with(wanted), "{err}");
        }
        assert!(requests(&server, "POST", "/rest/api/3/issue")
            .await
            .is_empty());
    }

    #[test]
    fn a_project_without_a_subtask_type_is_said_to_have_none() {
        let types = vec![JiraIssueType {
            id: "1".to_string(),
            name: "Task".to_string(),
            subtask: false,
            hierarchy_level: None,
            description: None,
        }];
        let err = chosen_subtask_type(&types, "P", "task").unwrap_err();
        assert_eq!(
            err.to_string(),
            "\"Task\" is not a sub-task type of project P; it has no sub-task type you may create"
        );
    }

    #[tokio::test]
    async fn subtask_fields_cannot_set_what_the_clone_decides() {
        let server = MockServer::start().await;
        mount_other(&server, &[("Sub-task", "10002")]).await;
        let client = client(&server);

        for (name, value) in [("parent", "OTHER-1"), ("Parent", "")] {
            let options = into_other(None, &[("Team", "Red"), (name, value)]);
            let err = plan_clone(&client, "PROJ-1", &options).await.unwrap_err();
            assert_eq!(
                format!("{err:#}"),
                "Failed to clone PROJ-2: `--subtask-field` (MCP: `subtask_custom_fields`) cannot \
                 set `parent`: the sub-tasks' clones go under the clone, in its project, as the \
                 type `--subtask-type` (MCP: `subtask_type`) names"
            );
        }
        assert!(requests(&server, "POST", "/rest/api/3/issue")
            .await
            .is_empty());
    }

    #[tokio::test]
    async fn a_subtask_field_fills_a_field_cleared_on_the_clone() {
        let server = MockServer::start().await;
        let mut screen = subtask_screen();
        screen["customfield_100"] = task_screen()["customfield_100"].clone();
        mount_issue(
            &server,
            "PROJ-1",
            json!({
                "summary": "Top", "issuetype": {"name": "Task"}, "subtasks": [{"key": "PROJ-2"}]
            }),
            json!({}),
        )
        .await;
        mount_issue(
            &server,
            "PROJ-2",
            json!({"summary": "Sub", "issuetype": {"name": "Sub-task"}, "customfield_100": 3}),
            json!({"customfield_100": screen_field("Story Points", json!({"type": "number"}))}),
        )
        .await;
        mount_screens(
            &server,
            "PROJ",
            &[
                ("Task", "10001", task_screen()),
                ("Sub-task", "10002", screen),
            ],
        )
        .await;
        mount_create(&server, "CLONE - Top", "PROJ-10").await;
        mount_create(&server, "Sub", "PROJ-11").await;
        mount_links(&server, 201).await;
        let client = client(&server);
        let options = CloneOptions {
            with_subtasks: true,
            set_fields: vec![("Story Points".to_string(), "".into())],
            subtask_fields: vec![("Story Points".to_string(), 8.into())],
            ..CloneOptions::default()
        };

        let plan = plan_clone(&client, "PROJ-1", &options).await.unwrap();
        let report = run_clone(&client, plan).await.unwrap();

        assert!(report.failed.is_empty(), "{:?}", report.failed);
        let creates = json_bodies(&server, "POST", "/rest/api/3/issue").await;
        assert_eq!(creates[0]["fields"]["customfield_100"], Value::Null);
        assert_eq!(creates[1]["fields"]["customfield_100"], json!(8));
        assert_eq!(creates[1]["fields"]["parent"], json!({"key": "PROJ-10"}));
    }

    #[tokio::test]
    async fn a_subtask_field_gives_the_description_in_place_of_the_copied_one() {
        let server = MockServer::start().await;
        mount_issue(
            &server,
            "PROJ-1",
            json!({
                "summary": "Top", "issuetype": {"name": "Task"}, "description": adf("Mine"),
                "subtasks": [{"key": "PROJ-2"}, {"key": "PROJ-3"}]
            }),
            json!({}),
        )
        .await;
        for (key, description) in [("PROJ-2", adf("Theirs")), ("PROJ-3", Value::Null)] {
            mount_issue(
                &server,
                key,
                json!({
                    "summary": key, "issuetype": {"name": "Sub-task"},
                    "description": description
                }),
                json!({}),
            )
            .await;
        }
        mount_screens(
            &server,
            "PROJ",
            &[
                ("Task", "10001", task_screen()),
                ("Sub-task", "10002", subtask_screen()),
            ],
        )
        .await;
        let options = CloneOptions {
            with_subtasks: true,
            subtask_fields: vec![("Description".to_string(), "Given".into())],
            ..CloneOptions::default()
        };

        let plan = plan_clone(&client(&server), "PROJ-1", &options)
            .await
            .unwrap();

        let preview: Value = serde_norway::from_str(&plan.dry_run_yaml().unwrap()).unwrap();
        let text = |n: usize| {
            preview["clones"][n]["create"]["body"]["fields"]["description"]["content"][0]["content"]
                [0]["text"]
                .clone()
        };
        assert_eq!([text(0), text(1), text(2)], ["Mine", "Given", "Given"]);
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    }

    #[tokio::test]
    async fn subtask_options_need_the_subtasks() {
        let client = client(&MockServer::start().await);
        for options in [
            CloneOptions {
                subtask_type: Some("Sub-task".to_string()),
                ..CloneOptions::default()
            },
            CloneOptions {
                subtask_fields: vec![("Team".to_string(), "Red".into())],
                ..CloneOptions::default()
            },
        ] {
            let err = plan_clone(&client, "PROJ-1", &options).await.unwrap_err();
            assert!(err.to_string().contains("`--with-subtasks`"), "{err}");
        }

        // An issue without sub-tasks is cloned, and told they apply to nothing.
        let server = MockServer::start().await;
        mount_issue(
            &server,
            "PROJ-3",
            json!({"summary": "Story", "issuetype": {"name": "Task"}}),
            json!({}),
        )
        .await;
        mount_screens(
            &server,
            "PROJ",
            &[
                ("Task", "10001", task_screen()),
                ("Sub-task", "10002", subtask_screen()),
            ],
        )
        .await;
        let options = CloneOptions {
            with_subtasks: true,
            subtask_type: Some("Sub-task".to_string()),
            ..CloneOptions::default()
        };
        let plan = plan_clone(&self::client(&server), "PROJ-3", &options)
            .await
            .unwrap();
        assert_eq!(
            plan.warnings,
            [
                "PROJ-3: it has no sub-tasks, so `--subtask-type` and `--subtask-field` (MCP: \
              `subtask_type` and `subtask_custom_fields`) apply to nothing"
            ]
        );
    }

    #[test]
    fn cleared_fields_are_those_given_nothing() {
        let set = vec![
            ("A".to_string(), serde_norway::Value::Null),
            ("B".to_string(), "".into()),
            ("C".to_string(), "x".into()),
            ("D".to_string(), 0.into()),
        ];
        assert_eq!(cleared_fields(&set), vec!["A", "B"]);
    }

    #[tokio::test]
    async fn the_project_is_compared_without_case() {
        let server = MockServer::start().await;
        mount_issue(
            &server,
            "PROJ-3",
            json!({
                "summary": "Story",
                "issuetype": {"name": "Task"},
                "parent": {"key": "PROJ-9"},
                "customfield_9": "0|i0000:"
            }),
            json!({}),
        )
        .await;
        mount_screens(&server, "proj", &[("Task", "10001", task_screen())]).await;
        mount_issue_place(&server, "PROJ-9", "Epic").await;
        let client = client(&server);
        let options = CloneOptions {
            project: Some("proj".to_string()),
            ..CloneOptions::default()
        };

        let plan = plan_clone(&client, "PROJ-3", &options).await.unwrap();

        // The parent is kept, and the rank (named so, with no edit screen to
        // tell its type) is not reported.
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        let preview: Value = serde_norway::from_str(&plan.dry_run_yaml().unwrap()).unwrap();
        assert_eq!(
            preview["clones"][0]["create"]["body"]["fields"]["parent"],
            json!({"key": "PROJ-9"})
        );
    }

    #[test]
    fn only_a_restriction_that_restricts_something_is_kept() {
        let restricted = json!({"issuerestrictions": {"projectrole": [{"id": 1}]}});
        let open = json!({"issuerestrictions": {}, "shouldDisplay": true});
        assert!(is_unrestricted("issuerestriction", &open));
        assert!(!is_unrestricted("issuerestriction", &restricted));
        assert!(!is_unrestricted("customfield_1", &open));
    }

    #[test]
    fn project_of_takes_the_part_before_the_number() {
        assert_eq!(project_of("PROJ-12"), "PROJ");
        assert_eq!(project_of("MY-PROJ-3"), "MY-PROJ");
        assert_eq!(project_of("PROJ"), "PROJ");
    }

    #[test]
    fn a_subtask_without_a_type_is_given_none() {
        let issue = JiraIssue {
            key: "PROJ-2".to_string(),
            summary: String::new(),
            description_adf: None,
            status: None,
            issue_type: None,
            assignee: None,
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: None,
            labels: Vec::new(),
            parent: None,
            custom_fields: Vec::new(),
        };
        let mut warnings = Vec::new();
        let chosen = subtask_clone_type(&[], "PROJ", &issue, &mut warnings).unwrap();
        assert_eq!(chosen, None);
        assert!(warnings.is_empty());
    }

    #[test]
    fn links_with_no_issue_at_the_other_end_are_skipped() {
        let issue = JiraIssue {
            key: "PROJ-1".to_string(),
            summary: String::new(),
            description_adf: None,
            status: None,
            issue_type: None,
            assignee: None,
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: None,
            labels: Vec::new(),
            parent: None,
            custom_fields: vec![JiraCustomField {
                id: "issuelinks".to_string(),
                name: "Linked Issues".to_string(),
                value: json!([{"id": "1", "type": {"name": "Blocks"}}]),
            }],
        };
        assert!(issue_links(&issue).is_empty());
    }

    // ── cancelled clones (rust-works/jiraiya#582) ──────────────────────────

    /// Answers `verb at` with `response`, cancelling `token` as the request
    /// arrives. Mounted before the other mocks, it is the one that answers.
    async fn cancel_on(
        server: &MockServer,
        token: &CancellationToken,
        verb: &str,
        at: &str,
        response: ResponseTemplate,
    ) {
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(CancelOnRequest {
                token: token.clone(),
                response,
            })
            .mount(server)
            .await;
    }

    fn created_clone() -> ResponseTemplate {
        ResponseTemplate::new(201).set_body_json(json!({
            "id": "100", "key": "PROJ-10", "self": "https://example.atlassian.net/PROJ-10"
        }))
    }

    /// Mocks what a clone of `PROJ-1` reads and writes, after any mocks that
    /// are to answer in their place.
    async fn mount_whole_clone(server: &MockServer) {
        mount_original(server).await;
        mount_create(server, "CLONE - Original", "PROJ-10").await;
        mount_create(server, "Sub", "PROJ-11").await;
        mount_links(server, 201).await;
        mount_attachment_copy(server, "PROJ-10").await;
    }

    /// Plans the clone of `PROJ-1` with everything, then runs it as work that
    /// `token` cancels.
    async fn run_cancellable_clone(
        server: &MockServer,
        token: CancellationToken,
    ) -> Result<CloneReport> {
        let client = client(server);
        let plan = plan_clone(&client, "PROJ-1", &everything()).await.unwrap();
        interrupt::scope(token, run_clone(&client, plan)).await
    }

    /// How many writes and attachment downloads `server` has had.
    async fn sent(server: &MockServer) -> [usize; 4] {
        let count = |verb, at| async move { requests(server, verb, at).await.len() };
        [
            count("POST", "/rest/api/3/issue").await,
            count("POST", "/rest/api/3/issueLink").await,
            count("GET", "/rest/api/3/attachment/content/30").await,
            count("POST", "/rest/api/3/issue/PROJ-10/attachments").await,
        ]
    }

    #[tokio::test]
    async fn a_clone_cancelled_during_a_create_sends_nothing_after_it() {
        let server = MockServer::start().await;
        let token = CancellationToken::new();
        cancel_on(
            &server,
            &token,
            "POST",
            "/rest/api/3/issue",
            created_clone(),
        )
        .await;
        mount_whole_clone(&server).await;

        let report = run_cancellable_clone(&server, token).await.unwrap();

        assert_eq!(sent(&server).await, [1, 0, 0, 0]);
        assert_eq!(report.clones.len(), 1);
        assert_eq!(
            report.failed,
            [
                "sub-task PROJ-2 was not cloned: the request was cancelled",
                "link PROJ-10 Cloners PROJ-1 was not made: the request was cancelled",
                "link PROJ-10 Blocks PROJ-5 was not made: the request was cancelled",
                "link PROJ-6 Relates PROJ-10 was not made: the request was cancelled",
                "the attachments of PROJ-1 were not copied to PROJ-10: the request was cancelled",
            ]
        );
        let progress = report.progress();
        assert!(
            progress.starts_with(
                "Created PROJ-10 as a clone of PROJ-1. Not done: sub-task PROJ-2 was not cloned"
            ),
            "{progress}"
        );
    }

    #[tokio::test]
    async fn a_clone_cancelled_during_a_link_makes_no_more() {
        let server = MockServer::start().await;
        let token = CancellationToken::new();
        cancel_on(
            &server,
            &token,
            "POST",
            "/rest/api/3/issueLink",
            ResponseTemplate::new(201),
        )
        .await;
        mount_whole_clone(&server).await;

        let report = run_cancellable_clone(&server, token).await.unwrap();

        assert_eq!(sent(&server).await, [2, 1, 0, 0]);
        let progress = report.progress();
        assert!(
            progress.starts_with(
                "Created PROJ-10 as a clone of PROJ-1, linked PROJ-10 Cloners PROJ-1; \
                 PROJ-11 as a clone of PROJ-2. Not done: link "
            ),
            "{progress}"
        );
    }

    #[tokio::test]
    async fn a_clone_cancelled_during_a_download_uploads_nothing() {
        let server = MockServer::start().await;
        let token = CancellationToken::new();
        cancel_on(
            &server,
            &token,
            "GET",
            "/rest/api/3/attachment/content/30",
            ResponseTemplate::new(200).set_body_bytes(b"hello".to_vec()),
        )
        .await;
        mount_whole_clone(&server).await;

        let report = run_cancellable_clone(&server, token).await.unwrap();

        let [_, _, downloads, uploads] = sent(&server).await;
        assert_eq!((downloads, uploads), (1, 0));
        assert!(report.failed.contains(
            &"the attachments of PROJ-1 were not copied to PROJ-10: the request was cancelled"
                .to_string()
        ));
    }

    #[tokio::test]
    async fn a_clone_cancelled_during_its_upload_names_what_it_attached() {
        let server = MockServer::start().await;
        let token = CancellationToken::new();
        cancel_on(
            &server,
            &token,
            "POST",
            "/rest/api/3/issue/PROJ-10/attachments",
            ResponseTemplate::new(200).set_body_json(json!([{
                "id": "31", "filename": "note.txt", "size": 5, "mimeType": "text/plain",
                "content": "https://example.atlassian.net/rest/api/3/attachment/content/31"
            }])),
        )
        .await;
        mount_whole_clone(&server).await;

        let report = run_cancellable_clone(&server, token).await.unwrap();

        let progress = report.progress();
        assert!(progress.contains(", attached note.txt"), "{progress}");
    }

    #[tokio::test]
    async fn a_clone_already_cancelled_creates_nothing() {
        let server = MockServer::start().await;
        mount_whole_clone(&server).await;

        let err = run_cancellable_clone(&server, cancelled())
            .await
            .unwrap_err();

        assert_eq!(
            err.downcast::<Cancelled>().unwrap().0,
            "The request was cancelled before anything was submitted"
        );
        assert_eq!(sent(&server).await, [0, 0, 0, 0]);
    }

    #[tokio::test]
    async fn clone_copies_timetracking_cascading_select_and_active_sprint() {
        let server = MockServer::start().await;
        let screen = json!({
            "summary": screen_field("Summary", json!({"type": "string", "system": "summary"})),
            "timetracking": screen_field("Time tracking", json!({
                "type": "timetracking", "system": "timetracking"
            })),
            "customfield_106": {
                "name": "Region",
                "schema": {
                    "type": "option-with-child",
                    "custom": "com.atlassian.jira.plugin.system.customfieldtypes:cascadingselect"
                },
                "allowedValues": [{
                    "id": "10100",
                    "value": "Europe",
                    "children": [{"id": "10101", "value": "France"}]
                }]
            },
            "customfield_107": screen_field("Sprint", json!({
                "type": "array",
                "items": "json",
                "custom": "com.pyxis.greenhopper.jira:gh-sprint"
            }))
        });
        mount_screens(&server, "PROJ", &[("Task", "10001", screen.clone())]).await;
        mount_issue(
            &server,
            "PROJ-1",
            json!({
                "summary": "With new field types",
                "status": {"name": "To Do"},
                "issuetype": {"name": "Task"},
                "timetracking": {
                    "originalEstimate": "2h",
                    "remainingEstimate": "1h",
                    "timeSpent": "1h",
                    "originalEstimateSeconds": 7200,
                    "remainingEstimateSeconds": 3600,
                    "timeSpentSeconds": 3600
                },
                "customfield_106": {
                    "self": "https://example.atlassian.net/rest/api/3/customFieldOption/10100",
                    "id": "10100",
                    "value": "Europe",
                    "child": {
                        "self": "https://example.atlassian.net/rest/api/3/customFieldOption/10101",
                        "id": "10101",
                        "value": "France"
                    }
                },
                "customfield_107": [
                    {"id": 12, "name": "Sprint 1", "state": "closed", "boardId": 5},
                    {"id": 15, "name": "Sprint 2", "state": "active", "boardId": 5}
                ]
            }),
            screen,
        )
        .await;
        // Also mount site fields so `ids_to_key_by` does not warn.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;

        let plan = plan_clone(&client(&server), "PROJ-1", &CloneOptions::default())
            .await
            .unwrap();
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        let fields = &plan.issues[0].fields;
        assert_eq!(
            fields["timetracking"],
            json!({"originalEstimate": "2h", "remainingEstimate": "1h"})
        );
        assert_eq!(
            fields["customfield_106"],
            json!({"value": "Europe", "child": {"value": "France"}})
        );
        assert_eq!(fields["customfield_107"], json!(15));
    }

    #[tokio::test]
    async fn a_clone_of_an_attachment_image_creates_nothing() {
        // Issue rust-works/jiraiya#915: the clone would be a new broken image.
        let textarea = json!({
            "type": "string",
            "custom": "com.atlassian.jira.plugin.system.customfieldtypes:textarea"
        });
        for field in ["description", "customfield_108"] {
            let server = MockServer::start().await;
            let mut fields = original_fields(&server);
            // The create screen lacks it, which would be refused first.
            fields.as_object_mut().unwrap().remove("customfield_102");
            fields[field] = crate::test_support::broken_image_body();
            let mut edit_screen = original_edit_screen();
            edit_screen["customfield_108"] = screen_field("Notes", textarea.clone());
            let mut create_screen = task_screen();
            create_screen["customfield_108"] = screen_field("Notes", textarea.clone());
            mount_issue(&server, "PROJ-1", fields, edit_screen).await;
            mount_screens(&server, "PROJ", &[("Task", "10001", create_screen)]).await;
            crate::test_support::mount_project_priorities(&server, "PROJ", &["Medium"]).await;
            Mock::given(method("GET"))
                .and(path("/rest/api/3/field"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
                .mount(&server)
                .await;

            let err = plan_clone(&client(&server), "PROJ-1", &CloneOptions::default())
                .await
                .unwrap_err();

            let message = format!("{err:#}");
            assert!(message.contains("`attachment:a.png`"), "{message}");
            assert!(message.contains("a clone does not embed"), "{message}");
            assert!(!message.contains("jira write"), "{message}");
            assert!(requests(&server, "POST", "/rest/api/3/issue")
                .await
                .is_empty());
        }
    }

    #[tokio::test]
    async fn a_clone_and_its_subtasks_are_given_the_copied_team() {
        // Issue rust-works/jiraiya#516: a team used to be skipped.
        use crate::atlassian::jira_team::test_support::{team_meta, team_read, TEAM_ID};

        let server = MockServer::start().await;
        let team = team_read(TEAM_ID, "Platform");
        let editable = json!({"customfield_10500": team_meta()});
        mount_issue(
            &server,
            "PROJ-1",
            json!({
                "summary": "Original",
                "issuetype": {"name": "Task"},
                "project": {"key": "PROJ"},
                "customfield_10500": team,
                "subtasks": [{"key": "PROJ-2", "fields": {"summary": "Sub"}}]
            }),
            editable.clone(),
        )
        .await;
        mount_issue(
            &server,
            "PROJ-2",
            json!({
                "summary": "Sub",
                "issuetype": {"name": "Sub-task"},
                "parent": {"key": "PROJ-1", "fields": {"summary": "Original"}},
                "customfield_10500": team
            }),
            editable,
        )
        .await;
        let summary = screen_field("Summary", json!({"type": "string", "system": "summary"}));
        let parent = screen_field("Parent", json!({"type": "issuelink", "system": "parent"}));
        mount_screens(
            &server,
            "PROJ",
            &[
                (
                    "Task",
                    "10001",
                    json!({"summary": summary, "customfield_10500": team_meta()}),
                ),
                (
                    "Sub-task",
                    "10002",
                    json!({"summary": summary, "parent": parent, "customfield_10500": team_meta()}),
                ),
            ],
        )
        .await;
        mount_create(&server, "CLONE - Original", "PROJ-10").await;
        mount_create(&server, "Sub", "PROJ-11").await;
        mount_links(&server, 201).await;
        let client = client(&server);
        let options = CloneOptions {
            with_subtasks: true,
            ..CloneOptions::default()
        };

        let (report, warnings) = Box::pin(crate::atlassian::warnings::collect(async {
            let plan = plan_clone(&client, "PROJ-1", &options).await?;
            run_clone(&client, plan).await
        }))
        .await;
        assert!(report.unwrap().failed.is_empty());
        let creates = json_bodies(&server, "POST", "/rest/api/3/issue").await;
        assert_eq!(creates.len(), 2);
        for create in creates {
            assert_eq!(create["fields"]["customfield_10500"], TEAM_ID);
        }
        // The sub-task has its parent's team anyway, so nothing is said of it.
        assert!(!warnings.iter().any(|w| w.contains("team")), "{warnings:?}");
    }
}
