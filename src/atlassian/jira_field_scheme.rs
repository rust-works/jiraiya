//! Jira Cloud field schemes, and associating fields with projects
//! (rust-works/jiraiya#959):
//! - `GET /rest/api/3/config/fieldschemes[/{id}[/fields|/projects]]`
//! - `GET` and `PUT /rest/api/3/config/fieldschemes/projects`
//! - `POST /rest/api/3/config/fieldschemes/{id}/clone`
//! - `PUT /rest/api/3/config/fieldschemes/fields/parameters`
//! - `DELETE /rest/api/3/config/fieldschemes/fields`
//! - `PUT /rest/api/3/field/association`
//!
//! Field schemes replace field configurations, which Jira deprecates, and the
//! endpoints are marked experimental. A project has one field scheme, many
//! projects may share it, and the default scheme is what new projects get. So
//! a change to a scheme, or an association, which adds the field to the
//! scheme of each project named, reaches every project of that scheme. Each
//! plan here names them.
//!
//! A field is hidden from a scheme's projects by removing it from the scheme,
//! which also drops what the scheme said of it (required, description).
//!
//! The plans are sent by `AtlassianClient::send_field_write`.

use std::collections::HashMap;

use anyhow::{anyhow, bail, Context, Result};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::delete_target::capitalised;
use crate::atlassian::jira_field_write::{
    id_text, keys_of, require_number, require_text, CompanyProject, FieldWrite,
};
use crate::atlassian::jira_types::JiraField;

/// Most fields one association request takes.
const MAX_ASSOCIATED_FIELDS: usize = 50;

/// Most projects one association or lookup request takes.
const MAX_PROJECTS: usize = 100;

/// A field scheme.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraFieldScheme {
    /// Scheme ID.
    pub id: String,
    /// Scheme name.
    pub name: String,
    /// Description, when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Whether it is the scheme new projects get.
    pub default: bool,
    /// How many fields it has, when Jira says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field_count: Option<u64>,
}

/// A project that uses a field scheme.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraSchemeProject {
    /// Project ID.
    pub id: String,
    /// Project key.
    pub key: String,
    /// Project name.
    pub name: String,
    /// Whether it is in the trash.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub trashed: bool,
}

/// What a field scheme says of a field for one issue type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraSchemeFieldOverride {
    /// Issue type ID.
    pub issue_type: String,
    /// Whether it is required, when set for the issue type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
    /// Its description, when set for the issue type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// A field of a field scheme.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraSchemeField {
    /// Field ID.
    pub field_id: String,
    /// Field name, when the site's field list has it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Whether it is required.
    pub required: bool,
    /// Its description in this scheme.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The issue types it is limited to; empty for all.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub issue_types: Vec<String>,
    /// The issue types with settings of their own.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub overrides: Vec<JiraSchemeFieldOverride>,
    /// What Jira lets be done with it (`REMOVE`, `CHANGE_REQUIRED`, ...).
    pub allowed: Vec<String>,
}

/// A field scheme with its projects and fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraFieldSchemeDetail {
    /// The scheme.
    #[serde(flatten)]
    pub scheme: JiraFieldScheme,
    /// The projects that use it.
    pub projects: Vec<JiraSchemeProject>,
    /// Its fields.
    pub fields: Vec<JiraSchemeField>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SchemeEntry {
    id: Value,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    is_default: bool,
    #[serde(default)]
    fields_count: Option<u64>,
}

impl From<SchemeEntry> for JiraFieldScheme {
    fn from(entry: SchemeEntry) -> Self {
        Self {
            id: id_text(&entry.id).unwrap_or_default(),
            name: entry.name,
            description: entry.description.filter(|d| !d.is_empty()),
            default: entry.is_default,
            field_count: entry.fields_count,
        }
    }
}

impl JiraFieldScheme {
    /// The scheme as a message names it.
    fn named(&self) -> String {
        format!("field scheme {} {:?}", self.id, self.name)
    }
}

#[derive(Deserialize)]
struct SchemeProjectEntry {
    id: Value,
    #[serde(default)]
    key: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    deleted: bool,
}

#[derive(Deserialize)]
struct ProjectSchemes {
    values: Vec<ProjectSchemeEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectSchemeEntry {
    project_id: Value,
    scheme_id: Value,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Parameters {
    #[serde(default)]
    is_required: Option<bool>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkTypeParameters {
    work_type_id: Value,
    #[serde(default)]
    is_required: Option<bool>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SchemeFieldEntry {
    field_id: String,
    #[serde(default)]
    allowed_operations: Vec<String>,
    #[serde(default)]
    parameters: Option<Parameters>,
    #[serde(default)]
    restricted_to_work_types: Vec<Value>,
    #[serde(default)]
    work_type_parameters: Vec<WorkTypeParameters>,
}

/// A field an association names.
struct ChosenField {
    id: String,
    name: String,
    custom: bool,
}

/// The names of the fields of `catalogue`, by ID.
fn names_of(catalogue: &[JiraField]) -> HashMap<&str, &str> {
    catalogue
        .iter()
        .map(|f| (f.id.as_str(), f.name.as_str()))
        .collect()
}

/// `field` as a message names it.
fn field_named(field: &JiraSchemeField) -> String {
    match &field.name {
        Some(name) => format!("{name:?} ({})", field.field_id),
        None => field.field_id.clone(),
    }
}

/// The keys of `projects`, marking those in the trash.
fn user_keys<'a>(projects: impl IntoIterator<Item = &'a JiraSchemeProject>) -> String {
    projects
        .into_iter()
        .map(|p| {
            if p.trashed {
                format!("{} (in the trash)", p.key)
            } else {
                p.key.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The line saying which projects a change to `scheme` reaches.
fn reached(scheme: &JiraFieldScheme, users: &[JiraSchemeProject]) -> String {
    let default = if scheme.default {
        " (the default, which new projects get)"
    } else {
        ""
    };
    if users.is_empty() {
        format!("No project uses {}{default}.", scheme.named())
    } else {
        format!(
            "This changes {}{default}, used by {} project(s): {}.",
            scheme.named(),
            users.len(),
            user_keys(users)
        )
    }
}

/// A numeric ID as the number a request body takes.
fn as_number(what: &str, id: &str) -> Result<u64> {
    id.parse()
        .map_err(|_| anyhow!("Invalid {what} {id:?}: it is a number"))
}

/// The IDs of `projects` as numbers.
fn project_numbers(projects: &[CompanyProject]) -> Result<Vec<u64>> {
    projects
        .iter()
        .map(|p| as_number("project ID", &p.id))
        .collect()
}

impl AtlassianClient {
    /// The field schemes of the site, or the one `project` uses.
    ///
    /// # Errors
    ///
    /// When they cannot be read.
    pub async fn list_jira_field_schemes(
        &self,
        project: Option<&str>,
    ) -> Result<Vec<JiraFieldScheme>> {
        self.require_cloud_field_admin()?;
        if let Some(project) = project {
            let projects = self.company_projects(&[project.to_string()]).await?;
            let mut schemes = Vec::new();
            for id in self.schemes_of(&projects).await?.values() {
                schemes.push(self.read_field_scheme(id).await?);
            }
            return Ok(schemes);
        }
        let entries: Vec<SchemeEntry> = self
            .offset_pages(&self.jira_api_url("config/fieldschemes"), "field schemes")
            .await?;
        Ok(entries.into_iter().map(Into::into).collect())
    }

    /// A field scheme with its projects and fields, or only the field `field`.
    ///
    /// # Errors
    ///
    /// When the scheme or its parts cannot be read, or it has no field
    /// `field`.
    pub async fn get_jira_field_scheme(
        &self,
        scheme: &str,
        field: Option<&str>,
    ) -> Result<JiraFieldSchemeDetail> {
        self.require_cloud_field_admin()?;
        let found = self.read_field_scheme(scheme).await?;
        let projects = self.scheme_users(&found.id).await?;
        let catalogue = self.get_fields().await?;
        let mut fields = self.scheme_fields(&found.id, &catalogue).await?;
        if let Some(wanted) = field {
            fields.retain(|f| f.field_id == wanted);
            if fields.is_empty() {
                bail!("Field scheme {scheme} has no field {wanted}");
            }
        }
        Ok(JiraFieldSchemeDetail {
            scheme: found,
            projects,
            fields,
        })
    }

    /// `/rest/api/3/config/fieldschemes/{scheme}`, followed by `rest`.
    fn scheme_url(&self, scheme: &str, rest: &str) -> Result<String> {
        require_number("field scheme ID", scheme)?;
        Ok(self.jira_api_url(&format!("config/fieldschemes/{scheme}{rest}")))
    }

    async fn read_field_scheme(&self, scheme: &str) -> Result<JiraFieldScheme> {
        let url = self.scheme_url(scheme, "")?;
        let entry: SchemeEntry = Self::parse_json(
            Self::ensure_success(self.get_json(&url).await?)
                .await
                .with_context(|| format!("Failed to read field scheme {scheme}"))?,
            "Failed to parse field scheme response",
        )
        .await?;
        Ok(entry.into())
    }

    async fn scheme_users(&self, scheme: &str) -> Result<Vec<JiraSchemeProject>> {
        let url = self.scheme_url(scheme, "/projects")?;
        let entries: Vec<SchemeProjectEntry> =
            self.offset_pages(&url, "field scheme projects").await?;
        Ok(entries
            .into_iter()
            .map(|p| JiraSchemeProject {
                id: id_text(&p.id).unwrap_or_default(),
                key: p.key,
                name: p.name,
                trashed: p.deleted,
            })
            .collect())
    }

    async fn scheme_fields(
        &self,
        scheme: &str,
        catalogue: &[JiraField],
    ) -> Result<Vec<JiraSchemeField>> {
        let url = self.scheme_url(scheme, "/fields")?;
        let entries: Vec<SchemeFieldEntry> = self.offset_pages(&url, "field scheme fields").await?;
        let names = names_of(catalogue);
        Ok(entries
            .into_iter()
            .map(|f| {
                let parameters = f.parameters.unwrap_or_default();
                JiraSchemeField {
                    name: names.get(f.field_id.as_str()).map(ToString::to_string),
                    field_id: f.field_id,
                    required: parameters.is_required.unwrap_or_default(),
                    description: parameters.description.filter(|d| !d.is_empty()),
                    issue_types: f
                        .restricted_to_work_types
                        .iter()
                        .filter_map(id_text)
                        .collect(),
                    overrides: f
                        .work_type_parameters
                        .into_iter()
                        .map(|o| JiraSchemeFieldOverride {
                            issue_type: id_text(&o.work_type_id).unwrap_or_default(),
                            required: o.is_required,
                            description: o.description,
                        })
                        .collect(),
                    allowed: f.allowed_operations,
                }
            })
            .collect())
    }

    /// The field scheme of each of `projects`, by project ID. Fails unless
    /// Jira says it for every one.
    async fn schemes_of(&self, projects: &[CompanyProject]) -> Result<HashMap<String, String>> {
        let mut schemes = HashMap::new();
        for chunk in projects.chunks(MAX_PROJECTS) {
            let query: Vec<String> = chunk
                .iter()
                .map(|p| format!("projectId={}", p.id))
                .collect();
            let url = format!(
                "{}?{}&maxResults={MAX_PROJECTS}",
                self.jira_api_url("config/fieldschemes/projects"),
                query.join("&")
            );
            let response = self.get_json(&url).await?;
            let missing = response.status() == StatusCode::NOT_FOUND;
            let response = Self::ensure_success(response).await.map_err(|error| {
                if missing {
                    error.context(
                        "Jira does not serve field schemes on this site, so which projects a \
                         change would reach cannot be told, and nothing was changed",
                    )
                } else {
                    error
                }
            })?;
            let page: ProjectSchemes =
                Self::parse_json(response, "Failed to parse project field schemes response")
                    .await?;
            schemes.extend(page.values.into_iter().filter_map(|entry| {
                Some((id_text(&entry.project_id)?, id_text(&entry.scheme_id)?))
            }));
        }
        if let Some(project) = projects.iter().find(|p| !schemes.contains_key(&p.id)) {
            bail!(
                "Jira did not say which field scheme project {} uses, so nothing was changed",
                project.key
            );
        }
        Ok(schemes)
    }

    pub(crate) async fn plan_association(
        &self,
        fields: &[String],
        projects: &[String],
    ) -> Result<FieldWrite> {
        if fields.is_empty() {
            bail!("No field was named, so nothing was changed");
        }
        if fields.len() > MAX_ASSOCIATED_FIELDS || projects.len() > MAX_PROJECTS {
            bail!(
                "Jira associates at most {MAX_ASSOCIATED_FIELDS} fields with at most \
                 {MAX_PROJECTS} projects at once"
            );
        }
        let catalogue = self.get_fields().await?;
        let mut chosen: Vec<ChosenField> = Vec::new();
        for id in fields {
            if chosen.iter().any(|f| &f.id == id) {
                continue;
            }
            // The field list leaves out a custom field no project has, which
            // is the one most likely to be associated.
            let chosen_field = if id.starts_with("customfield_") {
                ChosenField {
                    id: id.clone(),
                    name: self.custom_field_name(id).await?,
                    custom: true,
                }
            } else {
                let field = catalogue.iter().find(|f| &f.id == id).ok_or_else(|| {
                    anyhow!("There is no field {id} that you can see, so nothing was changed")
                })?;
                ChosenField {
                    id: field.id.clone(),
                    name: field.name.clone(),
                    custom: field.custom,
                }
            };
            chosen.push(chosen_field);
        }
        let projects = self.company_projects(projects).await?;
        let schemes = self.schemes_of(&projects).await?;
        let mut seen: Vec<&String> = Vec::new();
        let mut notes = vec![
            "Jira adds a field to the field scheme of each project, for every issue type, so \
             every project on that scheme gets it."
                .to_string(),
        ];
        for project in &projects {
            let Some(id) = schemes.get(&project.id) else {
                continue;
            };
            if seen.contains(&id) {
                continue;
            }
            seen.push(id);
            let scheme = self.read_field_scheme(id).await?;
            let users = self.scheme_users(id).await?;
            let others: Vec<&JiraSchemeProject> = users
                .iter()
                .filter(|u| projects.iter().all(|p| p.id != u.id))
                .collect();
            let asked: Vec<CompanyProject> = projects
                .iter()
                .filter(|p| schemes.get(&p.id) == Some(id))
                .cloned()
                .collect();
            let default = if scheme.default {
                " (the default, which new projects get)"
            } else {
                ""
            };
            notes.push(if others.is_empty() {
                format!(
                    "{}: {}{default}, which no other project uses.",
                    keys_of(&asked),
                    scheme.named()
                )
            } else {
                format!(
                    "{}: {}{default}, which {} OTHER project(s) also use, and they get the \
                     field(s) too: {}.",
                    keys_of(&asked),
                    scheme.named(),
                    others.len(),
                    user_keys(others.iter().copied())
                )
            });
            let (limited, whole): (Vec<JiraSchemeField>, Vec<JiraSchemeField>) = self
                .scheme_fields(id, &catalogue)
                .await?
                .into_iter()
                .filter(|f| chosen.iter().any(|c| c.id == f.field_id))
                .partition(|f| !f.issue_types.is_empty());
            if !whole.is_empty() {
                notes.push(format!(
                    "{} already has {}.",
                    capitalised(&scheme.named()),
                    whole.iter().map(field_named).collect::<Vec<_>>().join(", ")
                ));
            }
            // An association is for every issue type, so it lifts a limit.
            notes.extend(limited.iter().map(|f| {
                format!(
                    "{} has {} limited to issue type(s) {}: this makes it all issue types, for \
                     every project of the scheme.",
                    capitalised(&scheme.named()),
                    field_named(f),
                    f.issue_types.join(", ")
                )
            }));
        }
        for field in chosen.iter().filter(|f| f.custom) {
            let contexts = self.read_contexts(&field.id).await?;
            if contexts.iter().any(|c| c.global) {
                continue;
            }
            let uncovered: Vec<CompanyProject> = projects
                .iter()
                .filter(|p| contexts.iter().all(|c| !c.project_ids.contains(&p.id)))
                .cloned()
                .collect();
            if !uncovered.is_empty() {
                notes.push(format!(
                    "No context of {} covers {}, so the field has no options there until one \
                     does (`jira field context add-project`).",
                    field.id,
                    keys_of(&uncovered)
                ));
            }
        }
        let contexts: Vec<Value> = project_numbers(&projects)?
            .into_iter()
            .map(|id| json!({"type": "PROJECT_ID", "identifier": id}))
            .collect();
        let body_fields: Vec<Value> = chosen
            .iter()
            .map(|f| json!({"type": "FIELD_ID", "identifier": f.id}))
            .collect();
        let listed: Vec<String> = chosen
            .iter()
            .map(|f| format!("{:?} ({})", f.name, f.id))
            .collect();
        let named = format!("{} with {}", listed.join(", "), keys_of(&projects));
        let mut write = FieldWrite::new(
            "PUT",
            self.path_of(&self.jira_api_url("field/association")),
            Some(json!({"associationContexts": contexts, "fields": body_fields})),
            format!("associate {named}"),
            format!("Associated {named}"),
        )
        .confirmed();
        write.notes = notes;
        Ok(write)
    }

    pub(crate) async fn plan_scheme_clone(
        &self,
        scheme: &str,
        name: &str,
        description: Option<&str>,
    ) -> Result<FieldWrite> {
        require_text("scheme name", name)?;
        let source = self.read_field_scheme(scheme).await?;
        let mut body = Map::new();
        body.insert("name".into(), name.into());
        if let Some(description) = description {
            body.insert("description".into(), description.into());
        }
        let named = format!("{} as {name:?}", source.named());
        Ok(FieldWrite::new(
            "POST",
            self.path_of(&self.scheme_url(scheme, "/clone")?),
            Some(body.into()),
            format!("clone {named}"),
            format!("Cloned {named}"),
        )
        .creating(
            format!("The field scheme {name:?} may have been created"),
            "with `jira field scheme list` (MCP: `jira_field_scheme_list`)".to_string(),
        )
        .note(
            "No project uses the copy until it is assigned: `jira field scheme assign` (MCP: \
             `jira_field_scheme_assign`).",
        ))
    }

    pub(crate) async fn plan_scheme_assign(
        &self,
        scheme: &str,
        projects: &[String],
    ) -> Result<FieldWrite> {
        if projects.len() > MAX_PROJECTS {
            bail!("Name at most {MAX_PROJECTS} projects at once");
        }
        let target = self.read_field_scheme(scheme).await?;
        let mut projects = self.company_projects(projects).await?;
        let current = self.schemes_of(&projects).await?;
        projects.retain(|p| current.get(&p.id) != Some(&target.id));
        if projects.is_empty() {
            bail!(
                "Every project named already uses {}, so nothing was changed",
                target.named()
            );
        }
        let catalogue = self.get_fields().await?;
        let after = self.scheme_fields(&target.id, &catalogue).await?;
        let mut notes = Vec::new();
        let mut seen: Vec<&String> = Vec::new();
        for project in &projects {
            let Some(id) = current.get(&project.id) else {
                continue;
            };
            if seen.contains(&id) {
                continue;
            }
            seen.push(id);
            let source = self.read_field_scheme(id).await?;
            let before = self.scheme_fields(id, &catalogue).await?;
            let moving: Vec<CompanyProject> = projects
                .iter()
                .filter(|p| current.get(&p.id) == Some(id))
                .cloned()
                .collect();
            notes.push(format!(
                "{} move(s) from {} to {}.",
                keys_of(&moving),
                source.named(),
                target.named()
            ));
            notes.extend(scheme_differences(&before, &after));
        }
        let users = self.scheme_users(&target.id).await?;
        if !users.is_empty() {
            notes.push(format!(
                "{} already has {} project(s), which are not changed: {}.",
                capitalised(&target.named()),
                users.len(),
                user_keys(&users)
            ));
        }
        let mut body = Map::new();
        body.insert(
            target.id.clone(),
            json!({ "projectIds": project_numbers(&projects)? }),
        );
        let named = format!("{} to {}", keys_of(&projects), target.named());
        let mut write = FieldWrite::new(
            "PUT",
            self.path_of(&self.jira_api_url("config/fieldschemes/projects")),
            Some(body.into()),
            format!("assign {named}"),
            format!("Assigned {named}"),
        )
        .confirmed();
        write.notes = notes;
        Ok(write)
    }

    /// The field `field` of `scheme`, refused when it is not there.
    fn scheme_field<'a>(
        fields: &'a [JiraSchemeField],
        scheme: &JiraFieldScheme,
        field: &str,
    ) -> Result<&'a JiraSchemeField> {
        fields.iter().find(|f| f.field_id == field).ok_or_else(|| {
            anyhow!(
                "{} has no field {field}, so nothing was changed; `jira field associate` (MCP: \
                 `jira_field_associate`) adds it to a project's scheme",
                scheme.named()
            )
        })
    }

    /// Fails unless Jira lists `operation` for `field`.
    fn allow(field: &JiraSchemeField, operation: &str, what: &str) -> Result<()> {
        if field.allowed.iter().any(|a| a == operation) {
            return Ok(());
        }
        bail!(
            "Jira does not let {} be {what}, so nothing was changed",
            field_named(field)
        )
    }

    pub(crate) async fn plan_scheme_set(
        &self,
        scheme: &str,
        field: &str,
        required: Option<bool>,
        description: Option<&str>,
    ) -> Result<FieldWrite> {
        if required.is_none() && description.is_none() {
            bail!("Nothing to set: say whether the field is required, or give a description");
        }
        let found = self.read_field_scheme(scheme).await?;
        let catalogue = self.get_fields().await?;
        let fields = self.scheme_fields(&found.id, &catalogue).await?;
        let current = Self::scheme_field(&fields, &found, field)?;
        let yes_no = |b: bool| if b { "yes" } else { "no" };
        let mut parameters = Map::new();
        let mut notes = Vec::new();
        if let Some(required) = required {
            Self::allow(current, "CHANGE_REQUIRED", "made required or optional")?;
            parameters.insert("isRequired".into(), required.into());
            notes.push(format!(
                "required: {} becomes {}",
                yes_no(current.required),
                yes_no(required)
            ));
        }
        if let Some(description) = description {
            Self::allow(current, "CHANGE_DESCRIPTION", "given a description")?;
            parameters.insert("description".into(), description.into());
            notes.push(format!(
                "description: {:?} becomes {description:?}",
                current.description.as_deref().unwrap_or_default()
            ));
        }
        if !current.overrides.is_empty() {
            let types: Vec<&str> = current
                .overrides
                .iter()
                .map(|o| o.issue_type.as_str())
                .collect();
            notes.push(format!(
                "Issue type(s) {} have their own settings of this field, which stay as they are.",
                types.join(", ")
            ));
        }
        notes.push(reached(&found, &self.scheme_users(&found.id).await?));
        let mut body = Map::new();
        body.insert(
            field.to_string(),
            json!([{
                "schemeIds": [as_number("field scheme ID", &found.id)?],
                "parameters": parameters,
            }]),
        );
        let named = format!("{} in {}", field_named(current), found.named());
        let mut write = FieldWrite::new(
            "PUT",
            self.path_of(&self.jira_api_url("config/fieldschemes/fields/parameters")),
            Some(body.into()),
            format!("change {named}"),
            format!("Changed {named}"),
        )
        .confirmed();
        write.notes = notes;
        Ok(write)
    }

    pub(crate) async fn plan_scheme_remove(
        &self,
        scheme: &str,
        fields: &[String],
    ) -> Result<FieldWrite> {
        if fields.is_empty() {
            bail!("No field was named, so nothing was changed");
        }
        let found = self.read_field_scheme(scheme).await?;
        let catalogue = self.get_fields().await?;
        let present = self.scheme_fields(&found.id, &catalogue).await?;
        let number = as_number("field scheme ID", &found.id)?;
        let mut body = Map::new();
        let mut listed = Vec::new();
        for field in fields {
            let current = Self::scheme_field(&present, &found, field)?;
            Self::allow(current, "REMOVE", "removed from a scheme")?;
            if body
                .insert(field.clone(), json!({ "schemeIds": [number] }))
                .is_none()
            {
                listed.push(field_named(current));
            }
        }
        let named = format!("{} from {}", listed.join(", "), found.named());
        let users = self.scheme_users(&found.id).await?;
        Ok(FieldWrite::new(
            "DELETE",
            self.path_of(&self.jira_api_url("config/fieldschemes/fields")),
            Some(body.into()),
            format!("remove {named}"),
            format!("Removed {named}"),
        )
        .confirmed()
        .note(
            "The scheme's projects no longer have the field on their issues, and what the scheme \
             said of it (required, description) is dropped.",
        )
        .note(reached(&found, &users)))
    }
}

/// How the fields a project gets change from the scheme holding `before` to
/// the one holding `after`, a line per kind of change.
fn scheme_differences(before: &[JiraSchemeField], after: &[JiraSchemeField]) -> Vec<String> {
    let other = |fields: &'_ [JiraSchemeField], id: &str| -> Option<JiraSchemeField> {
        fields.iter().find(|f| f.field_id == id).cloned()
    };
    let lost: Vec<String> = before
        .iter()
        .filter(|f| other(after, &f.field_id).is_none())
        .map(field_named)
        .collect();
    let gained: Vec<String> = after
        .iter()
        .filter(|f| other(before, &f.field_id).is_none())
        .map(field_named)
        .collect();
    let mut required = Vec::new();
    let mut optional = Vec::new();
    let mut otherwise = Vec::new();
    for new in after {
        let Some(old) = other(before, &new.field_id) else {
            continue;
        };
        match (old.required, new.required) {
            (false, true) => required.push(field_named(new)),
            (true, false) => optional.push(field_named(new)),
            _ => {}
        }
        if old.description != new.description
            || old.issue_types != new.issue_types
            || old.overrides != new.overrides
        {
            otherwise.push(field_named(new));
        }
    }
    [
        ("They no longer have", lost),
        ("They gain", gained),
        ("Newly required for them", required),
        ("No longer required for them", optional),
        (
            "Description or per-issue-type settings differ for",
            otherwise,
        ),
    ]
    .into_iter()
    .filter(|(_, fields)| !fields.is_empty())
    .map(|(what, fields)| format!("{what}: {}.", fields.join(", ")))
    .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};

    use super::*;
    use crate::atlassian::jira_field_write::FieldChange;
    use crate::test_support::field_site::{last_body, site, writes};

    fn client(server: &wiremock::MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
    }

    fn texts(values: &[&str]) -> Vec<String> {
        values.iter().map(ToString::to_string).collect()
    }

    async fn plan(server: &wiremock::MockServer, change: FieldChange) -> Result<FieldWrite> {
        client(server).plan_field_change(&change).await
    }

    async fn refusal(server: &wiremock::MockServer, change: FieldChange) -> String {
        let error = format!("{:#}", plan(server, change).await.unwrap_err());
        assert!(writes(server).await.is_empty(), "{error}");
        error
    }

    fn associate(fields: &[&str], projects: &[&str]) -> FieldChange {
        FieldChange::Associate {
            fields: texts(fields),
            projects: texts(projects),
        }
    }

    fn assign(scheme: &str, projects: &[&str]) -> FieldChange {
        FieldChange::AssignScheme {
            scheme: scheme.to_string(),
            projects: texts(projects),
        }
    }

    fn set(field: &str, required: Option<bool>, description: Option<&str>) -> FieldChange {
        FieldChange::SetSchemeField {
            scheme: "7".to_string(),
            field: field.to_string(),
            required,
            description: description.map(ToString::to_string),
        }
    }

    fn remove(fields: &[&str]) -> FieldChange {
        FieldChange::RemoveSchemeFields {
            scheme: "7".to_string(),
            fields: texts(fields),
        }
    }

    #[tokio::test]
    async fn schemes_are_listed_and_one_shown() {
        let server = site().await;
        let client = client(&server);
        let all = client.list_jira_field_schemes(None).await.unwrap();
        assert_eq!(all.len(), 2);
        assert!(all[0].default);
        assert_eq!(all[1].id, "7");
        let of_new = client.list_jira_field_schemes(Some("NEW")).await.unwrap();
        assert_eq!(of_new[0].id, "1");

        let shown = client.get_jira_field_scheme("7", None).await.unwrap();
        assert_eq!(shown.projects.len(), 2);
        assert_eq!(shown.fields[0].name.as_deref(), Some("Team size"));
        assert_eq!(shown.fields[0].issue_types, ["3"]);
        assert_eq!(shown.fields[0].overrides[0].required, Some(true));
        let one = client
            .get_jira_field_scheme("7", Some("summary"))
            .await
            .unwrap();
        assert_eq!(one.fields.len(), 1);
        assert!(client
            .get_jira_field_scheme("7", Some("customfield_9"))
            .await
            .is_err());
        assert!(client.get_jira_field_scheme("x", None).await.is_err());
        let error = client.get_jira_field_scheme("99", None).await.unwrap_err();
        assert!(format!("{error:#}").contains("Failed to read field scheme 99"));
    }

    #[tokio::test]
    async fn an_association_names_every_other_project_it_reaches() {
        let server = site().await;
        let write = plan(
            &server,
            associate(&["customfield_1", "summary"], &["OWN", "NEW"]),
        )
        .await
        .unwrap();
        assert!(write.confirm);
        assert_eq!(write.method, "PUT");
        assert_eq!(write.path, "/rest/api/3/field/association");
        assert_eq!(
            write.body,
            Some(json!({
                "associationContexts": [
                    {"type": "PROJECT_ID", "identifier": 10001},
                    {"type": "PROJECT_ID", "identifier": 10003},
                ],
                "fields": [
                    {"type": "FIELD_ID", "identifier": "customfield_1"},
                    {"type": "FIELD_ID", "identifier": "summary"},
                ],
            }))
        );
        let notes = write.notes.join("\n");
        assert!(
            notes.contains("OWN: field scheme 7 \"Ours\", which 1 OTHER project(s)"),
            "{notes}"
        );
        assert!(notes.contains("field(s) too: OTHER."), "{notes}");
        assert!(
            notes.contains("NEW: field scheme 1 \"Default\" (the default"),
            "{notes}"
        );
        assert!(notes.contains("OLD (in the trash)"), "{notes}");
        assert!(
            notes.contains("Field scheme 7 \"Ours\" already has \"Summary\" (summary)."),
            "{notes}"
        );
        // Its global context covers both.
        assert!(!notes.contains("No context of"), "{notes}");
    }

    #[tokio::test]
    async fn an_association_says_when_no_context_covers_a_project() {
        let server = site().await;
        let context = "/rest/api/3/field/customfield_1/context";
        Mock::given(method("GET"))
            .and(path(context))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"values": [{"id": "200", "name": "Ours"}]})),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        let write = plan(&server, associate(&["customfield_1"], &["OWN", "OTHER"]))
            .await
            .unwrap();
        let notes = write.notes.join("\n");
        assert!(
            notes.contains("OWN, OTHER: field scheme 7 \"Ours\", which no other project uses."),
            "{notes}"
        );
        assert!(
            notes.contains("No context of customfield_1 covers OTHER"),
            "{notes}"
        );
    }

    #[tokio::test]
    async fn an_association_refuses_what_it_cannot_tell() {
        let server = site().await;
        assert!(refusal(&server, associate(&[], &["OWN"]))
            .await
            .contains("No field was named"));
        assert!(refusal(&server, associate(&["nope"], &["OWN"]))
            .await
            .contains("no field nope"));
        assert!(refusal(&server, associate(&["customfield_5"], &["OWN"]))
            .await
            .contains("no company-managed custom field customfield_5"));
        assert!(refusal(&server, associate(&["summary"], &["TEAM"]))
            .await
            .contains("team-managed"));
        let many: Vec<String> = (0..51).map(|n| format!("customfield_{n}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(refusal(&server, associate(&many, &["OWN"]))
            .await
            .contains("at most 50"));
    }

    #[tokio::test]
    async fn without_field_schemes_the_reach_cannot_be_told() {
        let server = site().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/config/fieldschemes/projects"))
            .respond_with(ResponseTemplate::new(404))
            .with_priority(1)
            .mount(&server)
            .await;
        let error = refusal(&server, associate(&["summary"], &["OWN"])).await;
        assert!(error.contains("does not serve field schemes"), "{error}");
    }

    #[tokio::test]
    async fn a_project_jira_gives_no_scheme_for_stops_the_change() {
        let server = site().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/config/fieldschemes/projects"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"values": []})))
            .with_priority(1)
            .mount(&server)
            .await;
        let error = refusal(&server, associate(&["summary"], &["OWN"])).await;
        assert!(error.contains("did not say which field scheme"), "{error}");
    }

    #[tokio::test]
    async fn an_assignment_lists_what_the_projects_lose_and_gain() {
        let server = site().await;
        let write = plan(&server, assign("7", &["NEW", "OWN"])).await.unwrap();
        assert!(write.confirm);
        // OWN is on it already.
        assert_eq!(write.body, Some(json!({"7": {"projectIds": [10003]}})));
        assert_eq!(write.path, "/rest/api/3/config/fieldschemes/projects");
        let notes = write.notes.join("\n");
        assert!(
            notes.contains("NEW move(s) from field scheme 1 \"Default\" to field scheme 7"),
            "{notes}"
        );
        assert!(
            notes.contains("They no longer have: \"Region\" (customfield_3)."),
            "{notes}"
        );
        assert!(
            notes.contains("They gain: \"Team size\" (customfield_2)."),
            "{notes}"
        );
        assert!(
            notes.contains("Newly required for them: \"Summary\" (summary)."),
            "{notes}"
        );
        assert!(notes.contains("are not changed: OWN, OTHER."), "{notes}");
        assert!(refusal(&server, assign("7", &["OWN"]))
            .await
            .contains("already uses"));
    }

    #[test]
    fn differences_between_schemes() {
        let field = |id: &str, required, description: Option<&str>| JiraSchemeField {
            field_id: id.to_string(),
            name: None,
            required,
            description: description.map(ToString::to_string),
            issue_types: Vec::new(),
            overrides: Vec::new(),
            allowed: Vec::new(),
        };
        let before = [field("a", true, None), field("b", false, Some("x"))];
        let after = [field("a", false, None), field("b", false, None)];
        assert_eq!(
            scheme_differences(&before, &after),
            [
                "No longer required for them: a.",
                "Description or per-issue-type settings differ for: b."
            ]
        );
        assert!(scheme_differences(&before, &before).is_empty());
    }

    #[tokio::test]
    async fn setting_a_field_names_the_projects_and_the_overrides() {
        let server = site().await;
        let write = plan(&server, set("customfield_2", Some(true), Some("")))
            .await
            .unwrap();
        assert!(write.confirm);
        assert_eq!(
            write.body,
            Some(json!({"customfield_2": [
                {"schemeIds": [7], "parameters": {"isRequired": true, "description": ""}},
            ]}))
        );
        assert_eq!(write.notes[0], "required: no becomes yes");
        assert_eq!(write.notes[1], r#"description: "how many" becomes """#);
        assert!(write.notes[2].starts_with("Issue type(s) 3"));
        assert!(write.notes[3].contains("2 project(s): OWN, OTHER."));

        assert!(refusal(&server, set("summary", Some(false), None))
            .await
            .contains("does not let \"Summary\" (summary) be made required or optional"));
        assert!(refusal(&server, set("customfield_3", Some(true), None))
            .await
            .contains("has no field customfield_3"));
        assert!(refusal(&server, set("customfield_2", None, None))
            .await
            .contains("Nothing to set"));
    }

    #[tokio::test]
    async fn removing_a_field_is_a_delete_with_a_body() {
        let server = site().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/config/fieldschemes/fields"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": [
                {"fieldId": "customfield_2", "schemeId": 7, "success": true},
            ]})))
            .mount(&server)
            .await;
        let client = client(&server);
        let write = client
            .plan_field_change(&remove(&["customfield_2", "customfield_2"]))
            .await
            .unwrap();
        assert!(write.confirm);
        assert!(write
            .action
            .starts_with("remove \"Team size\" (customfield_2) from"));
        assert!(write.notes[0].contains("dropped"));
        assert!(write.notes[1].contains("OWN, OTHER"));
        client.send_field_write(&write).await.unwrap();
        assert_eq!(
            last_body(&server).await,
            json!({"customfield_2": {"schemeIds": [7]}})
        );
        assert!(refusal_without_writes_check(&server, remove(&["summary"]))
            .await
            .contains("removed from a scheme"));
        assert!(refusal_without_writes_check(&server, remove(&[]))
            .await
            .contains("No field was named"));
    }

    async fn refusal_without_writes_check(
        server: &wiremock::MockServer,
        change: FieldChange,
    ) -> String {
        format!("{:#}", plan(server, change).await.unwrap_err())
    }

    #[tokio::test]
    async fn a_clone_is_a_create() {
        let server = site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/config/fieldschemes/7/clone"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 12})))
            .mount(&server)
            .await;
        let client = client(&server);
        let write = client
            .plan_field_change(&FieldChange::CloneScheme {
                scheme: "7".to_string(),
                name: "Copy".to_string(),
                description: Some("why".to_string()),
            })
            .await
            .unwrap();
        assert!(!write.confirm);
        assert_eq!(
            write.body,
            Some(json!({"name": "Copy", "description": "why"}))
        );
        let written = client.send_field_write(&write).await.unwrap();
        assert_eq!(written.id.as_deref(), Some("12"));
    }

    #[tokio::test]
    async fn a_field_and_a_scheme_named_twice_are_read_once() {
        let server = site().await;
        let write = plan(
            &server,
            associate(&["summary", "summary"], &["OWN", "OTHER"]),
        )
        .await
        .unwrap();
        assert_eq!(write.body.unwrap()["fields"].as_array().unwrap().len(), 1);
        let reads = server.received_requests().await.unwrap();
        let of_scheme = reads
            .iter()
            .filter(|r| r.url.path() == "/rest/api/3/config/fieldschemes/7")
            .count();
        assert_eq!(of_scheme, 1);
    }

    #[tokio::test]
    async fn a_change_to_the_default_or_an_unused_scheme_says_so() {
        for (users, expected) in [
            (
                json!([]),
                "No project uses field scheme 1 \"Default\" (the default, which new projects get).",
            ),
            (
                json!([{"id": "10003", "key": "NEW", "name": "New"}]),
                "This changes field scheme 1 \"Default\" (the default, which new projects get), \
                 used by 1 project(s): NEW.",
            ),
        ] {
            let server = site().await;
            for (at, values) in [
                ("projects", users),
                (
                    "fields",
                    json!([{"fieldId": "customfield_3", "allowedOperations": ["REMOVE"]}]),
                ),
            ] {
                Mock::given(method("GET"))
                    .and(path(format!("/rest/api/3/config/fieldschemes/1/{at}")))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .set_body_json(json!({"isLast": true, "values": values})),
                    )
                    .with_priority(1)
                    .mount(&server)
                    .await;
            }
            let write = plan(
                &server,
                FieldChange::RemoveSchemeFields {
                    scheme: "1".to_string(),
                    fields: texts(&["customfield_3"]),
                },
            )
            .await
            .unwrap();
            assert!(
                write.notes.iter().any(|n| n == expected),
                "{:?}",
                write.notes
            );
        }
    }

    #[tokio::test]
    async fn too_many_projects_are_refused_before_anything_is_read() {
        let server = site().await;
        let many: Vec<String> = (0..=MAX_PROJECTS).map(|n| format!("P{n}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(refusal(&server, assign("7", &many))
            .await
            .starts_with("Name at most"));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_association_says_it_lifts_a_limit_to_issue_types() {
        let server = site().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/config/fieldschemes/7/fields"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "isLast": true,
                "values": [{"fieldId": "summary", "restrictedToWorkTypes": ["3", 5]}],
            })))
            .with_priority(1)
            .mount(&server)
            .await;
        let write = plan(&server, associate(&["summary"], &["OWN"]))
            .await
            .unwrap();
        assert!(write.confirm);
        assert!(
            write.notes.iter().any(|n| n
                == "Field scheme 7 \"Ours\" has \"Summary\" (summary) limited to issue type(s) \
                    3, 5: this makes it all issue types, for every project of the scheme."),
            "{:?}",
            write.notes
        );
        assert!(!write.notes.iter().any(|n| n.contains("already has")));
    }
}
