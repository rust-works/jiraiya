//! Reading and writing Jira Cloud screen schemes and issue type screen schemes
//! (rust-works/jiraiya#958):
//! - `GET` and `POST /rest/api/3/screenscheme`, `PUT` and `DELETE
//!   /screenscheme/{screenSchemeId}`
//! - `GET` and `POST /rest/api/3/issuetypescreenscheme`, `PUT` and `DELETE
//!   /issuetypescreenscheme/{id}`
//! - `GET /issuetypescreenscheme/mapping`, `PUT …/{id}/mapping`, `PUT
//!   …/{id}/mapping/default`, `POST …/{id}/mapping/remove`
//! - `PUT /rest/api/3/issuetypescreenscheme/project`
//!
//! The writes are the scheme half of `ScreenChange`; see
//! [`super::jira_screen_write`].
//!
//! These APIs serve company-managed projects only. Server and Data Center are
//! not supported.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_scheme::{
    id_queries, needs_administer_jira, numeric_id, JiraSchemeRef, ScreenSchemeItemWire,
    ScreenSchemeWire, ScreenTypesWire, TEAM_MANAGED,
};
use crate::atlassian::jira_screen_reach::DEFAULT_ID;
use crate::atlassian::jira_screen_write::{
    named_body, renaming, required_name, ScreenChange, ScreenSlot, ScreenWrite,
};
use crate::atlassian::jira_types::string_or_number;
use crate::atlassian::request_url::query_value;

/// The issue type ID that stands for every type not mapped.
const DEFAULT_MAPPING: &str = "default";

/// A screen scheme.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraScreenScheme {
    /// Its numeric ID.
    pub id: u64,
    /// Its name.
    pub name: String,
    /// Its description, when not empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The screen of every operation that has none of its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_screen: Option<JiraSchemeRef>,
    /// The screen shown to create an issue, when not the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub create_screen: Option<JiraSchemeRef>,
    /// The screen shown to edit an issue, when not the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edit_screen: Option<JiraSchemeRef>,
    /// The screen shown to view an issue, when not the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view_screen: Option<JiraSchemeRef>,
}

/// The screen schemes of company-managed projects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraScreenSchemeList {
    /// The schemes.
    pub screen_schemes: Vec<JiraScreenScheme>,
    /// How many there are.
    pub total: u32,
}

/// An issue type screen scheme.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraIssueTypeScreenScheme {
    /// Its numeric ID.
    pub id: u64,
    /// Its name.
    pub name: String,
    /// Its description, when not empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// The issue type screen schemes of company-managed projects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraIssueTypeScreenSchemeList {
    /// The schemes.
    pub issue_type_screen_schemes: Vec<JiraIssueTypeScreenScheme>,
    /// How many there are.
    pub total: u32,
}

/// The screen scheme of one issue type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraScreenSchemeMapping {
    /// Issue type ID, or `default` for every type not mapped.
    pub issue_type_id: String,
    /// Issue type name, when the site lists the type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_type: Option<String>,
    /// The screen scheme of its issues.
    pub screen_scheme: JiraSchemeRef,
}

/// One issue type screen scheme, what it maps and who uses it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraIssueTypeScreenSchemeDetail {
    /// The scheme.
    #[serde(flatten)]
    pub scheme: JiraIssueTypeScreenScheme,
    /// The screen scheme of each issue type.
    pub mappings: Vec<JiraScreenSchemeMapping>,
    /// The keys of the company-managed projects that use it.
    pub projects: Vec<String>,
    /// Why `projects` may not be all of them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[derive(Deserialize)]
struct IssueTypeScreenSchemeWire {
    #[serde(default, deserialize_with = "string_or_number")]
    id: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
}

impl IssueTypeScreenSchemeWire {
    fn into_scheme(self) -> Result<JiraIssueTypeScreenScheme> {
        Ok(JiraIssueTypeScreenScheme {
            id: numeric_id("issue type screen scheme", self.id.as_deref())?,
            name: self.name,
            description: self.description.filter(|d| !d.trim().is_empty()),
        })
    }
}

#[derive(Deserialize)]
struct IssueTypeWire {
    id: String,
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct ProjectSchemeWire {
    #[serde(rename = "issueTypeScreenScheme")]
    scheme: IssueTypeScreenSchemeWire,
}

/// `?queryString=…`, or nothing.
fn query_filter(query: Option<&str>) -> String {
    query
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(|q| format!("?queryString={}", query_value(q)))
        .unwrap_or_default()
}

/// The screens a screen scheme names.
fn screen_ids(screens: ScreenTypesWire) -> impl Iterator<Item = u64> {
    [screens.default, screens.create, screens.edit, screens.view]
        .into_iter()
        .flatten()
}

/// `screen scheme 10001 "Bug"`.
fn scheme_named(scheme: &ScreenSchemeWire) -> String {
    format!(
        "screen scheme {} {:?}",
        scheme.id,
        scheme.name.as_deref().unwrap_or_default()
    )
}

/// `issue type screen scheme 10001 "Bug"`.
fn itss_named(scheme: &JiraIssueTypeScreenScheme) -> String {
    format!("issue type screen scheme {} {:?}", scheme.id, scheme.name)
}

/// What is said of the site's default schemes before any change.
fn default_note(id: u64, what: &str) -> Option<String> {
    (id == DEFAULT_ID).then(|| {
        format!(
            "It is the site's default {what}, which company-managed projects use unless given \
             another, including projects made later."
        )
    })
}

/// Refuses an issue type that is not a numeric ID, or is named twice.
fn check_issue_types<'a>(issue_types: impl Iterator<Item = &'a str>) -> Result<()> {
    let mut seen = BTreeSet::new();
    for issue_type in issue_types {
        if issue_type == DEFAULT_MAPPING {
            bail!(
                "`default` is not an issue type here: the default screen scheme is given on its \
                 own."
            );
        }
        if issue_type.is_empty() || !issue_type.bytes().all(|b| b.is_ascii_digit()) {
            bail!(
                "{issue_type:?} is not an issue type ID (a number, as `jira project schemes` \
                 shows them)."
            );
        }
        if !seen.insert(issue_type) {
            bail!("Issue type {issue_type} is given twice.");
        }
    }
    Ok(())
}

/// The wire shape of mappings.
fn mappings_body<'a>(mappings: impl Iterator<Item = (&'a str, u64)>) -> Vec<Value> {
    mappings
        .map(|(issue_type, scheme)| {
            json!({ "issueTypeId": issue_type, "screenSchemeId": scheme.to_string() })
        })
        .collect()
}

impl AtlassianClient {
    /// Lists the screen schemes of company-managed projects, filtered by a
    /// substring of their names.
    pub async fn list_jira_screen_schemes(
        &self,
        query: Option<&str>,
    ) -> Result<JiraScreenSchemeList> {
        self.require_jira_cloud("Listing Jira screen schemes", ServerDcGap::CloudOnly)?;
        let schemes: Vec<ScreenSchemeWire> = self
            .get_whole_listing(&format!("/rest/api/3/screenscheme{}", query_filter(query)))
            .await
            .map_err(needs_administer_jira)?;

        let wanted: BTreeSet<u64> = schemes.iter().flat_map(|s| screen_ids(s.screens)).collect();
        let mut names: HashMap<u64, String> = HashMap::new();
        for query in id_queries("id", &wanted) {
            let found: Vec<crate::atlassian::jira_scheme::SchemeWire> = self
                .get_whole_listing(&format!("/rest/api/3/screens?{query}"))
                .await?;
            for screen in found {
                let screen = screen.into_ref("screen")?;
                if let Some(name) = screen.name {
                    names.insert(screen.id, name);
                }
            }
        }
        let screen = |id: Option<u64>| {
            id.map(|id| JiraSchemeRef {
                id,
                name: names.get(&id).cloned(),
            })
        };
        let screen_schemes: Vec<JiraScreenScheme> = schemes
            .into_iter()
            .map(|s| JiraScreenScheme {
                id: s.id,
                name: s.name.unwrap_or_default(),
                description: s.description.filter(|d| !d.trim().is_empty()),
                default_screen: screen(s.screens.default),
                create_screen: screen(s.screens.create),
                edit_screen: screen(s.screens.edit),
                view_screen: screen(s.screens.view),
            })
            .collect();
        Ok(JiraScreenSchemeList {
            total: screen_schemes.len() as u32,
            screen_schemes,
        })
    }

    /// Lists the issue type screen schemes of company-managed projects,
    /// filtered by a substring of their names.
    pub async fn list_jira_issue_type_screen_schemes(
        &self,
        query: Option<&str>,
    ) -> Result<JiraIssueTypeScreenSchemeList> {
        self.require_jira_cloud(
            "Listing Jira issue type screen schemes",
            ServerDcGap::CloudOnly,
        )?;
        let schemes: Vec<IssueTypeScreenSchemeWire> = self
            .get_whole_listing(&format!(
                "/rest/api/3/issuetypescreenscheme{}",
                query_filter(query)
            ))
            .await
            .map_err(needs_administer_jira)?;
        let schemes = schemes
            .into_iter()
            .map(IssueTypeScreenSchemeWire::into_scheme)
            .collect::<Result<Vec<_>>>()?;
        Ok(JiraIssueTypeScreenSchemeList {
            total: schemes.len() as u32,
            issue_type_screen_schemes: schemes,
        })
    }

    /// Reads issue type screen scheme `id`, with its mappings and the projects
    /// that use it.
    pub async fn get_jira_issue_type_screen_scheme(
        &self,
        id: u64,
    ) -> Result<JiraIssueTypeScreenSchemeDetail> {
        self.require_jira_cloud(
            "Reading a Jira issue type screen scheme",
            ServerDcGap::CloudOnly,
        )?;
        let scheme = self.issue_type_screen_scheme(id).await?;
        let mapped = self.issue_type_mappings(id).await?;
        let names = self.screen_scheme_names(mapped.values().copied()).await;
        let issue_types = self.issue_type_names().await;
        let mappings = mapped
            .into_iter()
            .map(|(issue_type_id, scheme)| JiraScreenSchemeMapping {
                issue_type: issue_types.get(&issue_type_id).cloned(),
                issue_type_id,
                screen_scheme: JiraSchemeRef {
                    id: scheme,
                    name: names.get(&scheme).cloned(),
                },
            })
            .collect();
        let reach = self.issue_type_screen_scheme_reach(id).await;
        let notes = reach
            .unknown
            .iter()
            .map(|why| format!("The projects may not be all of them: could not read {why}"))
            .collect();
        Ok(JiraIssueTypeScreenSchemeDetail {
            scheme,
            mappings,
            projects: reach.project_keys().into_iter().map(String::from).collect(),
            notes,
        })
    }

    async fn screen_scheme(&self, id: u64) -> Result<ScreenSchemeWire> {
        let found: Vec<ScreenSchemeWire> = self
            .get_whole_listing(&format!("/rest/api/3/screenscheme?id={id}"))
            .await
            .map_err(needs_administer_jira)?;
        found.into_iter().find(|s| s.id == id).ok_or_else(|| {
            anyhow!(
                "Screen scheme {id} was not found (those of team-managed projects are not listed)."
            )
        })
    }

    /// The names of the screen schemes `ids`, every one of which must exist.
    async fn require_screen_schemes(
        &self,
        ids: impl Iterator<Item = u64>,
    ) -> Result<BTreeMap<u64, String>> {
        let mut names = BTreeMap::new();
        for id in ids {
            if names.contains_key(&id) {
                continue;
            }
            let scheme = self.screen_scheme(id).await?;
            names.insert(id, scheme.name.unwrap_or_default());
        }
        Ok(names)
    }

    /// The names of those of the screen schemes `ids` that can be read.
    async fn screen_scheme_names(&self, ids: impl Iterator<Item = u64>) -> BTreeMap<u64, String> {
        let mut names = BTreeMap::new();
        for query in id_queries("id", &ids.collect()) {
            let found: Result<Vec<ScreenSchemeWire>> = self
                .get_whole_listing(&format!("/rest/api/3/screenscheme?{query}"))
                .await;
            names.extend(
                found
                    .into_iter()
                    .flatten()
                    .filter_map(|s| Some((s.id, s.name?))),
            );
        }
        names
    }

    /// Issue type ID to name, or nothing where the types cannot be read.
    async fn issue_type_names(&self) -> HashMap<String, String> {
        let types: Result<Vec<IssueTypeWire>> = self.get_scheme_json("/rest/api/3/issuetype").await;
        types
            .into_iter()
            .flatten()
            .map(|t| (t.id, t.name))
            .collect()
    }

    async fn issue_type_screen_scheme(&self, id: u64) -> Result<JiraIssueTypeScreenScheme> {
        let found: Vec<IssueTypeScreenSchemeWire> = self
            .get_whole_listing(&format!("/rest/api/3/issuetypescreenscheme?id={id}"))
            .await
            .map_err(needs_administer_jira)?;
        for scheme in found {
            let scheme = scheme.into_scheme()?;
            if scheme.id == id {
                return Ok(scheme);
            }
        }
        bail!(
            "Issue type screen scheme {id} was not found (those of team-managed projects are not \
             listed)."
        )
    }

    /// Issue type ID (or `default`) to screen scheme ID.
    async fn issue_type_mappings(&self, id: u64) -> Result<BTreeMap<String, u64>> {
        let items: Vec<ScreenSchemeItemWire> = self
            .get_whole_listing(&format!(
                "/rest/api/3/issuetypescreenscheme/mapping?issueTypeScreenSchemeId={id}"
            ))
            .await
            .map_err(needs_administer_jira)?;
        items
            .into_iter()
            .map(|item| {
                let scheme = numeric_id("screen scheme", item.screen_scheme_id.as_deref())?;
                Ok((item.issue_type_id, scheme))
            })
            .collect()
    }

    /// Plans a change to a screen scheme or an issue type screen scheme.
    pub(crate) async fn plan_screen_scheme_change(
        &self,
        change: &ScreenChange,
    ) -> Result<ScreenWrite> {
        self.require_screen_cloud()?;
        match change {
            ScreenChange::CreateScreenScheme {
                name,
                description,
                default,
                create,
                edit,
                view,
            } => {
                let name = required_name("screen scheme", name)?;
                let screens: Vec<(&str, u64)> = [
                    ("default", Some(*default)),
                    ("create", *create),
                    ("edit", *edit),
                    ("view", *view),
                ]
                .into_iter()
                .filter_map(|(slot, id)| Some((slot, id?)))
                .collect();
                let names = self
                    .company_screen_names(&screens.iter().map(|(_, id)| *id).collect())
                    .await?;
                let mut body = named_body(&name, description.as_deref());
                body.insert(
                    "screens".into(),
                    Value::Object(
                        screens
                            .iter()
                            .map(|(slot, id)| ((*slot).to_string(), json!(id)))
                            .collect(),
                    ),
                );
                let mut write = ScreenWrite::new(
                    "POST",
                    "/rest/api/3/screenscheme".to_string(),
                    Some(Value::Object(body)),
                    format!("create screen scheme {name:?}"),
                    format!("Created screen scheme {name:?}"),
                )
                .creating(
                    format!("The screen scheme {name:?} may have been created"),
                    format!("`jira screen-scheme list --query` for {name:?}"),
                );
                for (slot, id) in &screens {
                    write.notes.push(format!(
                        "Its {slot} screen is {id} {:?}.",
                        names.get(id).map_or("", String::as_str)
                    ));
                }
                Ok(write.note("No project uses it until an issue type screen scheme maps it."))
            }
            ScreenChange::UpdateScreenScheme {
                scheme,
                name,
                description,
                default,
                create,
                edit,
                view,
            } => {
                let scheme = self.screen_scheme(*scheme).await?;
                let old = scheme.screens;
                let (mut body, mut changes) = renaming(
                    name.as_deref(),
                    description.as_deref(),
                    scheme.name.as_deref().unwrap_or_default(),
                    scheme.description.as_deref(),
                )?;
                let slots = [
                    ("default", default.map(ScreenSlot::Screen), old.default),
                    ("create", *create, old.create),
                    ("edit", *edit, old.edit),
                    ("view", *view, old.view),
                ];
                let wanted: BTreeSet<u64> = slots
                    .iter()
                    .filter_map(|(_, new, _)| match new {
                        Some(ScreenSlot::Screen(id)) => Some(*id),
                        _ => None,
                    })
                    .collect();
                let names = self.company_screen_names(&wanted).await?;
                let was = |id: Option<u64>| {
                    id.map_or_else(|| "the default".to_string(), |id| format!("screen {id}"))
                };
                let mut screens = serde_json::Map::new();
                for (slot, new, old) in slots {
                    match new {
                        None => {}
                        Some(ScreenSlot::Default) => {
                            changes.push(format!(
                                "Its {slot} screen changes from {} to the default.",
                                was(old)
                            ));
                            screens.insert(slot.to_string(), Value::Null);
                        }
                        Some(ScreenSlot::Screen(id)) => {
                            changes.push(format!(
                                "Its {slot} screen changes from {} to screen {id} {:?}.",
                                was(old),
                                names.get(&id).map_or("", String::as_str)
                            ));
                            screens.insert(slot.to_string(), json!(id.to_string()));
                        }
                    }
                }
                if !screens.is_empty() {
                    body.insert("screens".into(), Value::Object(screens));
                }
                if body.is_empty() {
                    bail!("Give a new name, description or screen.");
                }
                let reach = self.screen_scheme_reach(scheme.id).await;
                let mut write = ScreenWrite::new(
                    "PUT",
                    format!("/rest/api/3/screenscheme/{}", scheme.id),
                    Some(Value::Object(body)),
                    format!("change {}", scheme_named(&scheme)),
                    format!("Changed {}", scheme_named(&scheme)),
                )
                .confirmed();
                write.notes.extend(changes);
                write.notes.extend(default_note(scheme.id, "screen scheme"));
                Ok(write.reaching(&reach))
            }
            ScreenChange::DeleteScreenScheme { scheme } => {
                let scheme = self.screen_scheme(*scheme).await?;
                let reach = self.screen_scheme_reach(scheme.id).await;
                if !reach.issue_type_screen_schemes.is_empty() {
                    bail!(
                        "{} is in use, and Jira does not delete such a scheme. Take it out of \
                         what uses it first.\n{}",
                        scheme_named(&scheme),
                        reach.notes().join("\n")
                    );
                }
                let mut write = ScreenWrite::new(
                    "DELETE",
                    format!("/rest/api/3/screenscheme/{}", scheme.id),
                    None,
                    format!("delete {}", scheme_named(&scheme)),
                    format!("Deleted {}", scheme_named(&scheme)),
                )
                .confirmed()
                .note("It cannot be restored. Its screens are kept.");
                write.notes.extend(default_note(scheme.id, "screen scheme"));
                Ok(write.reaching(&reach))
            }
            ScreenChange::CreateIssueTypeScreenScheme {
                name,
                description,
                default,
                mappings,
            } => {
                let name = required_name("issue type screen scheme", name)?;
                check_issue_types(mappings.iter().map(|(t, _)| t.as_str()))?;
                let names = self
                    .require_screen_schemes(
                        std::iter::once(*default).chain(mappings.iter().map(|(_, s)| *s)),
                    )
                    .await?;
                let all = || {
                    std::iter::once((DEFAULT_MAPPING, *default))
                        .chain(mappings.iter().map(|(t, s)| (t.as_str(), *s)))
                };
                let mut body = named_body(&name, description.as_deref());
                body.insert(
                    "issueTypeMappings".into(),
                    Value::Array(mappings_body(all())),
                );
                let mut write = ScreenWrite::new(
                    "POST",
                    "/rest/api/3/issuetypescreenscheme".to_string(),
                    Some(Value::Object(body)),
                    format!("create issue type screen scheme {name:?}"),
                    format!("Created issue type screen scheme {name:?}"),
                )
                .creating(
                    format!("The issue type screen scheme {name:?} may have been created"),
                    format!("`jira issue-type-screen-scheme list --query` for {name:?}"),
                );
                let issue_types = self.issue_type_names().await;
                for (issue_type, scheme) in all() {
                    write.notes.push(format!(
                        "{} get screen scheme {scheme} {:?}.",
                        types_label(&issue_types, issue_type),
                        names.get(&scheme).map_or("", String::as_str)
                    ));
                }
                Ok(write.note("No project uses it until it is assigned one."))
            }
            ScreenChange::UpdateIssueTypeScreenScheme {
                scheme,
                name,
                description,
            } => {
                let scheme = self.issue_type_screen_scheme(*scheme).await?;
                let (body, changes) = renaming(
                    name.as_deref(),
                    description.as_deref(),
                    &scheme.name,
                    scheme.description.as_deref(),
                )?;
                if body.is_empty() {
                    bail!("Give a new name or description.");
                }
                let reach = self.issue_type_screen_scheme_reach(scheme.id).await;
                let mut write = ScreenWrite::new(
                    "PUT",
                    format!("/rest/api/3/issuetypescreenscheme/{}", scheme.id),
                    Some(Value::Object(body)),
                    format!("change {}", itss_named(&scheme)),
                    format!("Changed {}", itss_named(&scheme)),
                )
                .confirmed();
                write.notes.extend(changes);
                write
                    .notes
                    .extend(default_note(scheme.id, "issue type screen scheme"));
                Ok(write.reaching(&reach))
            }
            ScreenChange::SetDefaultScreenScheme {
                scheme,
                screen_scheme,
            } => {
                let scheme = self.issue_type_screen_scheme(*scheme).await?;
                let names = self
                    .require_screen_schemes(std::iter::once(*screen_scheme))
                    .await?;
                let old = self
                    .issue_type_mappings(scheme.id)
                    .await?
                    .get(DEFAULT_MAPPING)
                    .copied();
                let reach = self.issue_type_screen_scheme_reach(scheme.id).await;
                let mut write = ScreenWrite::new(
                    "PUT",
                    format!(
                        "/rest/api/3/issuetypescreenscheme/{}/mapping/default",
                        scheme.id
                    ),
                    Some(json!({ "screenSchemeId": screen_scheme.to_string() })),
                    format!(
                        "change the default screen scheme of {}",
                        itss_named(&scheme)
                    ),
                    format!(
                        "Changed the default screen scheme of {}",
                        itss_named(&scheme)
                    ),
                )
                .confirmed()
                .note(format!(
                    "Issue types not mapped move from screen scheme {} to {screen_scheme} {:?}.",
                    old.map_or_else(|| "(none)".to_string(), |id| id.to_string()),
                    names.get(screen_scheme).map_or("", String::as_str)
                ));
                write
                    .notes
                    .extend(default_note(scheme.id, "issue type screen scheme"));
                Ok(write.reaching(&reach))
            }
            ScreenChange::MapIssueTypes { scheme, mappings } => {
                if mappings.is_empty() {
                    bail!("Give at least one issue type and its screen scheme.");
                }
                check_issue_types(mappings.iter().map(|(t, _)| t.as_str()))?;
                let scheme = self.issue_type_screen_scheme(*scheme).await?;
                let mapped = self.issue_type_mappings(scheme.id).await?;
                let issue_types = self.issue_type_names().await;
                if let Some((issue_type, _)) = mappings.iter().find(|(t, _)| mapped.contains_key(t))
                {
                    bail!(
                        "{} already have screen scheme {} in {}. Unmap the issue type first, \
                         then map it again.",
                        types_label(&issue_types, issue_type),
                        mapped[issue_type],
                        itss_named(&scheme)
                    );
                }
                let names = self
                    .require_screen_schemes(mappings.iter().map(|(_, s)| *s))
                    .await?;
                let body = mappings_body(mappings.iter().map(|(t, s)| (t.as_str(), *s)));
                let reach = self.issue_type_screen_scheme_reach(scheme.id).await;
                let mut write = ScreenWrite::new(
                    "PUT",
                    format!("/rest/api/3/issuetypescreenscheme/{}/mapping", scheme.id),
                    Some(json!({ "issueTypeMappings": body })),
                    format!("map issue types in {}", itss_named(&scheme)),
                    format!("Mapped issue types in {}", itss_named(&scheme)),
                )
                .confirmed();
                for (issue_type, screen_scheme) in mappings {
                    write.notes.push(format!(
                        "{} move from the default screen scheme to {screen_scheme} {:?}.",
                        types_label(&issue_types, issue_type),
                        names.get(screen_scheme).map_or("", String::as_str)
                    ));
                }
                write
                    .notes
                    .extend(default_note(scheme.id, "issue type screen scheme"));
                Ok(write.reaching(&reach))
            }
            ScreenChange::UnmapIssueTypes {
                scheme,
                issue_types: wanted,
            } => {
                if wanted.is_empty() {
                    bail!("Give at least one issue type.");
                }
                check_issue_types(wanted.iter().map(String::as_str))?;
                let scheme = self.issue_type_screen_scheme(*scheme).await?;
                let mapped = self.issue_type_mappings(scheme.id).await?;
                let issue_types = self.issue_type_names().await;
                if let Some(missing) = wanted.iter().find(|t| !mapped.contains_key(*t)) {
                    bail!(
                        "Issue type {missing} has no screen scheme of its own in {}.",
                        itss_named(&scheme)
                    );
                }
                let reach = self.issue_type_screen_scheme_reach(scheme.id).await;
                let mut write = ScreenWrite::new(
                    "POST",
                    format!(
                        "/rest/api/3/issuetypescreenscheme/{}/mapping/remove",
                        scheme.id
                    ),
                    Some(json!({ "issueTypeIds": wanted })),
                    format!("unmap issue types from {}", itss_named(&scheme)),
                    format!("Unmapped issue types from {}", itss_named(&scheme)),
                )
                .confirmed();
                for issue_type in wanted {
                    write.notes.push(format!(
                        "{} move from screen scheme {} to the default.",
                        types_label(&issue_types, issue_type),
                        mapped[issue_type]
                    ));
                }
                write
                    .notes
                    .extend(default_note(scheme.id, "issue type screen scheme"));
                Ok(write.reaching(&reach))
            }
            ScreenChange::DeleteIssueTypeScreenScheme { scheme } => {
                let scheme = self.issue_type_screen_scheme(*scheme).await?;
                if scheme.id == DEFAULT_ID {
                    bail!("Jira does not delete the default issue type screen scheme.");
                }
                let reach = self.issue_type_screen_scheme_reach(scheme.id).await;
                if !reach.project_keys().is_empty() {
                    bail!(
                        "{} is in use, and Jira does not delete such a scheme. Give its \
                         projects another first.\n{}",
                        itss_named(&scheme),
                        reach.notes().join("\n")
                    );
                }
                let mapped = self.issue_type_mappings(scheme.id).await?;
                let issue_types = self.issue_type_names().await;
                let lost: Vec<String> = mapped
                    .iter()
                    .map(|(t, s)| format!("{} to {s}", types_label(&issue_types, t)))
                    .collect();
                let write = ScreenWrite::new(
                    "DELETE",
                    format!("/rest/api/3/issuetypescreenscheme/{}", scheme.id),
                    None,
                    format!("delete {}", itss_named(&scheme)),
                    format!("Deleted {}", itss_named(&scheme)),
                )
                .confirmed()
                .note(format!(
                    "It cannot be restored; its screen schemes are kept. It maps: {}.",
                    lost.join(", ")
                ));
                Ok(write.reaching(&reach))
            }
            ScreenChange::AssignIssueTypeScreenScheme { scheme, project } => {
                self.plan_scheme_assignment(*scheme, project).await
            }
            other => bail!("Not a scheme change: {other:?}"),
        }
    }

    async fn plan_scheme_assignment(&self, scheme: u64, project: &str) -> Result<ScreenWrite> {
        let project = project.trim();
        if project.is_empty() {
            bail!("Project key or ID must not be empty.");
        }
        let project = self.get_project(project).await?;
        let key = project.key.clone();
        if project.style.as_deref() == Some(TEAM_MANAGED) {
            bail!(
                "{key} is a team-managed project, which sets its screens in the project itself \
                 and takes no issue type screen scheme."
            );
        }
        let scheme = self.issue_type_screen_scheme(scheme).await?;
        let project_id = numeric_id("project", Some(&project.id))?;
        let current: Vec<ProjectSchemeWire> = self
            .get_whole_listing(&format!(
                "/rest/api/3/issuetypescreenscheme/project?projectId={project_id}"
            ))
            .await
            .map_err(needs_administer_jira)?;
        let current = current
            .into_iter()
            .next()
            .map(|c| c.scheme.into_scheme())
            .transpose()?;
        if current.as_ref().is_some_and(|c| c.id == scheme.id) {
            bail!("{key} already uses {}.", itss_named(&scheme));
        }
        let was = current
            .as_ref()
            .map_or_else(|| "a scheme Jira does not report".to_string(), itss_named);
        Ok(ScreenWrite::new(
            "PUT",
            "/rest/api/3/issuetypescreenscheme/project".to_string(),
            Some(json!({
                "issueTypeScreenSchemeId": scheme.id.to_string(),
                "projectId": project.id,
            })),
            format!("assign {} to project {key}", itss_named(&scheme)),
            format!("Assigned {} to project {key}", itss_named(&scheme)),
        )
        .confirmed()
        .note(format!(
            "Project {key} ({}) leaves {was}: its issues get the create, edit and view screens \
             of the new scheme. No other project changes.",
            project.name
        )))
    }
}

/// `Bug (1) issues`, or what stands for the types not mapped.
fn types_label(names: &HashMap<String, String>, issue_type: &str) -> String {
    if issue_type == DEFAULT_MAPPING {
        return "Issue types not mapped".to_string();
    }
    names.get(issue_type).map_or_else(
        || format!("Issues of type {issue_type}"),
        |name| format!("{name} ({issue_type}) issues"),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::jira_screen_reach::tests::{client, mount_failure, page, site};
    use crate::atlassian::jira_screen_write::tests::plan;

    async fn refusal(server: &MockServer, change: ScreenChange) -> String {
        format!("{:#}", plan(server, change).await.unwrap_err())
    }

    async fn notes(server: &MockServer, change: ScreenChange) -> String {
        plan(server, change).await.unwrap().notes.join("\n")
    }

    fn create_scheme(default: u64, create: Option<u64>) -> ScreenChange {
        ScreenChange::CreateScreenScheme {
            name: "New".to_string(),
            description: None,
            default,
            create,
            edit: None,
            view: None,
        }
    }

    fn update_scheme(scheme: u64) -> ScreenChange {
        ScreenChange::UpdateScreenScheme {
            scheme,
            name: None,
            description: None,
            default: Some(10),
            create: Some(ScreenSlot::Default),
            edit: Some(ScreenSlot::Screen(11)),
            view: None,
        }
    }

    fn create_itss(default: u64, mappings: &[(&str, u64)]) -> ScreenChange {
        ScreenChange::CreateIssueTypeScreenScheme {
            name: "New".to_string(),
            description: Some("d".to_string()),
            default,
            mappings: mappings.iter().map(|(t, s)| (t.to_string(), *s)).collect(),
        }
    }

    fn map(scheme: u64, mappings: &[(&str, u64)]) -> ScreenChange {
        ScreenChange::MapIssueTypes {
            scheme,
            mappings: mappings.iter().map(|(t, s)| (t.to_string(), *s)).collect(),
        }
    }

    fn unmap(scheme: u64, issue_types: &[&str]) -> ScreenChange {
        ScreenChange::UnmapIssueTypes {
            scheme,
            issue_types: issue_types.iter().map(|t| (*t).to_string()).collect(),
        }
    }

    fn assign(scheme: u64, project: &str) -> ScreenChange {
        ScreenChange::AssignIssueTypeScreenScheme {
            scheme,
            project: project.to_string(),
        }
    }

    #[tokio::test]
    async fn a_screen_scheme_is_created_with_numbered_screens() {
        let server = site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screenscheme"))
            .and(body_json(
                json!({ "name": "New", "screens": { "default": 10, "create": 11 } }),
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "id": 60 })))
            .expect(1)
            .mount(&server)
            .await;
        let write = plan(&server, create_scheme(10, Some(11))).await.unwrap();
        assert!(!write.confirm);
        assert!(write.notes[0].contains("default screen is 10 \"Bug screen\""));
        let written = client(&server).send_screen_write(&write).await.unwrap();
        assert_eq!(written.id.as_deref(), Some("60"));

        for (screen, expected) in [(99, "was not found"), (30, "team-managed")] {
            let error = refusal(&server, create_scheme(screen, None)).await;
            assert!(error.contains(expected), "{expected}: {error}");
        }
    }

    #[tokio::test]
    async fn a_screen_scheme_update_sends_only_what_changes() {
        let server = site().await;
        let write = plan(&server, update_scheme(50)).await.unwrap();
        assert!(write.confirm);
        assert_eq!(write.path, "/rest/api/3/screenscheme/50");
        // A removed screen is sent as null; an untouched one not at all.
        assert_eq!(
            write.body,
            Some(json!({ "screens": { "default": "10", "create": null, "edit": "11" } }))
        );
        let notes = write.notes.join("\n");
        for expected in [
            "create screen changes from screen 11 to the default",
            "edit screen changes from the default to screen 11 \"Shared screen\"",
            "It reaches project WEB.",
        ] {
            assert!(notes.contains(expected), "{expected}: {notes}");
        }

        let renamed = ScreenChange::UpdateScreenScheme {
            scheme: 50,
            name: Some("Renamed".to_string()),
            description: None,
            default: None,
            create: None,
            edit: None,
            view: None,
        };
        let write = plan(&server, renamed).await.unwrap();
        assert_eq!(write.body, Some(json!({ "name": "Renamed" })));

        let nothing = ScreenChange::UpdateScreenScheme {
            scheme: 50,
            name: None,
            description: None,
            default: None,
            create: None,
            edit: None,
            view: None,
        };
        assert!(refusal(&server, nothing).await.contains("Give a new name"));
        assert!(refusal(&server, update_scheme(99))
            .await
            .contains("Screen scheme 99 was not found"));
    }

    #[tokio::test]
    async fn a_screen_scheme_in_use_is_not_deleted() {
        let server = site().await;
        let delete = |scheme| ScreenChange::DeleteScreenScheme { scheme };
        let error = refusal(&server, delete(50)).await;
        assert!(error.contains("is in use"), "{error}");
        assert!(error.contains("Web schemes"), "{error}");

        let write = plan(&server, delete(52)).await.unwrap();
        assert!(write.confirm);
        assert_eq!(write.method, "DELETE");
        assert_eq!(write.path, "/rest/api/3/screenscheme/52");
    }

    #[tokio::test]
    async fn an_issue_type_screen_scheme_is_created_with_its_default() {
        let server = site().await;
        let write = plan(&server, create_itss(50, &[("1", 51)])).await.unwrap();
        assert!(!write.confirm);
        assert_eq!(
            write.body,
            Some(json!({
                "name": "New",
                "description": "d",
                "issueTypeMappings": [
                    { "issueTypeId": "default", "screenSchemeId": "50" },
                    { "issueTypeId": "1", "screenSchemeId": "51" }
                ]
            }))
        );
        let notes = write.notes.join("\n");
        assert!(
            notes.contains("Bug (1) issues get screen scheme 51"),
            "{notes}"
        );

        for (change, expected) in [
            (create_itss(99, &[]), "Screen scheme 99 was not found"),
            (
                create_itss(50, &[("default", 51)]),
                "not an issue type here",
            ),
            (create_itss(50, &[("Bug", 51)]), "not an issue type ID"),
            (create_itss(50, &[("1", 51), ("1", 50)]), "given twice"),
        ] {
            let error = refusal(&server, change).await;
            assert!(error.contains(expected), "{expected}: {error}");
        }
    }

    #[tokio::test]
    async fn an_issue_type_screen_scheme_is_renamed_and_its_default_changed() {
        let server = site().await;
        let rename = ScreenChange::UpdateIssueTypeScreenScheme {
            scheme: 20,
            name: Some("Renamed".to_string()),
            description: None,
        };
        let write = plan(&server, rename).await.unwrap();
        assert!(write.confirm);
        assert_eq!(write.path, "/rest/api/3/issuetypescreenscheme/20");
        assert!(write.notes.join("\n").contains("It reaches project WEB."));

        let nothing = ScreenChange::UpdateIssueTypeScreenScheme {
            scheme: 20,
            name: None,
            description: None,
        };
        assert!(refusal(&server, nothing).await.contains("Give a new name"));

        let default = |scheme, screen_scheme| ScreenChange::SetDefaultScreenScheme {
            scheme,
            screen_scheme,
        };
        let write = plan(&server, default(20, 52)).await.unwrap();
        assert_eq!(
            write.path,
            "/rest/api/3/issuetypescreenscheme/20/mapping/default"
        );
        assert_eq!(write.body, Some(json!({ "screenSchemeId": "52" })));
        assert!(write.notes[0].contains("from screen scheme 50 to 52"));
        assert!(refusal(&server, default(99, 52))
            .await
            .contains("Issue type screen scheme 99 was not found"));
    }

    #[tokio::test]
    async fn issue_types_are_mapped_and_unmapped() {
        let server = site().await;
        let write = plan(&server, map(20, &[("1", 52)])).await.unwrap();
        assert!(write.confirm);
        assert_eq!(write.path, "/rest/api/3/issuetypescreenscheme/20/mapping");
        assert_eq!(
            write.body,
            Some(json!({
                "issueTypeMappings": [{ "issueTypeId": "1", "screenSchemeId": "52" }]
            }))
        );
        for (change, expected) in [
            (map(20, &[]), "at least one"),
            (map(20, &[("3", 52)]), "Unmap the issue type first"),
            (unmap(20, &[]), "at least one"),
            (unmap(20, &["1"]), "no screen scheme of its own"),
            (unmap(20, &["default"]), "not an issue type here"),
        ] {
            let error = refusal(&server, change).await;
            assert!(error.contains(expected), "{expected}: {error}");
        }

        let write = plan(&server, unmap(20, &["3"])).await.unwrap();
        assert_eq!(write.method, "POST");
        assert_eq!(
            write.path,
            "/rest/api/3/issuetypescreenscheme/20/mapping/remove"
        );
        assert_eq!(write.body, Some(json!({ "issueTypeIds": ["3"] })));
        assert!(write.notes[0].contains("Task (3) issues move from screen scheme 51"));
    }

    #[tokio::test]
    async fn only_an_unused_issue_type_screen_scheme_is_deleted() {
        let server = site().await;
        let delete = |scheme| ScreenChange::DeleteIssueTypeScreenScheme { scheme };
        let error = refusal(&server, delete(20)).await;
        assert!(error.contains("is in use"), "{error}");
        assert!(error.contains("It reaches project WEB."), "{error}");

        let write = plan(&server, delete(22)).await.unwrap();
        assert!(write.confirm);
        assert_eq!(write.path, "/rest/api/3/issuetypescreenscheme/22");
        assert!(write.notes[0].contains("Issue types not mapped to 51"));

        // Who uses it is not known, so Jira is left to refuse it.
        mount_failure(&server, "/rest/api/3/issuetypescreenscheme/22/project", 500).await;
        let write = plan(&server, delete(22)).await.unwrap();
        assert!(write.notes.join("\n").contains("NOT known"));
    }

    #[tokio::test]
    async fn the_default_issue_type_screen_scheme_is_not_deleted() {
        let server = site().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issuetypescreenscheme"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(page(json!([{ "id": "1", "name": "Default" }]))),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        let change = ScreenChange::DeleteIssueTypeScreenScheme { scheme: 1 };
        assert!(refusal(&server, change)
            .await
            .contains("does not delete the default"));
    }

    #[tokio::test]
    async fn a_project_is_given_a_scheme_naming_the_one_it_leaves() {
        let server = site().await;
        let write = plan(&server, assign(21, "WEB")).await.unwrap();
        assert!(write.confirm);
        assert_eq!(write.path, "/rest/api/3/issuetypescreenscheme/project");
        assert_eq!(
            write.body,
            Some(json!({ "issueTypeScreenSchemeId": "21", "projectId": "1001" }))
        );
        assert!(
            write.notes[0].contains("leaves issue type screen scheme 20 \"Web schemes\""),
            "{:?}",
            write.notes
        );
        for (change, expected) in [
            (assign(20, "WEB"), "already uses"),
            (assign(21, "TEAM"), "team-managed"),
            (assign(21, " "), "must not be empty"),
        ] {
            let error = refusal(&server, change).await;
            assert!(error.contains(expected), "{expected}: {error}");
        }
    }

    #[tokio::test]
    async fn a_change_of_the_wrong_kind_is_not_a_scheme_change() {
        let server = site().await;
        let change = ScreenChange::DeleteScreen { screen: 10 };
        assert!(client(&server)
            .plan_screen_scheme_change(&change)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn screen_schemes_are_listed_with_screen_names() {
        let server = site().await;
        mount_get_all_screens(&server).await;
        let list = client(&server)
            .list_jira_screen_schemes(None)
            .await
            .unwrap();
        assert_eq!(list.total, 3);
        let first = &list.screen_schemes[0];
        assert_eq!(first.name, "Bug screens");
        assert_eq!(
            first.default_screen.as_ref().unwrap().name.as_deref(),
            Some("Bug screen")
        );
        assert_eq!(first.create_screen.as_ref().unwrap().id, 11);
        assert!(first.edit_screen.is_none());
        client(&server)
            .list_jira_screen_schemes(Some(" bug "))
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert!(requests
            .iter()
            .any(|r| r.url.query().is_some_and(|q| q.contains("queryString=bug"))));
    }

    /// Answers a query for several screens at once.
    async fn mount_get_all_screens(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page(json!([
                { "id": 10, "name": "Bug screen" },
                { "id": 11, "name": "Shared screen" },
                { "id": 12, "name": "Spare screen" }
            ]))))
            .with_priority(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn an_issue_type_screen_scheme_is_listed_and_read() {
        let server = site().await;
        let list = client(&server)
            .list_jira_issue_type_screen_schemes(None)
            .await
            .unwrap();
        assert_eq!(list.total, 0);

        let detail = client(&server)
            .get_jira_issue_type_screen_scheme(20)
            .await
            .unwrap();
        assert_eq!(detail.scheme.name, "Web schemes");
        assert_eq!(detail.projects, ["WEB"]);
        assert!(detail.notes.is_empty());
        assert_eq!(detail.mappings.len(), 2);
        assert_eq!(detail.mappings[0].issue_type.as_deref(), Some("Task"));
        assert_eq!(detail.mappings[1].issue_type_id, "default");

        mount_failure(&server, "/rest/api/3/issuetypescreenscheme/20/project", 500).await;
        let detail = client(&server)
            .get_jira_issue_type_screen_scheme(20)
            .await
            .unwrap();
        assert!(
            detail.notes[0].contains("may not be all"),
            "{:?}",
            detail.notes
        );
    }

    #[tokio::test]
    async fn a_refused_read_names_the_permission() {
        let server = site().await;
        for at in [
            "/rest/api/3/screenscheme",
            "/rest/api/3/issuetypescreenscheme",
        ] {
            mount_failure(&server, at, 403).await;
        }
        let client = client(&server);
        for error in [
            client.list_jira_screen_schemes(None).await.unwrap_err(),
            client
                .list_jira_issue_type_screen_schemes(None)
                .await
                .unwrap_err(),
            client
                .get_jira_issue_type_screen_scheme(20)
                .await
                .unwrap_err(),
        ] {
            assert!(
                format!("{error:#}").contains("Administer Jira"),
                "{error:#}"
            );
        }
    }

    #[tokio::test]
    async fn a_scheme_note_names_the_default() {
        let server = site().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screenscheme"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page(
                json!([{ "id": 1, "name": "Default Screen Scheme", "screens": { "default": 1 } }]),
            )))
            .with_priority(1)
            .mount(&server)
            .await;
        let said = notes(&server, update_scheme(1)).await;
        assert!(said.contains("site's default screen scheme"), "{said}");
    }
}
