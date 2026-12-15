//! Writing Jira Cloud custom fields, their contexts and their options
//! (rust-works/jiraiya#959):
//! - `POST /rest/api/3/field`, `PUT /rest/api/3/field/{fieldId}`
//! - `POST /rest/api/3/field/{id}/trash` and `/restore`
//! - `/rest/api/3/field/{fieldId}/context[/{contextId}[/project]]`
//! - `/rest/api/3/field/{fieldId}/context/{contextId}/option[/{optionId}]`
//!
//! Every write is a `FieldChange`, which `AtlassianClient::plan_field_change`
//! reads the site for and turns into a `FieldWrite`: the request, what it
//! reaches, replaces or removes, and whether it is to be confirmed. The CLI
//! and MCP layers show that and then send it, so a dry run, a confirmation and
//! the write itself describe the same thing. The changes to field schemes and
//! field associations are planned in [`super::jira_field_scheme`].
//!
//! What Jira does, as seen on a live site:
//! - A new field gets a global context and is in no field scheme.
//! - Jira refuses to delete a field's global context, or to give it projects.
//! - A new context has no options, so a project moved into it can pick none of
//!   the global context's until they are added.
//! - Deleting an option that issues have succeeds, and clears their value.
//!
//! Server and Data Center are not supported: every change is refused for a
//! personal access token before anything is sent. So are the fields and
//! projects of team-managed projects, which these APIs do not manage.

use std::collections::{HashMap, HashSet};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_scheme::TEAM_MANAGED;
use crate::atlassian::jira_types::JiraFieldOption;
use crate::atlassian::request_url::{path_segment, query_value};
use crate::atlassian::unconfirmed_create::Create;

/// The prefix of the key of every built-in custom field type and searcher.
const PLUGIN_PREFIX: &str = "com.atlassian.jira.plugin.system.customfieldtypes:";

/// The built-in custom field types by short name, each with the searcher a
/// field of it is given: a field created without one is not searchable.
const FIELD_TYPES: [(&str, &str); 21] = [
    ("cascadingselect", "cascadingselectsearcher"),
    ("datepicker", "daterange"),
    ("datetime", "datetimerange"),
    ("float", "exactnumber"),
    ("grouppicker", "grouppickersearcher"),
    ("importid", "exactnumber"),
    ("labels", "labelsearcher"),
    ("multicheckboxes", "multiselectsearcher"),
    ("multigrouppicker", "multiselectsearcher"),
    ("multiselect", "multiselectsearcher"),
    ("multiuserpicker", "userpickergroupsearcher"),
    ("multiversion", "versionsearcher"),
    ("project", "projectsearcher"),
    ("radiobuttons", "multiselectsearcher"),
    ("readonlyfield", "textsearcher"),
    ("select", "multiselectsearcher"),
    ("textarea", "textsearcher"),
    ("textfield", "textsearcher"),
    ("url", "exacttextsearcher"),
    ("userpicker", "userpickergroupsearcher"),
    ("version", "versionsearcher"),
];

/// The built-in types whose values are options of a context.
const OPTION_TYPES: [&str; 5] = [
    "cascadingselect",
    "multicheckboxes",
    "multiselect",
    "radiobuttons",
    "select",
];

/// Most options one request creates.
const MAX_NEW_OPTIONS: usize = 1000;

/// Most options of a context whose issues are counted in one query.
const MAX_COUNTED_OPTIONS: usize = 1000;

/// A write to a custom field, a context, an option, a field scheme or a field
/// association. Fields, contexts, options and schemes are named by ID,
/// projects by key or ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FieldChange {
    /// Creates a custom field.
    CreateField {
        name: String,
        field_type: String,
        description: Option<String>,
        /// `None` picks the type's searcher; `none` sends none.
        searcher: Option<String>,
    },
    /// Replaces a custom field's name, description or searcher.
    UpdateField {
        field: String,
        name: Option<String>,
        description: Option<String>,
        searcher: Option<String>,
    },
    /// Moves a custom field to the trash.
    TrashField { field: String },
    /// Takes a custom field out of the trash.
    RestoreField { field: String },
    /// Creates a context of a custom field.
    CreateContext {
        field: String,
        name: String,
        description: Option<String>,
        projects: Vec<String>,
        /// Makes it apply to every project; needed when `projects` is empty.
        all_projects: bool,
        issue_types: Vec<String>,
    },
    /// Replaces a context's name or description.
    UpdateContext {
        field: String,
        context: String,
        name: Option<String>,
        description: Option<String>,
    },
    /// Deletes a context and its options.
    DeleteContext { field: String, context: String },
    /// Moves projects into a context.
    AddContextProjects {
        field: String,
        context: String,
        projects: Vec<String>,
    },
    /// Moves projects out of a context.
    RemoveContextProjects {
        field: String,
        context: String,
        projects: Vec<String>,
    },
    /// Adds options to a context.
    AddOptions {
        field: String,
        context: Option<String>,
        values: Vec<String>,
        /// The parent of cascading-select child options.
        parent: Option<String>,
        disabled: bool,
    },
    /// Renames, disables or enables an option.
    UpdateOption {
        field: String,
        context: Option<String>,
        option: String,
        value: Option<String>,
        disabled: Option<bool>,
    },
    /// Deletes an option.
    DeleteOption {
        field: String,
        context: Option<String>,
        option: String,
    },
    /// Adds fields to the field schemes of projects.
    Associate {
        fields: Vec<String>,
        projects: Vec<String>,
    },
    /// Creates a field scheme as a copy of another.
    CloneScheme {
        scheme: String,
        name: String,
        description: Option<String>,
    },
    /// Moves projects to a field scheme.
    AssignScheme {
        scheme: String,
        projects: Vec<String>,
    },
    /// Sets whether a field of a scheme is required, or its description there.
    SetSchemeField {
        scheme: String,
        field: String,
        required: Option<bool>,
        description: Option<String>,
    },
    /// Removes fields from a field scheme.
    RemoveSchemeFields { scheme: String, fields: Vec<String> },
}

/// A write that has been checked and not sent.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FieldWrite {
    /// `POST`, `PUT` or `DELETE`.
    pub(crate) method: &'static str,
    /// The path it is sent to.
    pub(crate) path: String,
    /// The body it sends.
    pub(crate) body: Option<Value>,
    /// What it does, such as `delete option "A" (10001) of customfield_10001`.
    pub(crate) action: String,
    /// What says it was done.
    pub(crate) done: String,
    /// What it reaches, replaces or removes: shown before it is confirmed.
    pub(crate) notes: Vec<String>,
    /// Whether it replaces or removes configuration, reaches beyond what was
    /// named, or makes a second field of a name, and so is to be confirmed.
    pub(crate) confirm: bool,
    /// For a `POST` that makes something: what may have happened if its
    /// answer is lost, and how to check.
    create: Option<(String, String)>,
}

/// What a write answered with.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct FieldWritten {
    /// The ID of the field, context or scheme created.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<String>,
    /// The options created.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) options: Vec<CreatedOption>,
}

/// An option a write created.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CreatedOption {
    /// Option ID.
    pub(crate) id: String,
    /// Option value.
    pub(crate) value: String,
}

impl FieldWrite {
    /// A write of `body` to `path` that needs no confirmation.
    pub(crate) fn new(
        method: &'static str,
        path: String,
        body: Option<Value>,
        action: String,
        done: String,
    ) -> Self {
        Self {
            method,
            path,
            body,
            action,
            done,
            notes: Vec::new(),
            confirm: false,
            create: None,
        }
    }

    /// Marks it as replacing or removing configuration.
    pub(crate) fn confirmed(mut self) -> Self {
        self.confirm = true;
        self
    }

    /// Adds a note.
    pub(crate) fn note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    /// Says what may have happened if the answer of this `POST` is lost.
    pub(crate) fn creating(mut self, outcome: String, check: String) -> Self {
        self.create = Some((outcome, check));
        self
    }
}

/// A context of a custom field, as listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraFieldContext {
    /// Context ID.
    pub id: String,
    /// Context name.
    pub name: String,
    /// Description, when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Whether it applies to every project that no other context covers.
    pub global: bool,
    /// The keys of its projects (the ID of one whose key cannot be read).
    pub projects: Vec<String>,
    /// Whether it applies to every issue type.
    pub any_issue_type: bool,
    /// The IDs of its issue types, when it does not apply to all.
    pub issue_types: Vec<String>,
}

/// A context with the IDs of its projects and issue types.
#[derive(Debug, Clone)]
pub(crate) struct FieldContext {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) global: bool,
    pub(crate) any_issue_type: bool,
    pub(crate) project_ids: Vec<String>,
    pub(crate) issue_types: Vec<String>,
}

/// The projects that pick from a context, in a sentence.
struct ContextReach {
    note: String,
    /// Whether any project does, or may.
    any: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FieldProject {
    project_id: Value,
}

/// A custom field as `GET /rest/api/3/field/search` gives it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClassicField {
    id: String,
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    searcher_key: Option<String>,
    #[serde(default)]
    is_locked: bool,
    #[serde(default)]
    projects_count: Option<u64>,
    #[serde(default)]
    contexts_count: Option<u64>,
    #[serde(default)]
    screens_count: Option<u64>,
    #[serde(default)]
    schema: Option<ClassicSchema>,
}

#[derive(Debug, Clone, Deserialize)]
struct ClassicSchema {
    #[serde(default)]
    custom: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContextEntry {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    is_global_context: bool,
    #[serde(default)]
    is_any_issue_type: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContextProjectEntry {
    context_id: String,
    #[serde(default)]
    project_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContextIssueTypeEntry {
    context_id: String,
    #[serde(default)]
    issue_type_id: Option<String>,
}

#[derive(Deserialize)]
struct ProjectKeys {
    values: Vec<ProjectKey>,
}

#[derive(Deserialize)]
struct ProjectKey {
    id: String,
    key: String,
}

#[derive(Deserialize)]
struct FieldPage {
    values: Vec<ClassicField>,
}

/// A company-managed project a change names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompanyProject {
    pub(crate) id: String,
    pub(crate) key: String,
}

/// The keys of `projects`, for a message.
pub(crate) fn keys_of(projects: &[CompanyProject]) -> String {
    projects
        .iter()
        .map(|p| p.key.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The number of a custom field's ID (`10001` of `customfield_10001`).
fn custom_field_number(field: &str) -> Result<&str> {
    field
        .strip_prefix("customfield_")
        .filter(|n| is_number(n))
        .ok_or_else(|| {
            anyhow!(
                "{field:?} is not a custom field ID (such as customfield_10001); `jira field \
                 list` (MCP: `jira_field_list`) shows them"
            )
        })
}

/// Whether `value` is a numeric ID.
fn is_number(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
}

/// Fails unless `value` is a numeric ID; `what` names it.
pub(crate) fn require_number(what: &str, value: &str) -> Result<()> {
    if is_number(value) {
        Ok(())
    } else {
        bail!("Invalid {what} {value:?}: it is a number")
    }
}

/// Fails for a `name` that is blank; `what` names it.
pub(crate) fn require_text(what: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        bail!("The {what} is blank, so nothing was changed");
    }
    Ok(())
}

/// The full key of the field type `field_type` names, and the short name of a
/// built-in one.
fn field_type_key(field_type: &str) -> Result<(String, Option<&'static str>)> {
    let short = field_type.strip_prefix(PLUGIN_PREFIX).unwrap_or(field_type);
    if let Some((name, _)) = FIELD_TYPES
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(short))
    {
        return Ok((format!("{PLUGIN_PREFIX}{name}"), Some(name)));
    }
    if field_type.contains(':') {
        return Ok((field_type.to_string(), None));
    }
    let known = FIELD_TYPES.map(|(name, _)| name).join(", ");
    bail!(
        "Unknown field type {field_type:?}: give one of {known}, or the full key of an app's type"
    )
}

/// The full key of the searcher `searcher` names; `none` for none.
fn searcher_key(searcher: &str) -> Result<Option<String>> {
    if searcher.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    require_text("searcher", searcher)?;
    Ok(Some(if searcher.contains(':') {
        searcher.to_string()
    } else {
        format!("{PLUGIN_PREFIX}{searcher}")
    }))
}

/// `value` quoted for a message.
fn quoted(value: &str) -> String {
    format!("{value:?}")
}

impl AtlassianClient {
    /// Refuses a personal access token, before anything is sent.
    pub(crate) fn require_cloud_field_admin(&self) -> Result<()> {
        self.require_jira_cloud(
            "Managing Jira fields, contexts, options and field schemes",
            ServerDcGap::CloudOnly,
        )
    }

    /// Reads what `change` touches and builds the request that would make it.
    ///
    /// # Errors
    ///
    /// When a value is refused, what is named cannot be read, or Jira would
    /// refuse the change for a reason known beforehand. Nothing is written.
    pub(crate) async fn plan_field_change(&self, change: &FieldChange) -> Result<FieldWrite> {
        self.require_cloud_field_admin()?;
        match change {
            FieldChange::CreateField {
                name,
                field_type,
                description,
                searcher,
            } => {
                self.plan_field_create(
                    name,
                    field_type,
                    description.as_deref(),
                    searcher.as_deref(),
                )
                .await
            }
            FieldChange::UpdateField {
                field,
                name,
                description,
                searcher,
            } => {
                self.plan_field_update(
                    field,
                    name.as_deref(),
                    description.as_deref(),
                    searcher.as_deref(),
                )
                .await
            }
            FieldChange::TrashField { field } => self.plan_field_trash(field).await,
            FieldChange::RestoreField { field } => self.plan_field_restore(field).await,
            FieldChange::CreateContext {
                field,
                name,
                description,
                projects,
                all_projects,
                issue_types,
            } => {
                self.plan_context_create(
                    field,
                    name,
                    description.as_deref(),
                    projects,
                    *all_projects,
                    issue_types,
                )
                .await
            }
            FieldChange::UpdateContext {
                field,
                context,
                name,
                description,
            } => {
                self.plan_context_update(field, context, name.as_deref(), description.as_deref())
                    .await
            }
            FieldChange::DeleteContext { field, context } => {
                self.plan_context_delete(field, context).await
            }
            FieldChange::AddContextProjects {
                field,
                context,
                projects,
            } => self.plan_context_add(field, context, projects).await,
            FieldChange::RemoveContextProjects {
                field,
                context,
                projects,
            } => self.plan_context_remove(field, context, projects).await,
            FieldChange::AddOptions {
                field,
                context,
                values,
                parent,
                disabled,
            } => {
                self.plan_options_add(
                    field,
                    context.as_deref(),
                    values,
                    parent.as_deref(),
                    *disabled,
                )
                .await
            }
            FieldChange::UpdateOption {
                field,
                context,
                option,
                value,
                disabled,
            } => {
                self.plan_option_update(
                    field,
                    context.as_deref(),
                    option,
                    value.as_deref(),
                    *disabled,
                )
                .await
            }
            FieldChange::DeleteOption {
                field,
                context,
                option,
            } => {
                self.plan_option_delete(field, context.as_deref(), option)
                    .await
            }
            FieldChange::Associate { fields, projects } => {
                self.plan_association(fields, projects).await
            }
            FieldChange::CloneScheme {
                scheme,
                name,
                description,
            } => {
                self.plan_scheme_clone(scheme, name, description.as_deref())
                    .await
            }
            FieldChange::AssignScheme { scheme, projects } => {
                self.plan_scheme_assign(scheme, projects).await
            }
            FieldChange::SetSchemeField {
                scheme,
                field,
                required,
                description,
            } => {
                self.plan_scheme_set(scheme, field, *required, description.as_deref())
                    .await
            }
            FieldChange::RemoveSchemeFields { scheme, fields } => {
                self.plan_scheme_remove(scheme, fields).await
            }
        }
    }

    /// Sends `write`.
    ///
    /// # Errors
    ///
    /// When it fails, fails in part, or (for a create) may have happened.
    pub(crate) async fn send_field_write(&self, write: &FieldWrite) -> Result<FieldWritten> {
        let url = format!("{}{}", self.instance_url(), write.path);
        let create = write
            .create
            .as_ref()
            .map(|(outcome, check)| Create::new(outcome.clone(), check.clone()));
        let sent = match (write.method, &write.body) {
            ("POST", Some(body)) => self.post_json(&url, body).await,
            ("POST", None) => self.post_json(&url, &json!({})).await,
            ("PUT", Some(body)) => self.put_json(&url, body).await,
            ("DELETE", Some(body)) => self.delete_json(&url, body).await,
            ("DELETE", None) => self.delete(&url).await,
            (method, _) => bail!("Cannot send a {method} request without a body"),
        };
        let response = match &create {
            Some(create) => {
                let response = sent.map_err(|error| create.send_failed(error))?;
                Self::ensure_created(response, create).await?
            }
            None => Self::ensure_success(sent?).await?,
        };
        if response.status().as_u16() == 204 {
            return Ok(FieldWritten::default());
        }
        let text = response.text().await;
        let answer: Option<Value> = text.as_ref().ok().and_then(|text| {
            if text.trim().is_empty() {
                Some(Value::Null)
            } else {
                serde_json::from_str(text).ok()
            }
        });
        let Some(answer) = answer else {
            let unread = anyhow!("Jira answered with success, but its answer could not be read");
            return Err(match &create {
                Some(create) => create.response_unread(unread),
                None => unread,
            });
        };
        check_results(&answer)?;
        Ok(FieldWritten {
            id: answer.get("id").and_then(id_text),
            options: answer
                .get("options")
                .filter(|_| write.method == "POST")
                .and_then(|o| serde_json::from_value(o.clone()).ok())
                .unwrap_or_default(),
        })
    }

    /// The contexts of a custom field, with the keys of their projects.
    ///
    /// # Errors
    ///
    /// When the field or its contexts cannot be read.
    pub async fn list_jira_field_contexts(&self, field: &str) -> Result<Vec<JiraFieldContext>> {
        self.require_cloud_field_admin()?;
        custom_field_number(field)?;
        let contexts = self.read_contexts(field).await?;
        let ids: Vec<String> = contexts
            .iter()
            .flat_map(|c| c.project_ids.iter().cloned())
            .collect();
        let keys = self.project_keys(&ids).await?;
        Ok(contexts
            .into_iter()
            .map(|c| JiraFieldContext {
                projects: c
                    .project_ids
                    .iter()
                    .map(|id| keys.get(id).unwrap_or(id).clone())
                    .collect(),
                id: c.id,
                name: c.name,
                description: c.description,
                global: c.global,
                any_issue_type: c.any_issue_type,
                issue_types: c.issue_types,
            })
            .collect())
    }

    /// `/rest/api/3/field/{field}`, followed by `rest`.
    fn field_url(&self, field: &str, rest: &str) -> Result<String> {
        Ok(self.jira_api_url(&format!("field/{}{rest}", path_segment("field ID", field)?)))
    }

    /// The path of the context `context` of `field`, followed by `rest`.
    fn context_path(&self, field: &str, context: &str, rest: &str) -> Result<String> {
        require_number("context ID", context)?;
        Ok(self.path_of(&self.field_url(field, &format!("/context/{context}{rest}"))?))
    }

    /// The custom field `field`, from the trash when `trashed`; `None` when
    /// Jira has no company-managed field of that ID there.
    async fn find_classic_field(&self, field: &str, trashed: bool) -> Result<Option<ClassicField>> {
        custom_field_number(field)?;
        let url = if trashed {
            format!(
                "{}?id={}",
                self.jira_api_url("field/search/trashed"),
                query_value(field)
            )
        } else {
            format!(
                "{}?id={}&expand=searcherKey,isLocked,screensCount,contextsCount,projectsCount",
                self.jira_api_url("field/search"),
                query_value(field)
            )
        };
        let page: FieldPage = Self::parse_json(
            Self::ensure_success(self.get_json(&url).await?).await?,
            "Failed to parse field search response",
        )
        .await?;
        Ok(page.values.into_iter().find(|f| f.id == field))
    }

    /// The IDs of the company-managed custom fields named `name`, in any
    /// case. `GET /rest/api/3/field` leaves out a field that no project has,
    /// so this searches.
    async fn custom_fields_named(&self, name: &str) -> Result<Vec<String>> {
        let url = format!(
            "{}?type=custom&query={}",
            self.jira_api_url("field/search"),
            query_value(name)
        );
        let fields: Vec<ClassicField> = self.offset_pages(&url, "fields").await?;
        let wanted = name.to_lowercase();
        Ok(fields
            .into_iter()
            .filter(|f| f.name.to_lowercase() == wanted)
            .map(|f| f.id)
            .collect())
    }

    /// The name of the company-managed custom field `field`, which may be one
    /// that no project has yet.
    pub(crate) async fn custom_field_name(&self, field: &str) -> Result<String> {
        Ok(self.classic_field(field).await?.name)
    }

    /// [`Self::find_classic_field`] of a field in use.
    async fn classic_field(&self, field: &str) -> Result<ClassicField> {
        self.find_classic_field(field, false).await?.ok_or_else(|| {
            anyhow!(
                "There is no company-managed custom field {field} that you can see (it may be in \
                 the trash, or belong to a team-managed project), so nothing was changed"
            )
        })
    }

    /// The contexts of `field`, each with its project and issue type IDs.
    pub(crate) async fn read_contexts(&self, field: &str) -> Result<Vec<FieldContext>> {
        let base = self.field_url(field, "/context")?;
        let contexts: Vec<ContextEntry> = self.offset_pages(&base, "field contexts").await?;
        let projects: Vec<ContextProjectEntry> = self
            .offset_pages(&format!("{base}/projectmapping"), "context projects")
            .await?;
        let issue_types: Vec<ContextIssueTypeEntry> = self
            .offset_pages(&format!("{base}/issuetypemapping"), "context issue types")
            .await?;
        Ok(contexts
            .into_iter()
            .map(|c| FieldContext {
                project_ids: unique(
                    projects
                        .iter()
                        .filter(|p| p.context_id == c.id)
                        .filter_map(|p| p.project_id.clone()),
                ),
                issue_types: unique(
                    issue_types
                        .iter()
                        .filter(|t| t.context_id == c.id)
                        .filter_map(|t| t.issue_type_id.clone()),
                ),
                id: c.id,
                name: c.name,
                description: c.description.filter(|d| !d.is_empty()),
                global: c.is_global_context,
                any_issue_type: c.is_any_issue_type,
            })
            .collect())
    }

    /// The keys of the projects of `ids`, by ID. A project that is not found
    /// has no entry.
    async fn project_keys(&self, ids: &[String]) -> Result<HashMap<String, String>> {
        let ids = unique(ids.iter().filter(|id| is_number(id)).cloned());
        let mut keys = HashMap::new();
        for chunk in ids.chunks(50) {
            let query: Vec<String> = chunk.iter().map(|id| format!("id={id}")).collect();
            let url = format!(
                "{}?{}&maxResults=50&status=live&status=archived&status=deleted",
                self.jira_api_url("project/search"),
                query.join("&")
            );
            let page: ProjectKeys = Self::parse_json(
                Self::ensure_success(self.get_json(&url).await?).await?,
                "Failed to parse JIRA project search response",
            )
            .await?;
            keys.extend(page.values.into_iter().map(|p| (p.id, p.key)));
        }
        Ok(keys)
    }

    /// The company-managed projects `projects` names, by key or ID, each once.
    pub(crate) async fn company_projects(
        &self,
        projects: &[String],
    ) -> Result<Vec<CompanyProject>> {
        if projects.is_empty() {
            bail!("No project was named, so nothing was changed");
        }
        let mut found: Vec<CompanyProject> = Vec::new();
        for name in projects {
            require_text("project", name)?;
            let project = self.get_project(name.trim()).await.with_context(|| {
                format!("Failed to read project {name}, so nothing was changed")
            })?;
            if project.style.as_deref() == Some(TEAM_MANAGED) {
                bail!(
                    "Project {} is team-managed, and these changes are for company-managed \
                     projects only, so nothing was changed",
                    project.key
                );
            }
            if found.iter().all(|p| p.id != project.id) {
                found.push(CompanyProject {
                    id: project.id,
                    key: project.key,
                });
            }
        }
        Ok(found)
    }

    /// The IDs of the projects that have `field`.
    async fn field_projects(&self, field: &str) -> Result<Vec<String>> {
        let url = self.field_url(field, "/association/project")?;
        let entries: Vec<FieldProject> = self.offset_pages(&url, "field projects").await?;
        Ok(unique(
            entries.iter().filter_map(|p| id_text(&p.project_id)),
        ))
    }

    /// The keys of the projects of `ids` for a message, the ID standing for
    /// one whose key cannot be read.
    async fn key_list(&self, ids: &[String]) -> Result<String> {
        let keys = self.project_keys(ids).await?;
        Ok(ids
            .iter()
            .map(|id| keys.get(id).unwrap_or(id).as_str())
            .collect::<Vec<_>>()
            .join(", "))
    }

    /// The projects that pick from `context`, which `named` names: what a
    /// change to its options reaches. The global context serves every project
    /// that has the field, save those with a context of their own, which use
    /// it only for the issue types theirs leaves out.
    async fn context_reach(
        &self,
        field: &str,
        named: &str,
        context: &FieldContext,
        contexts: &[FieldContext],
    ) -> Result<ContextReach> {
        let types = if context.any_issue_type {
            String::new()
        } else {
            format!(" for issue type(s) {}", context.issue_types.join(", "))
        };
        if !context.global {
            if context.project_ids.is_empty() {
                return Ok(ContextReach {
                    note: format!("No project is in {named}, so none picks from it."),
                    any: false,
                });
            }
            let keys = self.key_list(&context.project_ids).await?;
            return Ok(ContextReach {
                note: format!("This reaches the project(s) of {named}{types}: {keys}."),
                any: true,
            });
        }
        let of_contexts = |any_issue_type: bool| {
            unique(
                contexts
                    .iter()
                    .filter(|c| !c.global && c.any_issue_type == any_issue_type)
                    .flat_map(|c| c.project_ids.iter().cloned()),
            )
        };
        let own = of_contexts(true);
        let projects = match self.field_projects(field).await {
            Ok(projects) => projects,
            Err(error) => {
                let except = if own.is_empty() {
                    String::new()
                } else {
                    format!(
                        " except those with a context of their own ({})",
                        self.key_list(&own).await?
                    )
                };
                return Ok(ContextReach {
                    note: format!(
                        "This reaches every project that has the field{except}, through \
                         {named}{types}. Which projects have it could not be read: {error:#}"
                    ),
                    any: true,
                });
            }
        };
        let reached: Vec<String> = projects
            .iter()
            .filter(|id| !own.contains(id))
            .cloned()
            .collect();
        if reached.is_empty() {
            let why = if projects.is_empty() {
                "no project has the field"
            } else {
                "every project that has the field has a context of its own"
            };
            return Ok(ContextReach {
                note: format!("No project picks from {named} now: {why}."),
                any: false,
            });
        }
        let mut note = format!(
            "This reaches every project that has the field and no context of its own, through \
             {named}{types}: {}.",
            self.key_list(&reached).await?
        );
        let partly: Vec<String> = of_contexts(false)
            .into_iter()
            .filter(|id| reached.contains(id))
            .collect();
        if !partly.is_empty() {
            note.push_str(&format!(
                " {} use(s) it only for the issue types their own context leaves out.",
                self.key_list(&partly).await?
            ));
        }
        Ok(ContextReach { note, any: true })
    }

    /// A line saying how many issues match `jql`, or that they could not be
    /// counted; `which` describes them, such as `that have it`.
    async fn counted_issues(&self, jql: &str, which: &str) -> String {
        match self.approximate_count(jql).await {
            Ok(found) => format!("Jira counts {} issue(s) you can see {which}.", found.count),
            Err(error) => format!("The issues {which} could not be counted: {error:#}"),
        }
    }

    async fn plan_field_create(
        &self,
        name: &str,
        field_type: &str,
        description: Option<&str>,
        searcher: Option<&str>,
    ) -> Result<FieldWrite> {
        require_text("field name", name)?;
        let (type_key, short) = field_type_key(field_type)?;
        let searcher = match searcher {
            Some(searcher) => searcher_key(searcher)?,
            None => FIELD_TYPES
                .iter()
                .find(|(name, _)| Some(*name) == short)
                .map(|(_, searcher)| format!("{PLUGIN_PREFIX}{searcher}")),
        };
        let mut body = Map::new();
        body.insert("name".into(), name.into());
        body.insert("type".into(), type_key.clone().into());
        if let Some(description) = description {
            body.insert("description".into(), description.into());
        }
        if let Some(searcher) = &searcher {
            body.insert("searcherKey".into(), searcher.clone().into());
        }
        let same = self.custom_fields_named(name).await?;
        let kind = short.unwrap_or(&type_key);
        let named = format!("{kind} custom field {}", quoted(name));
        let mut write = FieldWrite::new(
            "POST",
            self.path_of(&self.jira_api_url("field")),
            Some(body.into()),
            format!("create the {named}"),
            format!("Created the {named}"),
        )
        .creating(
            format!("The custom field {} may have been created", quoted(name)),
            "in Jira's field settings before creating it again (`jira field list` does not \
             show a field that no project has)"
                .to_string(),
        );
        if !same.is_empty() {
            write = write.confirmed().note(format!(
                "There is already a custom field of this name ({}), and Jira allows a second: \
                 reuse it unless you mean to have both.",
                same.join(", ")
            ));
        }
        if searcher.is_none() {
            write = write.note("It is given no searcher, so it cannot be searched.");
        }
        write = write.note(
            "Jira gives it a context for all projects, but no project has the field until it is \
             in its field scheme: `jira field associate` (MCP: `jira_field_associate`).",
        );
        if short.is_some_and(|s| OPTION_TYPES.contains(&s)) {
            write = write.note("Add its options with `jira field option add`.");
        }
        Ok(write)
    }

    async fn plan_field_update(
        &self,
        field: &str,
        name: Option<&str>,
        description: Option<&str>,
        searcher: Option<&str>,
    ) -> Result<FieldWrite> {
        custom_field_number(field)?;
        if name.is_none() && description.is_none() && searcher.is_none() {
            bail!("Nothing to update: give a name, description or searcher");
        }
        if let Some(name) = name {
            require_text("field name", name)?;
        }
        let searcher = match searcher {
            Some(s) => Some(searcher_key(s)?.ok_or_else(|| {
                anyhow!("A field's searcher cannot be removed here; give a searcher")
            })?),
            None => None,
        };
        let current = self.classic_field(field).await?;
        let mut body = Map::new();
        let mut notes = Vec::new();
        for (key, what, new, old) in [
            ("name", "name", name, Some(current.name.as_str())),
            (
                "description",
                "description",
                description,
                current.description.as_deref(),
            ),
            (
                "searcherKey",
                "searcher",
                searcher.as_deref(),
                current.searcher_key.as_deref(),
            ),
        ] {
            if let Some(new) = new {
                body.insert(key.into(), new.into());
                notes.push(format!(
                    "{what}: {} becomes {}",
                    quoted(old.unwrap_or_default()),
                    quoted(new)
                ));
            }
        }
        let counted = current.projects_count.map_or_else(
            || "Jira does not say how many".to_string(),
            |count| format!("Jira counts {count}"),
        );
        notes.push(format!(
            "This changes the field in every project that has it ({counted})."
        ));
        let named = format!("custom field {} ({field})", quoted(&current.name));
        let mut write = FieldWrite::new(
            "PUT",
            self.path_of(&self.field_url(field, "")?),
            Some(body.into()),
            format!("update {named}"),
            format!("Updated {named}"),
        )
        .confirmed();
        write.notes = notes;
        Ok(write)
    }

    async fn plan_field_trash(&self, field: &str) -> Result<FieldWrite> {
        let current = self.classic_field(field).await?;
        let count = |n: Option<u64>| {
            n.map_or_else(|| "an unknown number of".to_string(), |n| n.to_string())
        };
        let named = format!("custom field {} ({field})", quoted(&current.name));
        let mut write = FieldWrite::new(
            "POST",
            self.path_of(&self.field_url(field, "/trash")?),
            None,
            format!("move {named} to the trash"),
            format!("Moved {named} to the trash"),
        )
        .confirmed()
        .note(format!(
            "Jira counts {} project(s), {} context(s) and {} screen(s) for it. None of them has \
             the field while it is in the trash, and whether a workflow rule or filter uses it is \
             not checked.",
            count(current.projects_count),
            count(current.contexts_count),
            count(current.screens_count),
        ))
        .note(format!(
            "`jira field restore {field}` brings it back; Jira deletes a trashed field for good \
             after 60 days."
        ));
        if current.is_locked {
            write = write.note("Jira marks this field as locked, and may refuse.");
        }
        Ok(write)
    }

    async fn plan_field_restore(&self, field: &str) -> Result<FieldWrite> {
        let trashed = self.find_classic_field(field, true).await?.ok_or_else(|| {
            anyhow!("There is no custom field {field} in the trash, so there is nothing to restore")
        })?;
        let named = format!("custom field {} ({field})", quoted(&trashed.name));
        Ok(FieldWrite::new(
            "POST",
            self.path_of(&self.field_url(field, "/restore")?),
            None,
            format!("restore {named} from the trash"),
            format!("Restored {named} from the trash"),
        ))
    }

    /// The note that moving `projects` out of the global context onto a
    /// context holding `options` options replaces what they pick from, with
    /// the count of their issues that have a value.
    async fn moved_off_global(
        &self,
        field: &str,
        projects: &[CompanyProject],
        global: &FieldContext,
        options: Option<usize>,
    ) -> Result<Vec<String>> {
        let number = custom_field_number(field)?;
        let has = match options {
            Some(0) | None => {
                "which has no options and no default value until they are added".to_string()
            }
            Some(n) => format!("and its {n} option(s)"),
        };
        let ids: Vec<&str> = projects.iter().map(|p| p.id.as_str()).collect();
        Ok(vec![
            format!(
                "{} stop(s) using the global context {} ({}) and use(s) this one, {has}. Values \
                 already on issues stay.",
                keys_of(projects),
                quoted(&global.name),
                global.id
            ),
            self.counted_issues(
                &format!(
                    "project in ({}) AND cf[{number}] is not EMPTY",
                    ids.join(", ")
                ),
                "in those projects with a value for the field",
            )
            .await,
        ])
    }

    async fn plan_context_create(
        &self,
        field: &str,
        name: &str,
        description: Option<&str>,
        projects: &[String],
        all_projects: bool,
        issue_types: &[String],
    ) -> Result<FieldWrite> {
        require_text("context name", name)?;
        if projects.is_empty() != all_projects {
            bail!(
                "Say which projects the context is for: name them, or ask for all projects \
                 (`--all-projects`; MCP: `all_projects`), but not both"
            );
        }
        for issue_type in issue_types {
            require_number("issue type ID", issue_type)?;
        }
        let current = self.classic_field(field).await?;
        let projects = if all_projects {
            Vec::new()
        } else {
            self.company_projects(projects).await?
        };
        let mut body = Map::new();
        body.insert("name".into(), name.into());
        if let Some(description) = description {
            body.insert("description".into(), description.into());
        }
        if !projects.is_empty() {
            let ids: Vec<&str> = projects.iter().map(|p| p.id.as_str()).collect();
            body.insert("projectIds".into(), json!(ids));
        }
        if !issue_types.is_empty() {
            body.insert("issueTypeIds".into(), json!(issue_types));
        }
        let whom = if all_projects {
            "all projects".to_string()
        } else {
            keys_of(&projects)
        };
        let named = format!(
            "context {} of {} ({field}) for {whom}",
            quoted(name),
            quoted(&current.name)
        );
        let mut write = FieldWrite::new(
            "POST",
            self.path_of(&self.field_url(field, "/context")?),
            Some(body.into()),
            format!("create the {named}"),
            format!("Created the {named}"),
        )
        .creating(
            format!("The context {} may have been created", quoted(name)),
            format!("with `jira field context list {field}` (MCP: `jira_field_context_list`)"),
        );
        let contexts = self.read_contexts(field).await?;
        let global = contexts.iter().find(|c| c.global);
        if all_projects {
            let new = FieldContext {
                id: String::new(),
                name: name.to_string(),
                description: None,
                global: true,
                any_issue_type: issue_types.is_empty(),
                project_ids: Vec::new(),
                issue_types: issue_types.to_vec(),
            };
            let reach = self
                .context_reach(
                    field,
                    &format!("the new context {}", quoted(name)),
                    &new,
                    &contexts,
                )
                .await?;
            write = write.note(reach.note);
            if reach.any && global.is_some() {
                write = write.confirmed().note(
                    "Those projects pick from it instead of the global context they use now, \
                     for the issue types it covers; it has no options and no default value \
                     until they are added.",
                );
            }
        } else if let Some(global) = global {
            write = write.confirmed();
            write.notes.extend(
                self.moved_off_global(field, &projects, global, None)
                    .await?,
            );
            if !issue_types.is_empty() {
                write = write.note("This applies to the named issue types only.");
            }
        }
        Ok(write)
    }

    /// The context `context` of `field`, and all the field's contexts.
    async fn context_of(
        &self,
        field: &str,
        context: &str,
    ) -> Result<(FieldContext, Vec<FieldContext>)> {
        custom_field_number(field)?;
        require_number("context ID", context)?;
        let contexts = self.read_contexts(field).await?;
        let found = contexts
            .iter()
            .find(|c| c.id == context)
            .cloned()
            .ok_or_else(|| {
                anyhow!("Field {field} has no context {context}, so nothing was changed")
            })?;
        Ok((found, contexts))
    }

    async fn plan_context_update(
        &self,
        field: &str,
        context: &str,
        name: Option<&str>,
        description: Option<&str>,
    ) -> Result<FieldWrite> {
        if name.is_none() && description.is_none() {
            bail!("Nothing to update: give a name or description");
        }
        if let Some(name) = name {
            require_text("context name", name)?;
        }
        let (current, _) = self.context_of(field, context).await?;
        let mut body = Map::new();
        let mut notes = Vec::new();
        if let Some(name) = name {
            body.insert("name".into(), name.into());
            notes.push(format!(
                "name: {} becomes {}",
                quoted(&current.name),
                quoted(name)
            ));
        }
        if let Some(description) = description {
            body.insert("description".into(), description.into());
            notes.push(format!(
                "description: {} becomes {}",
                quoted(current.description.as_deref().unwrap_or_default()),
                quoted(description)
            ));
        }
        let named = format!("context {} ({context}) of {field}", quoted(&current.name));
        let mut write = FieldWrite::new(
            "PUT",
            self.context_path(field, context, "")?,
            Some(body.into()),
            format!("update {named}"),
            format!("Updated {named}"),
        )
        .confirmed();
        write.notes = notes;
        Ok(write)
    }

    async fn plan_context_delete(&self, field: &str, context: &str) -> Result<FieldWrite> {
        let number = custom_field_number(field)?;
        let (current, contexts) = self.context_of(field, context).await?;
        if current.global {
            bail!(
                "Context {context} is the global context of {field}, which Jira does not delete, \
                 so nothing was changed"
            );
        }
        let keys = self.project_keys(&current.project_ids).await?;
        let projects: Vec<&str> = current
            .project_ids
            .iter()
            .map(|id| keys.get(id).unwrap_or(id).as_str())
            .collect();
        let options = if self.field_has_options(field).await? {
            Some(self.get_field_options(field, Some(context)).await?)
        } else {
            None
        };
        let named = format!("context {} ({context}) of {field}", quoted(&current.name));
        let fallback = contexts.iter().find(|c| c.global).map_or_else(
            || "are left without a context".to_string(),
            |global| {
                format!(
                    "go back to the global context {} ({})",
                    quoted(&global.name),
                    global.id
                )
            },
        );
        let mut write = FieldWrite::new(
            "DELETE",
            self.context_path(field, context, "")?,
            None,
            format!("delete the {named}"),
            format!("Deleted the {named}"),
        )
        .confirmed()
        .note(format!(
            "Its projects ({}) {fallback}.",
            if projects.is_empty() {
                "none".to_string()
            } else {
                projects.join(", ")
            }
        ));
        match options {
            None => {
                write = write.note(
                    "Anything set in it, such as a default value, is deleted with it and cannot \
                     be brought back.",
                );
            }
            Some(options) if options.is_empty() => {
                write = write.note(
                    "It has no options. Its default value, if it has one, is deleted with it and \
                     cannot be brought back.",
                );
            }
            Some(options) => {
                write = write.note(format!(
                    "Its {} option(s) and default value are deleted with it, and cannot be \
                     brought back.",
                    options.len()
                ));
                write = write.note(if options.len() <= MAX_COUNTED_OPTIONS {
                    let ids: Vec<&str> = options.iter().map(|o| o.id.as_str()).collect();
                    self.counted_issues(
                        &format!("cf[{number}] in ({})", ids.join(", ")),
                        "that have one of those options",
                    )
                    .await
                } else {
                    format!(
                        "The issues that have one of those options were not counted: there are \
                         more than {MAX_COUNTED_OPTIONS} options."
                    )
                });
            }
        }
        Ok(write)
    }

    async fn plan_context_add(
        &self,
        field: &str,
        context: &str,
        projects: &[String],
    ) -> Result<FieldWrite> {
        let (current, contexts) = self.context_of(field, context).await?;
        if current.global {
            bail!(
                "Context {context} is the global context of {field}, which Jira does not limit to \
                 projects, so nothing was changed; create a context for them with `jira field \
                 context create` (MCP: `jira_field_context_create`)"
            );
        }
        let mut projects = self.company_projects(projects).await?;
        projects.retain(|p| !current.project_ids.contains(&p.id));
        if projects.is_empty() {
            bail!("Every project named is already in context {context}, so nothing was changed");
        }
        let ids: Vec<&str> = projects.iter().map(|p| p.id.as_str()).collect();
        let named = format!(
            "{} to context {} ({context}) of {field}",
            keys_of(&projects),
            quoted(&current.name)
        );
        let mut write = FieldWrite::new(
            "PUT",
            self.context_path(field, context, "/project")?,
            Some(json!({ "projectIds": ids })),
            format!("add {named}"),
            format!("Added {named}"),
        );
        if let Some(global) = contexts.iter().find(|c| c.global) {
            let options = self.get_field_options_if_any(field, context).await?;
            write = write.confirmed();
            write.notes.extend(
                self.moved_off_global(field, &projects, global, options)
                    .await?,
            );
        }
        Ok(write)
    }

    /// Whether `field` is of a built-in type that has options.
    async fn field_has_options(&self, field: &str) -> Result<bool> {
        Ok(self
            .classic_field(field)
            .await?
            .schema
            .and_then(|schema| schema.custom)
            .is_some_and(|key| {
                key.strip_prefix(PLUGIN_PREFIX)
                    .is_some_and(|short| OPTION_TYPES.contains(&short))
            }))
    }

    /// The number of options of a context, `None` for a field whose type has
    /// none.
    async fn get_field_options_if_any(&self, field: &str, context: &str) -> Result<Option<usize>> {
        if !self.field_has_options(field).await? {
            return Ok(None);
        }
        Ok(Some(
            self.get_field_options(field, Some(context)).await?.len(),
        ))
    }

    async fn plan_context_remove(
        &self,
        field: &str,
        context: &str,
        projects: &[String],
    ) -> Result<FieldWrite> {
        let (current, contexts) = self.context_of(field, context).await?;
        let projects = self.company_projects(projects).await?;
        let strangers: Vec<&str> = projects
            .iter()
            .filter(|p| !current.project_ids.contains(&p.id))
            .map(|p| p.key.as_str())
            .collect();
        if !strangers.is_empty() {
            bail!(
                "Context {context} is not for {}, so nothing was changed",
                strangers.join(", ")
            );
        }
        let global = contexts.iter().find(|c| c.global);
        let empties = current.project_ids.len() == projects.len();
        if let (true, Some(global)) = (empties, global) {
            bail!(
                "That would leave context {context} without projects, making it apply to all of \
                 them, and {field} already has the global context {}; delete the context instead \
                 (`jira field context delete`; MCP: `jira_field_context_delete`). Nothing was \
                 changed",
                global.id
            );
        }
        let ids: Vec<&str> = projects.iter().map(|p| p.id.as_str()).collect();
        let named = format!(
            "{} from context {} ({context}) of {field}",
            keys_of(&projects),
            quoted(&current.name)
        );
        let then = match global {
            Some(global) => format!(
                "{} then use(s) the global context {} ({}) and its options and default value.",
                keys_of(&projects),
                quoted(&global.name),
                global.id
            ),
            None if empties => "The context is left without projects, so Jira applies it to \
                                every project."
                .to_string(),
            None => format!(
                "{} is/are left without a context of this field.",
                keys_of(&projects)
            ),
        };
        Ok(FieldWrite::new(
            "POST",
            self.context_path(field, context, "/project/remove")?,
            Some(json!({ "projectIds": ids })),
            format!("remove {named}"),
            format!("Removed {named}"),
        )
        .confirmed()
        .note(then))
    }

    /// The context an option change is made in, its options, and the projects
    /// that pick from it.
    async fn options_of(
        &self,
        field: &str,
        context: Option<&str>,
    ) -> Result<(String, Vec<JiraFieldOption>, ContextReach)> {
        custom_field_number(field)?;
        let context = match context {
            Some(context) => context.to_string(),
            None => self.sole_field_context(field).await?,
        };
        let (found, contexts) = self.context_of(field, &context).await?;
        let options = self.get_field_options(field, Some(&context)).await?;
        let named = if found.global {
            format!("the global context {} ({context})", quoted(&found.name))
        } else {
            format!("context {} ({context})", quoted(&found.name))
        };
        let reach = self.context_reach(field, &named, &found, &contexts).await?;
        Ok((context, options, reach))
    }

    async fn plan_options_add(
        &self,
        field: &str,
        context: Option<&str>,
        values: &[String],
        parent: Option<&str>,
        disabled: bool,
    ) -> Result<FieldWrite> {
        if values.is_empty() {
            bail!("No option value was given, so nothing was changed");
        }
        if values.len() > MAX_NEW_OPTIONS {
            bail!("Jira takes at most {MAX_NEW_OPTIONS} options at once");
        }
        for value in values {
            require_text("option value", value)?;
        }
        let (context, options, reach) = self.options_of(field, context).await?;
        if let Some(parent) = parent {
            let found = options.iter().find(|o| o.id == parent).ok_or_else(|| {
                anyhow!("Context {context} of {field} has no option {parent} to add under")
            })?;
            if found.parent_id.is_some() {
                bail!("Option {parent} is itself a child, so it cannot have children");
            }
        }
        let new: Vec<Value> = values
            .iter()
            .map(|value| {
                let mut option = Map::new();
                option.insert("value".into(), value.clone().into());
                if let Some(parent) = parent {
                    option.insert("optionId".into(), parent.into());
                }
                if disabled {
                    option.insert("disabled".into(), true.into());
                }
                option.into()
            })
            .collect();
        let list = values.iter().map(|v| quoted(v)).collect::<Vec<_>>();
        let named = format!(
            "option(s) {} to context {context} of {field}",
            list.join(", ")
        );
        let mut write = FieldWrite::new(
            "POST",
            self.context_path(field, &context, "/option")?,
            Some(json!({ "options": new })),
            format!("add the {named}"),
            format!("Added the {named}"),
        )
        .creating(
            format!("The options may have been added to context {context} of {field}"),
            format!(
                "with `jira field options --field-id {field} --context-id {context}` (MCP: \
                 `jira_field_options`)"
            ),
        )
        .note(reach.note);
        // New choices show in every project that picks from the context.
        write.confirm = reach.any;
        Ok(write)
    }

    /// The option `option` among `options` of `context`.
    fn option_in<'a>(
        options: &'a [JiraFieldOption],
        option: &str,
        field: &str,
        context: &str,
    ) -> Result<&'a JiraFieldOption> {
        require_number("option ID", option)?;
        options.iter().find(|o| o.id == option).ok_or_else(|| {
            anyhow!("Context {context} of {field} has no option {option}, so nothing was changed")
        })
    }

    async fn plan_option_update(
        &self,
        field: &str,
        context: Option<&str>,
        option: &str,
        value: Option<&str>,
        disabled: Option<bool>,
    ) -> Result<FieldWrite> {
        if value.is_none() && disabled.is_none() {
            bail!("Nothing to update: give a new value, or disable or enable the option");
        }
        if let Some(value) = value {
            require_text("option value", value)?;
        }
        let number = custom_field_number(field)?;
        let (context, options, reach) = self.options_of(field, context).await?;
        let current = Self::option_in(&options, option, field, &context)?;
        let mut new = Map::new();
        new.insert("id".into(), option.into());
        let named = format!(
            "option {} ({option}) in context {context} of {field}",
            quoted(&current.value)
        );
        let mut notes = vec![reach.note];
        if let Some(value) = value {
            new.insert("value".into(), value.into());
            notes.push(format!(
                "value: {} becomes {}, also on the issues that have it",
                quoted(&current.value),
                quoted(value)
            ));
            notes.push(
                self.counted_issues(&format!("cf[{number}] = {option}"), "that have it")
                    .await,
            );
        }
        match disabled {
            Some(true) => {
                new.insert("disabled".into(), true.into());
                notes.push("It is disabled: issues keep it, but it is not offered.".to_string());
            }
            Some(false) => {
                new.insert("disabled".into(), false.into());
                notes.push("It is enabled: it is offered again.".to_string());
            }
            None => {}
        }
        let mut write = FieldWrite::new(
            "PUT",
            self.context_path(field, &context, "/option")?,
            Some(json!({ "options": [Value::Object(new)] })),
            format!("update {named}"),
            format!("Updated {named}"),
        )
        .confirmed();
        write.notes = notes;
        Ok(write)
    }

    async fn plan_option_delete(
        &self,
        field: &str,
        context: Option<&str>,
        option: &str,
    ) -> Result<FieldWrite> {
        let number = custom_field_number(field)?;
        let (context, options, reach) = self.options_of(field, context).await?;
        let current = Self::option_in(&options, option, field, &context)?;
        let children: Vec<&str> = options
            .iter()
            .filter(|o| o.parent_id.as_deref() == Some(option))
            .map(|o| o.id.as_str())
            .collect();
        if !children.is_empty() {
            bail!(
                "Option {option} has child options ({}), which Jira needs deleted first, so \
                 nothing was changed",
                children.join(", ")
            );
        }
        let named = format!(
            "option {} ({option}) of context {context} of {field}",
            quoted(&current.value)
        );
        let count = self
            .counted_issues(&format!("cf[{number}] = {option}"), "that have it")
            .await;
        Ok(FieldWrite::new(
            "DELETE",
            self.context_path(field, &context, &format!("/option/{option}"))?,
            None,
            format!("delete {named}"),
            format!("Deleted {named}"),
        )
        .confirmed()
        .note(reach.note)
        .note("Jira clears it from every issue that has it, and this cannot be undone.")
        .note(count)
        .note("Disabling it (`jira field option update --disable`) keeps those values."))
    }
}

/// The values of `items`, each once, in order.
fn unique(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(item.clone()))
        .collect()
}

/// An ID Jira sends as a string or a number, as a string.
pub(crate) fn id_text(id: &Value) -> Option<String> {
    match id {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Fails when a `results` list of an answer reports a change that was not
/// made: the field scheme writes answer with success when only some were.
fn check_results(answer: &Value) -> Result<()> {
    let Some(results) = answer.get("results").and_then(Value::as_array) else {
        return Ok(());
    };
    let failed: Vec<String> = results
        .iter()
        .filter(|r| r.get("success").and_then(Value::as_bool) != Some(true))
        .map(|r| {
            let of: Vec<String> = ["fieldId", "projectId", "schemeId"]
                .iter()
                .filter_map(|key| {
                    let id = r.get(*key).and_then(id_text)?;
                    Some(format!("{} {id}", key.trim_end_matches("Id")))
                })
                .collect();
            let why = match r.get("error") {
                Some(Value::String(why)) => why.clone(),
                Some(other) => other.to_string(),
                None => "no reason given".to_string(),
            };
            format!("{}: {why}", of.join(", "))
        })
        .collect();
    if failed.is_empty() {
        return Ok(());
    }
    bail!(
        "Jira made {} of {} changes and refused the rest: {}",
        results.len() - failed.len(),
        results.len(),
        failed.join("; ")
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};

    use super::*;
    use crate::test_support::field_site::{last_body, site, writes};

    const FIELD: &str = "customfield_1";

    fn client(server: &wiremock::MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
    }

    fn text(value: &str) -> String {
        value.to_string()
    }

    fn texts(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| text(v)).collect()
    }

    async fn plan(server: &wiremock::MockServer, change: FieldChange) -> Result<FieldWrite> {
        client(server).plan_field_change(&change).await
    }

    async fn refusal(server: &wiremock::MockServer, change: FieldChange) -> String {
        let error = format!("{:#}", plan(server, change).await.unwrap_err());
        assert!(writes(server).await.is_empty(), "{error}");
        error
    }

    fn create(name: &str, field_type: &str, searcher: Option<&str>) -> FieldChange {
        FieldChange::CreateField {
            name: text(name),
            field_type: text(field_type),
            description: None,
            searcher: searcher.map(text),
        }
    }

    fn context_create(projects: &[&str], all_projects: bool) -> FieldChange {
        FieldChange::CreateContext {
            field: text(FIELD),
            name: text("New context"),
            description: Some(text("why")),
            projects: texts(projects),
            all_projects,
            issue_types: Vec::new(),
        }
    }

    fn add_projects(context: &str, projects: &[&str]) -> FieldChange {
        FieldChange::AddContextProjects {
            field: text(FIELD),
            context: text(context),
            projects: texts(projects),
        }
    }

    fn remove_projects(context: &str, projects: &[&str]) -> FieldChange {
        FieldChange::RemoveContextProjects {
            field: text(FIELD),
            context: text(context),
            projects: texts(projects),
        }
    }

    fn add_options(values: &[&str], parent: Option<&str>) -> FieldChange {
        FieldChange::AddOptions {
            field: text(FIELD),
            context: Some(text("200")),
            values: texts(values),
            parent: parent.map(text),
            disabled: false,
        }
    }

    fn update_option(value: Option<&str>, disabled: Option<bool>) -> FieldChange {
        FieldChange::UpdateOption {
            field: text(FIELD),
            context: Some(text("100")),
            option: text("1"),
            value: value.map(text),
            disabled,
        }
    }

    fn delete_option(context: &str, option: &str) -> FieldChange {
        FieldChange::DeleteOption {
            field: text(FIELD),
            context: Some(text(context)),
            option: text(option),
        }
    }

    #[test]
    fn field_types_and_searchers_are_named_short_or_full() {
        let (key, short) = field_type_key("Select").unwrap();
        assert_eq!(key, format!("{PLUGIN_PREFIX}select"));
        assert_eq!(short, Some("select"));
        assert_eq!(field_type_key(&key).unwrap().1, Some("select"));
        assert_eq!(
            field_type_key("ari:app:type").unwrap(),
            (text("ari:app:type"), None)
        );
        assert!(field_type_key("dropdown").is_err());
        assert_eq!(searcher_key("none").unwrap(), None);
        assert_eq!(
            searcher_key("daterange").unwrap(),
            Some(format!("{PLUGIN_PREFIX}daterange"))
        );
        assert_eq!(searcher_key("a:b").unwrap(), Some(text("a:b")));
        assert!(searcher_key(" ").is_err());
        assert_eq!(custom_field_number("customfield_10001").unwrap(), "10001");
        for bad in ["summary", "customfield_", "customfield_1/x", "10001"] {
            assert!(custom_field_number(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn create_gives_the_types_searcher_and_notes_a_field_of_the_same_name() {
        let server = site().await;
        let write = plan(&server, create("gate", "select", None)).await.unwrap();
        assert_eq!(write.method, "POST");
        assert_eq!(write.path, "/rest/api/3/field");
        // A second field of a name is asked about before it is made.
        assert!(write.confirm);
        let unique = plan(&server, create("Unique", "select", None))
            .await
            .unwrap();
        assert!(!unique.confirm);
        assert_eq!(
            write.body.unwrap(),
            json!({
                "name": "gate",
                "type": format!("{PLUGIN_PREFIX}select"),
                "searcherKey": format!("{PLUGIN_PREFIX}multiselectsearcher"),
            })
        );
        // "Gate keeper" is another name.
        assert!(
            write.notes[0].contains("(customfield_1)"),
            "{:?}",
            write.notes
        );
        assert!(write
            .notes
            .iter()
            .any(|n| n.contains("jira field option add")));
    }

    #[tokio::test]
    async fn create_without_a_searcher_says_so() {
        let server = site().await;
        for change in [
            create("App", "ari:app:type", None),
            create("App", "textfield", Some("none")),
        ] {
            let write = plan(&server, change).await;
            // Nothing matches "App", which the site answers with no fields.
            let write = write.unwrap();
            assert!(write.body.unwrap().get("searcherKey").is_none());
            assert!(write.notes[0].contains("cannot be searched"));
        }
        assert!(refusal(&server, create(" ", "select", None))
            .await
            .contains("blank"));
    }

    #[tokio::test]
    async fn create_sends_and_returns_the_id_and_says_when_it_may_have_happened() {
        let server = site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": "customfield_7"})))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let client = client(&server);
        let write = client
            .plan_field_change(&create("New", "float", None))
            .await
            .unwrap();
        let written = client.send_field_write(&write).await.unwrap();
        assert_eq!(written.id.as_deref(), Some("customfield_7"));
        let error = format!("{:#}", client.send_field_write(&write).await.unwrap_err());
        assert!(error.contains("may have been created"), "{error}");
    }

    #[tokio::test]
    async fn update_shows_old_and_new_and_is_confirmed() {
        let server = site().await;
        let change = FieldChange::UpdateField {
            field: text(FIELD),
            name: Some(text("Gate 2")),
            description: Some(String::new()),
            searcher: Some(text("textsearcher")),
        };
        let write = plan(&server, change).await.unwrap();
        assert!(write.confirm);
        assert_eq!(write.method, "PUT");
        assert_eq!(write.path, "/rest/api/3/field/customfield_1");
        assert_eq!(write.notes[0], r#"name: "Gate" becomes "Gate 2""#);
        assert_eq!(write.notes[1], r#"description: "old words" becomes """#);
        assert!(write.notes[3].contains("Jira counts 2"));

        let nothing = FieldChange::UpdateField {
            field: text(FIELD),
            name: None,
            description: None,
            searcher: None,
        };
        assert!(refusal(&server, nothing)
            .await
            .contains("Nothing to update"));
        let none = FieldChange::UpdateField {
            field: text(FIELD),
            name: None,
            description: None,
            searcher: Some(text("none")),
        };
        assert!(refusal(&server, none).await.contains("cannot be removed"));
    }

    #[tokio::test]
    async fn trash_counts_what_uses_the_field_and_restore_needs_it_in_the_trash() {
        let server = site().await;
        let write = plan(&server, FieldChange::TrashField { field: text(FIELD) })
            .await
            .unwrap();
        assert!(write.confirm);
        assert_eq!(write.path, "/rest/api/3/field/customfield_1/trash");
        assert!(
            write.notes[0].starts_with("Jira counts 2 project(s), 2 context(s) and 1 screen(s)"),
            "{:?}",
            write.notes
        );

        let gone = FieldChange::TrashField {
            field: text("customfield_5"),
        };
        assert!(refusal(&server, gone)
            .await
            .contains("no company-managed custom field customfield_5"));

        let restore = |field: &str| FieldChange::RestoreField { field: text(field) };
        let write = plan(&server, restore("customfield_8")).await.unwrap();
        assert!(!write.confirm);
        assert_eq!(write.path, "/rest/api/3/field/customfield_8/restore");
        assert!(write.action.contains("\"Gone\""));
        assert!(refusal(&server, restore(FIELD))
            .await
            .contains("nothing to restore"));
    }

    #[tokio::test]
    async fn a_trash_is_a_post_with_an_empty_body() {
        let server = site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/field/customfield_1/trash"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let client = client(&server);
        let write = client
            .plan_field_change(&FieldChange::TrashField { field: text(FIELD) })
            .await
            .unwrap();
        assert_eq!(
            client.send_field_write(&write).await.unwrap(),
            FieldWritten::default()
        );
        assert_eq!(last_body(&server).await, json!({}));
    }

    #[tokio::test]
    async fn a_context_for_projects_on_the_global_one_is_confirmed() {
        let server = site().await;
        let write = plan(&server, context_create(&["NEW"], false))
            .await
            .unwrap();
        assert!(write.confirm);
        assert_eq!(
            write.body.unwrap(),
            json!({"name": "New context", "description": "why", "projectIds": ["10003"]})
        );
        assert!(write.notes[0].contains("NEW stop(s) using the global context \"Everyone\" (100)"));
        assert!(write.notes[0].contains("no options"));
        assert!(write.notes[1].contains("Jira counts 5 issue(s)"));

        let mut typed = context_create(&["NEW"], false);
        if let FieldChange::CreateContext { issue_types, .. } = &mut typed {
            issue_types.push(text("3"));
        }
        let write = plan(&server, typed).await.unwrap();
        assert_eq!(write.body.unwrap()["issueTypeIds"], json!(["3"]));
        assert!(write.notes[2].contains("named issue types only"));

        // For all projects, those of the field with no context of their own
        // leave the global one for it.
        let write = plan(&server, context_create(&[], true)).await.unwrap();
        assert!(write.confirm);
        assert!(write.body.unwrap().get("projectIds").is_none());
        assert_eq!(
            write.notes[0],
            "This reaches every project that has the field and no context of its own, through \
             the new context \"New context\": OWN, OTHER. OWN use(s) it only for the issue types \
             their own context leaves out."
        );
        assert!(write.notes[1].starts_with("Those projects pick from it instead"));
    }

    #[tokio::test]
    async fn a_context_needs_projects_or_all_of_them_and_no_team_managed_one() {
        let server = site().await;
        for change in [context_create(&[], false), context_create(&["NEW"], true)] {
            assert!(refusal(&server, change).await.contains("but not both"));
        }
        assert!(refusal(&server, context_create(&["TEAM"], false))
            .await
            .contains("team-managed"));
        assert!(refusal(&server, context_create(&["NOPE"], false))
            .await
            .contains("Failed to read project NOPE"));
        let mut typed = context_create(&[], true);
        if let FieldChange::CreateContext { issue_types, .. } = &mut typed {
            issue_types.push(text("Bug"));
        }
        assert!(refusal(&server, typed).await.contains("issue type ID"));
    }

    #[tokio::test]
    async fn a_context_update_shows_what_it_replaces() {
        let server = site().await;
        let change = FieldChange::UpdateContext {
            field: text(FIELD),
            context: text("200"),
            name: Some(text("Theirs")),
            description: Some(text("yours")),
        };
        let write = plan(&server, change).await.unwrap();
        assert!(write.confirm);
        assert_eq!(write.path, "/rest/api/3/field/customfield_1/context/200");
        assert_eq!(
            write.notes,
            [
                r#"name: "Ours" becomes "Theirs""#,
                r#"description: "mine" becomes "yours""#
            ]
        );
        let nothing = FieldChange::UpdateContext {
            field: text(FIELD),
            context: text("200"),
            name: None,
            description: None,
        };
        assert!(refusal(&server, nothing)
            .await
            .contains("Nothing to update"));
    }

    #[tokio::test]
    async fn a_context_delete_names_its_projects_and_counts_its_options_issues() {
        let server = site().await;
        let delete = |context: &str| FieldChange::DeleteContext {
            field: text(FIELD),
            context: text(context),
        };
        let write = plan(&server, delete("200")).await.unwrap();
        assert!(write.confirm);
        assert_eq!(write.method, "DELETE");
        assert_eq!(write.body, None);
        assert!(write.notes[0].contains("(OWN) go back to the global context"));
        assert!(write.notes[1].contains("2 option(s)"));
        assert!(write.notes[2].contains("Jira counts 5"));
        assert!(refusal(&server, delete("100"))
            .await
            .contains("global context"));
        assert!(refusal(&server, delete("999"))
            .await
            .contains("no context 999"));
        assert!(refusal(&server, delete("x")).await.contains("context ID"));
    }

    #[tokio::test]
    async fn projects_move_into_a_context_that_is_not_global() {
        let server = site().await;
        let write = plan(&server, add_projects("200", &["OWN", "NEW", "10003"]))
            .await
            .unwrap();
        // OWN is there already, and NEW is named twice.
        assert_eq!(write.body, Some(json!({"projectIds": ["10003"]})));
        assert!(write.confirm);
        assert!(
            write.notes[0].contains("and its 2 option(s)"),
            "{:?}",
            write.notes
        );
        assert!(refusal(&server, add_projects("100", &["NEW"]))
            .await
            .contains("does not limit to"));
        assert!(refusal(&server, add_projects("200", &["OWN"]))
            .await
            .contains("already in context 200"));
        assert!(refusal(&server, add_projects("200", &[]))
            .await
            .contains("No project was named"));
    }

    #[tokio::test]
    async fn removing_every_project_of_a_context_is_refused_beside_a_global_one() {
        let server = site().await;
        assert!(refusal(&server, remove_projects("200", &["OWN"]))
            .await
            .contains("delete the context instead"));
        assert!(refusal(&server, remove_projects("200", &["NEW"]))
            .await
            .contains("is not for NEW"));
    }

    #[tokio::test]
    async fn removing_projects_from_a_context_without_a_global_one() {
        let server = site().await;
        let context = "/rest/api/3/field/customfield_1/context";
        for (at, values) in [
            (context.to_string(), json!([{"id": "200", "name": "Ours"}])),
            (
                format!("{context}/projectmapping"),
                json!([
                    {"contextId": "200", "projectId": "10001"},
                    {"contextId": "200", "projectId": "10003"},
                ]),
            ),
        ] {
            Mock::given(method("GET"))
                .and(path(at))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"values": values})))
                .with_priority(1)
                .mount(&server)
                .await;
        }
        let some = plan(&server, remove_projects("200", &["NEW"]))
            .await
            .unwrap();
        assert!(some.confirm);
        assert_eq!(some.body, Some(json!({"projectIds": ["10003"]})));
        assert!(some.notes[0].contains("NEW is/are left without a context"));
        let all = plan(&server, remove_projects("200", &["OWN", "NEW"]))
            .await
            .unwrap();
        assert!(all.notes[0].contains("every project"), "{:?}", all.notes);
    }

    #[tokio::test]
    async fn options_are_added_in_order_and_under_a_parent() {
        let server = site().await;
        let write = plan(&server, add_options(&["Pear", "Fig"], Some("3")))
            .await
            .unwrap();
        assert!(write.confirm);
        assert_eq!(
            write.notes,
            ["This reaches the project(s) of context \"Ours\" (200) for issue type(s) 3: OWN."]
        );
        assert_eq!(
            write.body,
            Some(json!({"options": [
                {"value": "Pear", "optionId": "3"},
                {"value": "Fig", "optionId": "3"},
            ]}))
        );
        assert!(refusal(&server, add_options(&["x"], Some("4")))
            .await
            .contains("itself a child"));
        assert!(refusal(&server, add_options(&["x"], Some("9")))
            .await
            .contains("no option 9"));
        assert!(refusal(&server, add_options(&[], None))
            .await
            .contains("No option value"));
        assert!(refusal(&server, add_options(&[""], None))
            .await
            .contains("blank"));
        let many: Vec<String> = (0..=MAX_NEW_OPTIONS).map(|n| n.to_string()).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(refusal(&server, add_options(&many, None))
            .await
            .contains("at most"));
        // With no context named, a field with two is ambiguous.
        let unnamed = FieldChange::AddOptions {
            field: text(FIELD),
            context: None,
            values: texts(&["x"]),
            parent: None,
            disabled: true,
        };
        assert!(refusal(&server, unnamed).await.contains("2 contexts"));
    }

    #[tokio::test]
    async fn options_sent_come_back_with_their_ids() {
        let server = site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/field/customfield_1/context/200/option"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"options": [{"id": "9", "value": "Fig", "disabled": false}]}),
            ))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/field/customfield_1/context/200/option"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>"))
            .mount(&server)
            .await;
        let client = client(&server);
        let write = client
            .plan_field_change(&add_options(&["Fig"], None))
            .await
            .unwrap();
        let written = client.send_field_write(&write).await.unwrap();
        assert_eq!(
            written.options,
            [CreatedOption {
                id: text("9"),
                value: text("Fig")
            }]
        );
        let error = format!("{:#}", client.send_field_write(&write).await.unwrap_err());
        assert!(error.contains("may have been added"), "{error}");
    }

    #[tokio::test]
    async fn an_option_update_says_what_issues_see() {
        let server = site().await;
        let write = plan(&server, update_option(Some("Yea"), Some(true)))
            .await
            .unwrap();
        assert!(write.confirm);
        assert_eq!(
            write.body,
            Some(json!({"options": [{"id": "1", "value": "Yea", "disabled": true}]}))
        );
        assert!(write.notes[0].contains("OWN, OTHER."), "{:?}", write.notes);
        assert!(write.notes[1].starts_with(r#"value: "Yes" becomes "Yea""#));
        assert!(write.notes[2].contains("Jira counts 5"));
        assert!(write.notes[3].contains("disabled"));
        let enable = plan(&server, update_option(None, Some(false)))
            .await
            .unwrap();
        assert!(enable.notes[0].contains("OWN, OTHER."));
        assert_eq!(enable.notes[1..], ["It is enabled: it is offered again."]);
        assert!(refusal(&server, update_option(None, None))
            .await
            .contains("Nothing to update"));
    }

    #[tokio::test]
    async fn an_option_delete_counts_its_issues_and_refuses_a_parent() {
        let server = site().await;
        let write = plan(&server, delete_option("100", "2")).await.unwrap();
        assert!(write.confirm);
        assert_eq!(
            write.path,
            "/rest/api/3/field/customfield_1/context/100/option/2"
        );
        assert!(write.notes[0].contains("OWN, OTHER."), "{:?}", write.notes);
        assert!(write.notes[2].contains("Jira counts 5 issue(s)"));
        assert!(refusal(&server, delete_option("200", "3"))
            .await
            .contains("child options (4)"));
        assert!(refusal(&server, delete_option("100", "3"))
            .await
            .contains("no option 3"));
    }

    #[tokio::test]
    async fn a_count_that_fails_is_said_not_hidden() {
        let server = site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/approximate-count"))
            .respond_with(ResponseTemplate::new(400))
            .with_priority(1)
            .mount(&server)
            .await;
        let write = plan(&server, delete_option("100", "2")).await.unwrap();
        assert!(
            write.notes[2].starts_with("The issues that have it could not be counted"),
            "{:?}",
            write.notes
        );
    }

    #[test]
    fn a_partly_refused_answer_is_an_error() {
        assert!(check_results(&json!({})).is_ok());
        assert!(check_results(&json!({"results": [{"success": true}]})).is_ok());
        let error = check_results(&json!({"results": [
            {"fieldId": "customfield_1", "schemeId": 7, "success": true},
            {"projectId": 3, "schemeId": 7, "success": false, "error": "No project"},
            {"fieldId": "x", "success": false, "error": {"code": "NOPE"}},
            {"schemeId": 7},
        ]}))
        .unwrap_err()
        .to_string();
        assert!(error.starts_with("Jira made 1 of 4 changes"), "{error}");
        assert!(error.contains("project 3, scheme 7: No project"), "{error}");
        assert!(error.contains(r#"field x: {"code":"NOPE"}"#), "{error}");
        assert!(error.contains("scheme 7: no reason given"), "{error}");
    }

    #[tokio::test]
    async fn contexts_are_listed_with_project_keys() {
        let server = site().await;
        let contexts = client(&server)
            .list_jira_field_contexts(FIELD)
            .await
            .unwrap();
        assert_eq!(contexts.len(), 2);
        assert!(contexts[0].global && contexts[0].projects.is_empty());
        assert_eq!(contexts[1].projects, ["OWN"]);
        assert_eq!(contexts[1].issue_types, ["3"]);
        assert!(client(&server)
            .list_jira_field_contexts("summary")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn a_personal_access_token_is_refused_before_anything_is_sent() {
        let server = site().await;
        let auth = crate::atlassian::auth::AtlassianAuth::Bearer {
            token: "pat".into(),
        };
        let client = AtlassianClient::with_auth(&server.uri(), &auth).unwrap();
        let change = FieldChange::TrashField { field: text(FIELD) };
        let error = client.plan_field_change(&change).await.unwrap_err();
        assert!(error.to_string().contains("Server/Data Center"), "{error}");
        assert!(client.list_jira_field_contexts(FIELD).await.is_err());
        assert!(client.list_jira_field_schemes(None).await.is_err());
        assert!(client.get_jira_field_scheme("1", None).await.is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// Answers `at` with the page of `values` in place of what the site says.
    async fn answer_instead(server: &wiremock::MockServer, at: &str, values: Value) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"values": values})))
            .with_priority(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_project_removed_from_a_context_goes_back_to_the_global_one() {
        let server = site().await;
        answer_instead(
            &server,
            "/rest/api/3/field/customfield_1/context/projectmapping",
            json!([
                {"contextId": "100", "isGlobalContext": true},
                {"contextId": "200", "projectId": "10001"},
                {"contextId": "200", "projectId": "10003"},
            ]),
        )
        .await;
        let write = plan(&server, remove_projects("200", &["NEW"]))
            .await
            .unwrap();
        assert!(
            write.notes[0].starts_with("NEW then use(s) the global context \"Everyone\" (100)"),
            "{:?}",
            write.notes
        );
    }

    #[tokio::test]
    async fn deleting_an_empty_context_says_it_holds_nothing() {
        let server = site().await;
        let context = "/rest/api/3/field/customfield_1/context";
        answer_instead(&server, context, json!([{"id": "200", "name": "Ours"}])).await;
        answer_instead(&server, &format!("{context}/projectmapping"), json!([])).await;
        answer_instead(&server, &format!("{context}/200/option"), json!([])).await;
        let write = plan(
            &server,
            FieldChange::DeleteContext {
                field: text(FIELD),
                context: text("200"),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            write.notes,
            [
                "Its projects (none) are left without a context.",
                "It has no options. Its default value, if it has one, is deleted with it and \
                 cannot be brought back."
            ]
        );
    }

    #[tokio::test]
    async fn optional_parts_are_sent_and_a_locked_field_is_said() {
        let server = site().await;
        let write = plan(
            &server,
            FieldChange::AddOptions {
                field: text(FIELD),
                context: Some(text("200")),
                values: texts(&["Pear"]),
                parent: None,
                disabled: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            write.body,
            Some(json!({"options": [{"value": "Pear", "disabled": true}]}))
        );
        let write = plan(
            &server,
            FieldChange::CreateField {
                name: text("Notes"),
                field_type: text("textarea"),
                description: Some(text("why")),
                searcher: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(write.body.unwrap()["description"], "why");
        answer_instead(
            &server,
            "/rest/api/3/field/search",
            json!([{"id": "customfield_1", "name": "Gate", "isLocked": true}]),
        )
        .await;
        let write = plan(&server, FieldChange::TrashField { field: text(FIELD) })
            .await
            .unwrap();
        assert!(
            write.notes.iter().any(|n| n.contains("locked")),
            "{:?}",
            write.notes
        );
    }

    /// An option added to the global context.
    fn add_to_global() -> FieldChange {
        FieldChange::AddOptions {
            field: text(FIELD),
            context: Some(text("100")),
            values: texts(&["Maybe"]),
            parent: None,
            disabled: false,
        }
    }

    const ASSOCIATED: &str = "/rest/api/3/field/customfield_1/association/project";

    #[tokio::test]
    async fn the_global_context_reaches_the_projects_without_one_of_their_own() {
        let context = "/rest/api/3/field/customfield_1/context";
        let ours = json!([
            {"id": "100", "name": "Everyone", "isGlobalContext": true, "isAnyIssueType": true},
            {"id": "200", "name": "Ours", "isAnyIssueType": true},
        ]);
        for (projects, expected, confirm) in [
            (
                json!([{"projectId": "10001"}, {"projectId": "10002"}]),
                "This reaches every project that has the field and no context of its own, through \
                 the global context \"Everyone\" (100): OTHER.",
                true,
            ),
            (
                json!([{"projectId": "10001"}]),
                "No project picks from the global context \"Everyone\" (100) now: every project \
                 that has the field has a context of its own.",
                false,
            ),
            (
                json!([]),
                "No project picks from the global context \"Everyone\" (100) now: no project has \
                 the field.",
                false,
            ),
        ] {
            let server = site().await;
            answer_instead(&server, context, ours.clone()).await;
            answer_instead(&server, ASSOCIATED, projects).await;
            let write = plan(&server, add_to_global()).await.unwrap();
            assert_eq!(write.notes, [expected]);
            assert_eq!(write.confirm, confirm, "{expected}");
        }
    }

    #[tokio::test]
    async fn a_reach_that_cannot_be_read_is_confirmed_and_said() {
        for any_issue_type in [true, false] {
            let server = site().await;
            answer_instead(
                &server,
                "/rest/api/3/field/customfield_1/context",
                json!([
                    {"id": "100", "name": "Everyone", "isGlobalContext": true,
                     "isAnyIssueType": true},
                    {"id": "200", "name": "Ours", "isAnyIssueType": any_issue_type},
                ]),
            )
            .await;
            Mock::given(method("GET"))
                .and(path(ASSOCIATED))
                .respond_with(ResponseTemplate::new(403))
                .with_priority(1)
                .mount(&server)
                .await;
            let write = plan(&server, add_to_global()).await.unwrap();
            assert!(write.confirm);
            let note = &write.notes[0];
            assert!(note.contains("could not be read"), "{note}");
            assert_eq!(
                note.contains("except those with a context of their own (OWN)"),
                any_issue_type,
                "{note}"
            );
        }
    }

    #[tokio::test]
    async fn a_context_with_no_project_reaches_none() {
        let server = site().await;
        answer_instead(
            &server,
            "/rest/api/3/field/customfield_1/context/projectmapping",
            json!([]),
        )
        .await;
        let write = plan(&server, add_options(&["Pear"], None)).await;
        // Two contexts, so one has to be named.
        assert!(write.is_ok());
        let write = write.unwrap();
        assert!(!write.confirm);
        assert_eq!(
            write.notes,
            ["No project is in context \"Ours\" (200), so none picks from it."]
        );
    }

    #[tokio::test]
    async fn counts_jira_does_not_give_are_said_unknown() {
        let server = site().await;
        answer_instead(
            &server,
            "/rest/api/3/field/search",
            json!([{"id": "customfield_1", "name": "Gate"}]),
        )
        .await;
        let update = FieldChange::UpdateField {
            field: text(FIELD),
            name: Some(text("n")),
            description: None,
            searcher: None,
        };
        let write = plan(&server, update).await.unwrap();
        assert!(
            write.notes[1].contains("(Jira does not say how many)"),
            "{:?}",
            write.notes
        );
        let write = plan(&server, FieldChange::TrashField { field: text(FIELD) })
            .await
            .unwrap();
        assert!(
            write.notes[0].contains("an unknown number of project(s)"),
            "{:?}",
            write.notes
        );
    }

    #[tokio::test]
    async fn a_context_delete_reads_options_only_of_a_field_that_has_them() {
        let server = site().await;
        answer_instead(
            &server,
            "/rest/api/3/field/search",
            json!([{"id": "customfield_1", "name": "Gate", "schema":
                {"custom": "com.atlassian.jira.plugin.system.customfieldtypes:textfield"}}]),
        )
        .await;
        let change = FieldChange::DeleteContext {
            field: text(FIELD),
            context: text("200"),
        };
        let write = plan(&server, change.clone()).await.unwrap();
        assert!(
            write.notes[1].starts_with("Anything set in it, such as a default value"),
            "{:?}",
            write.notes
        );
        let reads = server.received_requests().await.unwrap();
        assert!(reads.iter().all(|r| !r.url.path().ends_with("/option")));

        // Too many options to name in one search are said not to be counted.
        let server = site().await;
        let many: Vec<Value> = (0..=MAX_COUNTED_OPTIONS)
            .map(|n| json!({"id": n.to_string(), "value": n.to_string()}))
            .collect();
        answer_instead(
            &server,
            "/rest/api/3/field/customfield_1/context/200/option",
            json!(many),
        )
        .await;
        let write = plan(&server, change).await.unwrap();
        assert!(
            write.notes[2].contains("were not counted"),
            "{:?}",
            write.notes
        );
        assert!(writes(&server).await.is_empty());
    }
}
