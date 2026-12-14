//! Which projects a Jira Cloud screen, screen scheme or issue type screen
//! scheme reaches (rust-works/jiraiya#958), so that a change to one can name
//! them first:
//! - `GET /rest/api/3/screenscheme` and `/issuetypescreenscheme/mapping`
//! - `GET /rest/api/3/issuetypescreenscheme/{id}/project`
//! - `GET /rest/api/3/issuetypescreenscheme/project?projectId=…`
//! - `GET /rest/api/3/workflows/search`, for transition screens, and
//!   `/workflow/{id}/projectUsages`
//! - `GET /rest/api/3/project/search`
//!
//! A lookup that fails, or that Jira answers only in part, is kept as unknown
//! (`Reach::unknown`) and never read as "no projects".
//!
//! What a screen reaches through the drafts of workflows is not read.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{anyhow, bail, Result};
use serde::de::DeserializeOwned;
use serde::Deserialize;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_scheme::{
    id_queries, numeric_id, PageWire, SchemeWire, ScreenSchemeItemWire, ScreenSchemeWire,
    TEAM_MANAGED,
};
use crate::atlassian::jira_types::string_or_number;
use crate::atlassian::jira_workflow_screen::{WorkflowListOptions, WorkflowScopeFilter};
use crate::atlassian::request_url::{path_segment, query_value};

/// The ID of the site's Default Screen, Default Screen Scheme and Default
/// Issue Type Screen Scheme.
pub(crate) const DEFAULT_ID: u64 = 1;

/// Items asked for in one page of a listing.
const PAGE_SIZE: u64 = 100;

/// Project IDs put in one query string.
const PROJECTS_PER_REQUEST: usize = 50;

/// What uses a screen, screen scheme or issue type screen scheme, and the
/// projects that reaches.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Reach {
    /// The screen schemes that use a screen.
    pub(crate) screen_schemes: BTreeMap<u64, String>,
    /// The issue type screen schemes that lead to a screen or screen scheme.
    pub(crate) issue_type_screen_schemes: BTreeMap<u64, String>,
    /// The workflows that show a screen on a transition, by ID.
    pub(crate) workflows: BTreeMap<String, String>,
    /// The keys of the projects reached, by project ID.
    projects: BTreeMap<String, String>,
    /// What could not be read, so that the projects may not be all of them.
    pub(crate) unknown: Vec<String>,
    /// Whether the default issue type screen scheme leads here.
    pub(crate) through_default: bool,
    /// Whether this is what a screen reaches, which workflows are part of:
    /// their drafts are not read.
    of_screen: bool,
}

/// `"Name" (ID)` of each, joined.
fn named<K: std::fmt::Display>(items: &BTreeMap<K, String>) -> String {
    items
        .iter()
        .map(|(id, name)| format!("{name:?} ({id})"))
        .collect::<Vec<_>>()
        .join(", ")
}

impl Reach {
    /// The keys of the projects reached, sorted.
    pub(crate) fn project_keys(&self) -> Vec<&str> {
        let keys: BTreeSet<&str> = self.projects.values().map(String::as_str).collect();
        keys.into_iter().collect()
    }

    /// Whether it reaches more than a change naming one thing can have meant:
    /// several projects, the default scheme, or projects that are not known.
    pub(crate) fn is_broad(&self) -> bool {
        self.projects.len() > 1 || !self.unknown.is_empty() || self.through_default
    }

    /// What uses it and whom that reaches, a sentence each.
    pub(crate) fn notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        if !self.screen_schemes.is_empty() {
            notes.push(format!(
                "Screen schemes that use it: {}.",
                named(&self.screen_schemes)
            ));
        }
        if !self.issue_type_screen_schemes.is_empty() {
            notes.push(format!(
                "Issue type screen schemes that lead to it: {}.",
                named(&self.issue_type_screen_schemes)
            ));
        }
        if !self.workflows.is_empty() {
            notes.push(format!(
                "Workflows that show it on a transition: {}.",
                named(&self.workflows)
            ));
        }
        let keys = self.project_keys().join(", ");
        if self.unknown.is_empty() {
            notes.push(if self.projects.is_empty() && self.of_screen {
                "No project uses it (workflow drafts are not read).".to_string()
            } else if self.projects.is_empty() {
                "No project uses it.".to_string()
            } else if self.projects.len() == 1 {
                format!("It reaches project {keys}.")
            } else {
                format!("It reaches {} projects: {keys}.", self.projects.len())
            });
        } else {
            let found = if self.projects.is_empty() {
                String::new()
            } else {
                format!(" At least: {keys}.")
            };
            notes.push(format!(
                "Which projects it reaches is NOT known, so it may reach any of them.{found}"
            ));
            notes.extend(self.unknown.iter().map(|why| format!("Not read: {why}")));
        }
        // A change to the default scheme itself says so where it is planned.
        if self.through_default && !self.issue_type_screen_schemes.is_empty() {
            notes.push(
                "The site's Default Issue Type Screen Scheme leads to it, which company-managed \
                 projects use unless given another, including projects made later."
                    .to_string(),
            );
        }
        if self.through_default {
            notes.push("Archived projects on the default scheme are not listed.".to_string());
        }
        notes
    }

    fn not_read(&mut self, what: &str, error: &anyhow::Error) {
        self.unknown.push(format!("{what}: {error:#}"));
    }
}

#[derive(Deserialize)]
struct ProjectWire {
    #[serde(deserialize_with = "string_or_number")]
    id: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    style: Option<String>,
}

#[derive(Deserialize)]
struct SchemeProjectsWire {
    #[serde(rename = "issueTypeScreenScheme")]
    scheme: SchemeWire,
    #[serde(rename = "projectIds", default)]
    project_ids: Vec<String>,
}

#[derive(Deserialize)]
struct WorkflowUsageWire {
    #[serde(default)]
    projects: Option<WorkflowUsagePageWire>,
}

#[derive(Deserialize)]
struct WorkflowUsagePageWire {
    #[serde(default)]
    values: Vec<UsageWire>,
    #[serde(rename = "nextPageToken", default)]
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct UsageWire {
    id: String,
}

impl AtlassianClient {
    /// Every item of the listing at `path`, failing when Jira ends it short of
    /// the total it gives.
    pub(crate) async fn get_whole_listing<T: DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<Vec<T>> {
        let separator = if path.contains('?') { '&' } else { '?' };
        let mut items = Vec::new();
        loop {
            let seen = items.len() as u64;
            let page: PageWire<T> = self
                .get_scheme_json(&format!(
                    "{path}{separator}startAt={seen}&maxResults={PAGE_SIZE}"
                ))
                .await?;
            let last = page.is_final(seen + page.values.len() as u64);
            let total = page.total;
            items.extend(page.values);
            if last {
                let got = items.len() as u64;
                if let Some(total) = total.filter(|total| *total > got) {
                    bail!("Jira listed only {got} of {total}");
                }
                return Ok(items);
            }
        }
    }

    /// The names of the issue type screen schemes `ids`; an ID stands for a
    /// name that cannot be read, which changes nothing about what is reached.
    async fn name_issue_type_screen_schemes(&self, ids: &BTreeSet<u64>) -> BTreeMap<u64, String> {
        let mut names: BTreeMap<u64, String> = ids.iter().map(|id| (*id, id.to_string())).collect();
        for query in id_queries("id", ids) {
            let found: Result<Vec<SchemeWire>> = self
                .get_whole_listing(&format!("/rest/api/3/issuetypescreenscheme?{query}"))
                .await;
            for scheme in found.into_iter().flatten() {
                if let Ok(scheme) = scheme.into_ref("issue type screen scheme") {
                    if let Some(name) = scheme.name {
                        names.insert(scheme.id, name);
                    }
                }
            }
        }
        names
    }

    /// Adds the projects of the issue type screen schemes `ids` to `reach`.
    pub(crate) async fn add_scheme_projects(&self, ids: &BTreeSet<u64>, reach: &mut Reach) {
        reach
            .issue_type_screen_schemes
            .extend(self.name_issue_type_screen_schemes(ids).await);
        for id in ids {
            let projects: Result<Vec<ProjectWire>> = self
                .get_whole_listing(&format!("/rest/api/3/issuetypescreenscheme/{id}/project"))
                .await;
            match projects {
                Ok(projects) => {
                    for project in projects {
                        if let Some(project_id) = project.id {
                            let key = project
                                .key
                                .unwrap_or_else(|| format!("with ID {project_id}"));
                            reach.projects.insert(project_id, key);
                        }
                    }
                }
                Err(error) => reach.not_read(
                    &format!("the projects of issue type screen scheme {id}"),
                    &error,
                ),
            }
        }
        if ids.contains(&DEFAULT_ID) {
            reach.through_default = true;
            if let Err(error) = self.add_default_scheme_projects(reach).await {
                reach.not_read("which projects use the default scheme", &error);
            }
        }
    }

    /// Adds the projects that use the default issue type screen scheme without
    /// having been assigned it: that scheme's own project listing may not
    /// name them.
    async fn add_default_scheme_projects(&self, reach: &mut Reach) -> Result<()> {
        let projects: Vec<ProjectWire> = self
            .get_whole_listing("/rest/api/3/project/search?orderBy=key")
            .await?;
        let classic: BTreeMap<String, String> = projects
            .into_iter()
            .filter(|p| p.style.as_deref() != Some(TEAM_MANAGED))
            .filter_map(|p| Some((p.id?, p.key?)))
            .collect();
        let ids: Vec<&String> = classic.keys().collect();
        let mut scheme_of: BTreeMap<String, u64> = BTreeMap::new();
        for chunk in ids.chunks(PROJECTS_PER_REQUEST) {
            let query: Vec<String> = chunk
                .iter()
                .map(|id| format!("projectId={}", query_value(id)))
                .collect();
            let found: Vec<SchemeProjectsWire> = self
                .get_whole_listing(&format!(
                    "/rest/api/3/issuetypescreenscheme/project?{}",
                    query.join("&")
                ))
                .await?;
            for entry in found {
                let scheme = numeric_id("issue type screen scheme", entry.scheme.id.as_deref())?;
                for project in entry.project_ids {
                    scheme_of.insert(project, scheme);
                }
            }
        }
        let mut unreported = Vec::new();
        for (id, key) in &classic {
            match scheme_of.get(id) {
                Some(&DEFAULT_ID) => {
                    reach.projects.insert(id.clone(), key.clone());
                }
                Some(_) => {}
                None => unreported.push(key.as_str()),
            }
        }
        if !unreported.is_empty() {
            bail!(
                "Jira names no issue type screen scheme for {}",
                unreported.join(", ")
            );
        }
        Ok(())
    }

    /// The issue type screen schemes that map one of `screen_schemes`.
    async fn schemes_mapping(&self, screen_schemes: &BTreeSet<u64>) -> Result<BTreeSet<u64>> {
        let items: Vec<ScreenSchemeItemWire> = self
            .get_whole_listing("/rest/api/3/issuetypescreenscheme/mapping")
            .await?;
        let mut found = BTreeSet::new();
        for item in items {
            let screen_scheme = numeric_id("screen scheme", item.screen_scheme_id.as_deref())?;
            if screen_schemes.contains(&screen_scheme) {
                found.insert(numeric_id(
                    "issue type screen scheme",
                    item.issue_type_screen_scheme_id.as_deref(),
                )?);
            }
        }
        Ok(found)
    }

    /// What screen scheme `id` reaches.
    pub(crate) async fn screen_scheme_reach(&self, id: u64) -> Reach {
        let mut reach = Reach::default();
        match self.schemes_mapping(&BTreeSet::from([id])).await {
            Ok(schemes) => self.add_scheme_projects(&schemes, &mut reach).await,
            Err(error) => reach.not_read("which issue type screen schemes use it", &error),
        }
        reach
    }

    /// What issue type screen scheme `id` reaches.
    pub(crate) async fn issue_type_screen_scheme_reach(&self, id: u64) -> Reach {
        let mut reach = Reach::default();
        self.add_scheme_projects(&BTreeSet::from([id]), &mut reach)
            .await;
        // The scheme changed is the one asked about, so it is not a user of it.
        reach.issue_type_screen_schemes.clear();
        reach
    }

    /// What screen `id` reaches, through screen schemes and through the
    /// transitions of workflows.
    pub(crate) async fn screen_reach(&self, id: u64) -> Reach {
        let mut reach = Reach {
            of_screen: true,
            ..Reach::default()
        };

        let screen_schemes: Result<Vec<ScreenSchemeWire>> =
            self.get_whole_listing("/rest/api/3/screenscheme").await;
        match screen_schemes {
            Ok(schemes) => {
                for scheme in schemes {
                    let t = scheme.screens;
                    if [t.default, t.create, t.edit, t.view].contains(&Some(id)) {
                        let name = scheme.name.unwrap_or_else(|| scheme.id.to_string());
                        reach.screen_schemes.insert(scheme.id, name);
                    }
                }
                if !reach.screen_schemes.is_empty() {
                    let ids: BTreeSet<u64> = reach.screen_schemes.keys().copied().collect();
                    match self.schemes_mapping(&ids).await {
                        Ok(schemes) => self.add_scheme_projects(&schemes, &mut reach).await,
                        Err(error) => {
                            reach.not_read("which issue type screen schemes use those", &error);
                        }
                    }
                }
            }
            Err(error) => reach.not_read("which screen schemes use it", &error),
        }

        if let Err(error) = self.add_workflow_projects(id, &mut reach).await {
            reach.not_read("which workflows show it on a transition", &error);
        }
        reach
    }

    /// Adds the workflows that show screen `screen` on a transition, and their
    /// projects, to `reach`.
    async fn add_workflow_projects(&self, screen: u64, reach: &mut Reach) -> Result<()> {
        let (list, ended_short) = self
            .list_jira_workflows_counted(&WorkflowListOptions {
                scope: Some(WorkflowScopeFilter::Global),
                include_transitions: true,
                limit: 0,
                ..WorkflowListOptions::default()
            })
            .await?;
        // Those listed are still followed, so that the projects found are named.
        if let Some(total) = ended_short {
            reach.not_read(
                "which workflows show it on a transition",
                &anyhow!("Jira listed only {} of {total} workflows", list.total),
            );
        }
        let wanted = screen.to_string();
        for workflow in list.workflows {
            let shows_it = workflow
                .transitions
                .iter()
                .flatten()
                .any(|t| t.screen_id.as_deref() == Some(wanted.as_str()));
            if shows_it {
                reach.workflows.insert(workflow.id, workflow.name);
            }
        }

        let mut ids = BTreeSet::new();
        for workflow in reach.workflows.clone().into_keys() {
            if let Err(error) = self.add_workflow_usages(&workflow, &mut ids).await {
                reach.not_read(&format!("the projects of workflow {workflow}"), &error);
            }
        }
        let unnamed: Vec<String> = ids
            .into_iter()
            .filter(|id| !reach.projects.contains_key(id))
            .collect();
        let mut keys: BTreeMap<String, String> = BTreeMap::new();
        for chunk in unnamed.chunks(PROJECTS_PER_REQUEST) {
            let query: Vec<String> = chunk
                .iter()
                .map(|id| format!("id={}", query_value(id)))
                .collect();
            // A key that cannot be read leaves the project named by ID.
            let found: Result<Vec<ProjectWire>> = self
                .get_whole_listing(&format!("/rest/api/3/project/search?{}", query.join("&")))
                .await;
            keys.extend(
                found
                    .into_iter()
                    .flatten()
                    .filter_map(|p| Some((p.id?, p.key?))),
            );
        }
        for id in unnamed {
            let key = keys.remove(&id).unwrap_or_else(|| format!("with ID {id}"));
            reach.projects.insert(id, key);
        }
        Ok(())
    }

    /// Adds the IDs of the projects that use workflow `workflow` to `ids`.
    async fn add_workflow_usages(&self, workflow: &str, ids: &mut BTreeSet<String>) -> Result<()> {
        let segment = path_segment("workflow ID", workflow)?;
        let mut token: Option<String> = None;
        loop {
            let after = token
                .as_deref()
                .map(|t| format!("&nextPageToken={}", query_value(t)))
                .unwrap_or_default();
            let usage: WorkflowUsageWire = self
                .get_scheme_json(&format!(
                    "/rest/api/3/workflow/{segment}/projectUsages?maxResults=200{after}"
                ))
                .await?;
            let page = usage
                .projects
                .ok_or_else(|| anyhow!("Jira did not list its projects"))?;
            ids.extend(page.values.into_iter().map(|u| u.id));
            match page.next_page_token.filter(|t| !t.is_empty()) {
                Some(next) if token.as_deref() == Some(next.as_str()) => {
                    bail!("Jira gave the same page of projects twice")
                }
                Some(next) => token = Some(next),
                None => return Ok(()),
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod tests {
    use serde_json::{json, Value};
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    pub(crate) fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@example.com", "tok").unwrap()
    }

    pub(crate) fn page(values: Value) -> Value {
        json!({ "isLast": true, "values": values })
    }

    pub(crate) async fn mount_get(server: &MockServer, at: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    /// Answers `GET at?name=value` ahead of any other mock for `at`.
    pub(crate) async fn mount_get_for(
        server: &MockServer,
        at: &str,
        name: &str,
        value: &str,
        body: Value,
    ) {
        Mock::given(method("GET"))
            .and(path(at))
            .and(query_param(name, value))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .with_priority(2)
            .mount(server)
            .await;
    }

    /// Answers `GET at` with `status`, ahead of every other mock for it.
    pub(crate) async fn mount_failure(server: &MockServer, at: &str, status: u16) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(status).set_body_string("no"))
            .with_priority(1)
            .mount(server)
            .await;
    }

    /// A site with:
    /// - screen 10 (tabs General and Extra), in screen scheme 50, which issue
    ///   type screen scheme 20 maps, used by project WEB;
    /// - screen 11 (one tab), in screen schemes 50 and 51, so also in scheme 21
    ///   of project OPS;
    /// - screen 12 and screen scheme 52, which nothing uses;
    /// - screen 1, the Default Screen; screen 30, a team-managed project's;
    /// - issue type screen scheme 22, which no project uses.
    ///
    /// No workflow shows a screen.
    pub(crate) async fn site() -> MockServer {
        let server = MockServer::start().await;
        let screens = "/rest/api/3/screens";
        for (id, name) in [
            ("1", "Default Screen"),
            ("10", "Bug screen"),
            ("11", "Shared screen"),
            ("12", "Spare screen"),
        ] {
            let number: u64 = id.parse().unwrap();
            mount_get_for(
                &server,
                screens,
                "id",
                id,
                page(json!([{ "id": number, "name": name, "description": "About it" }])),
            )
            .await;
        }
        mount_get_for(
            &server,
            screens,
            "id",
            "30",
            page(json!([{ "id": 30, "name": "Team", "scope": { "type": "PROJECT" } }])),
        )
        .await;
        mount_get(&server, screens, page(json!([]))).await;
        for (screen, tabs) in [
            (
                10,
                json!([{ "id": 100, "name": "General" }, { "id": 101, "name": "Extra" }]),
            ),
            (11, json!([{ "id": 110, "name": "Only" }])),
            (12, json!([{ "id": 120, "name": "General" }])),
            (1, json!([{ "id": 90, "name": "Field Tab" }])),
        ] {
            mount_get(&server, &format!("{screens}/{screen}/tabs"), tabs).await;
        }
        for (tab, fields) in [
            (
                "10/tabs/100",
                json!([{ "id": "summary", "name": "Summary" }, { "id": "duedate", "name": "Due date" }]),
            ),
            ("10/tabs/101", json!([{ "id": "labels", "name": "Labels" }])),
            ("11/tabs/110", json!([])),
            (
                "12/tabs/120",
                json!([{ "id": "summary", "name": "Summary" }]),
            ),
            ("1/tabs/90", json!([])),
        ] {
            mount_get(&server, &format!("{screens}/{tab}/fields"), fields).await;
        }
        for screen in [1, 10, 11, 12] {
            mount_get(
                &server,
                &format!("{screens}/{screen}/availableFields"),
                json!([{ "id": "environment", "name": "Environment" }]),
            )
            .await;
        }

        let schemes = "/rest/api/3/screenscheme";
        let all = [
            json!({ "id": 50, "name": "Bug screens", "description": "d",
                    "screens": { "default": 10, "create": 11 } }),
            json!({ "id": 51, "name": "Other screens", "screens": { "default": 11 } }),
            json!({ "id": 52, "name": "Spare screens", "screens": { "default": 12 } }),
        ];
        for (id, scheme) in ["50", "51", "52"].into_iter().zip(&all) {
            mount_get_for(&server, schemes, "id", id, page(json!([scheme]))).await;
        }
        // No scheme uses screen 12 but 52, which nothing maps.
        mount_get(&server, schemes, page(json!(all))).await;

        let itss = "/rest/api/3/issuetypescreenscheme";
        let mappings = [
            json!({ "issueTypeScreenSchemeId": "20", "issueTypeId": "default", "screenSchemeId": "50" }),
            json!({ "issueTypeScreenSchemeId": "20", "issueTypeId": "3", "screenSchemeId": "51" }),
            json!({ "issueTypeScreenSchemeId": "21", "issueTypeId": "default", "screenSchemeId": "51" }),
            json!({ "issueTypeScreenSchemeId": "22", "issueTypeId": "default", "screenSchemeId": "51" }),
        ];
        let mapping = format!("{itss}/mapping");
        for (id, items) in [
            ("20", json!([mappings[0], mappings[1]])),
            ("21", json!([mappings[2]])),
            ("22", json!([mappings[3]])),
        ] {
            mount_get_for(
                &server,
                &mapping,
                "issueTypeScreenSchemeId",
                id,
                page(items),
            )
            .await;
        }
        mount_get(&server, &mapping, page(json!(mappings[..3]))).await;
        for (id, name) in [
            ("1", "Default Issue Type Screen Scheme"),
            ("20", "Web schemes"),
            ("21", "Ops schemes"),
            ("22", "Spare schemes"),
        ] {
            mount_get_for(
                &server,
                itss,
                "id",
                id,
                page(json!([{ "id": id, "name": name, "description": "About it" }])),
            )
            .await;
        }
        mount_get(&server, itss, page(json!([]))).await;
        for (scheme, projects) in [
            (1, json!([])),
            (20, json!([{ "id": "1001", "key": "WEB" }])),
            (21, json!([{ "id": "1002", "key": "OPS" }])),
            (22, json!([])),
        ] {
            mount_get(&server, &format!("{itss}/{scheme}/project"), page(projects)).await;
        }

        mount_get(&server, "/rest/api/3/workflows/search", page(json!([]))).await;
        mount_get(
            &server,
            "/rest/api/3/issuetype",
            json!([{ "id": "1", "name": "Bug" }, { "id": "3", "name": "Task" }]),
        )
        .await;
        for (key, id, style) in [("WEB", "1001", "classic"), ("TEAM", "1003", "next-gen")] {
            mount_get(
                &server,
                &format!("/rest/api/3/project/{key}"),
                json!({ "id": id, "key": key, "name": "Site", "style": style }),
            )
            .await;
        }
        mount_get_for(
            &server,
            &format!("{itss}/project"),
            "projectId",
            "1001",
            page(json!([{
                "issueTypeScreenScheme": { "id": "20", "name": "Web schemes" },
                "projectIds": ["1001"]
            }])),
        )
        .await;
        server
    }

    /// A workflow that shows screen `screen` on a transition.
    pub(crate) async fn mount_screen_workflow(server: &MockServer, screen: &str) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/workflows/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "isLast": true,
                "statuses": [],
                "values": [
                    { "id": "wf-1", "name": "Gated", "transitions": [{
                        "id": "11", "name": "Done", "type": "DIRECTED",
                        "transitionScreen": {
                            "ruleKey": "system:transition-screen",
                            "parameters": { "screenId": screen }
                        }
                    }]},
                    { "id": "wf-2", "name": "Plain", "transitions": [] }
                ]
            })))
            .with_priority(2)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_screen_reaches_projects_through_schemes_and_workflows() {
        let server = site().await;
        mount_screen_workflow(&server, "10").await;
        let usages = "/rest/api/3/workflow/wf-1/projectUsages";
        mount_get_for(
            &server,
            usages,
            "nextPageToken",
            "next",
            json!({ "projects": { "values": [{ "id": "1004" }] } }),
        )
        .await;
        mount_get(
            &server,
            usages,
            json!({ "projects": { "values": [{ "id": "1001" }, { "id": "1005" }],
                                  "nextPageToken": "next" } }),
        )
        .await;
        mount_get(
            &server,
            "/rest/api/3/project/search",
            page(json!([{ "id": "1004", "key": "APP" }])),
        )
        .await;

        let reach = client(&server).screen_reach(10).await;
        assert_eq!(reach.project_keys(), ["APP", "WEB", "with ID 1005"]);
        assert!(reach.is_broad());
        assert_eq!(reach.unknown, Vec::<String>::new());
        assert_eq!(
            reach.notes(),
            [
                "Screen schemes that use it: \"Bug screens\" (50).",
                "Issue type screen schemes that lead to it: \"Web schemes\" (20).",
                "Workflows that show it on a transition: \"Gated\" (wf-1).",
                "It reaches 3 projects: APP, WEB, with ID 1005.",
            ]
        );
    }

    #[tokio::test]
    async fn one_project_is_not_broad_and_two_are() {
        let server = site().await;
        let one = client(&server).screen_reach(10).await;
        assert_eq!(one.project_keys(), ["WEB"]);
        assert!(!one.is_broad());
        assert_eq!(one.notes().last().unwrap(), "It reaches project WEB.");

        let two = client(&server).screen_reach(11).await;
        assert_eq!(two.project_keys(), ["OPS", "WEB"]);
        assert!(two.is_broad());

        let none = client(&server).screen_reach(12).await;
        assert!(none.project_keys().is_empty());
        assert!(!none.is_broad());
        assert_eq!(
            none.notes().last().unwrap(),
            "No project uses it (workflow drafts are not read)."
        );

        let scheme = client(&server).screen_scheme_reach(50).await;
        assert_eq!(scheme.project_keys(), ["WEB"]);
        let itss = client(&server).issue_type_screen_scheme_reach(21).await;
        assert_eq!(itss.project_keys(), ["OPS"]);
        assert!(itss.issue_type_screen_schemes.is_empty());
    }

    #[tokio::test]
    async fn a_lookup_that_fails_is_unknown_never_none() {
        for failing in [
            "/rest/api/3/screenscheme",
            "/rest/api/3/issuetypescreenscheme/mapping",
            "/rest/api/3/issuetypescreenscheme/20/project",
            "/rest/api/3/workflows/search",
        ] {
            let server = site().await;
            mount_failure(&server, failing, 403).await;
            let reach = client(&server).screen_reach(10).await;
            assert!(!reach.unknown.is_empty(), "{failing}");
            assert!(reach.is_broad(), "{failing}");
            let notes = reach.notes().join("\n");
            assert!(notes.contains("NOT known"), "{failing}: {notes}");
            assert!(!notes.contains("No project"), "{failing}: {notes}");
        }
        for (failing, id) in [
            ("/rest/api/3/issuetypescreenscheme/mapping", 50),
            ("/rest/api/3/issuetypescreenscheme/20/project", 50),
        ] {
            let server = site().await;
            mount_failure(&server, failing, 500).await;
            let reach = client(&server).screen_scheme_reach(id).await;
            assert!(reach.is_broad(), "{failing}");
        }
    }

    #[tokio::test]
    async fn a_listing_cut_short_is_unknown() {
        let server = site().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issuetypescreenscheme/20/project"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "isLast": true, "total": 3, "values": [{ "id": "1001", "key": "WEB" }]
            })))
            .with_priority(1)
            .mount(&server)
            .await;
        let reach = client(&server).screen_reach(10).await;
        assert!(
            reach.unknown[0].contains("Jira listed only 1 of 3"),
            "{:?}",
            reach.unknown
        );
        assert!(reach.is_broad());
    }

    #[tokio::test]
    async fn a_workflow_listing_cut_short_is_unknown() {
        for values in [
            json!([{ "id": "wf-1", "name": "Plain", "transitions": [] }]),
            json!([]),
        ] {
            let server = site().await;
            mount_get_for(
                &server,
                "/rest/api/3/workflows/search",
                "startAt",
                "0",
                json!({ "isLast": true, "total": 5, "statuses": [], "values": values }),
            )
            .await;
            // Screen 12, which nothing listed uses.
            let reach = client(&server).screen_reach(12).await;
            assert!(reach.is_broad());
            let notes = reach.notes().join("\n");
            assert!(notes.contains("NOT known"), "{notes}");
            assert!(notes.contains("of 5 workflows"), "{notes}");
            assert!(!notes.contains("No project uses it"), "{notes}");
        }
    }

    #[tokio::test]
    async fn workflow_usages_that_cannot_be_read_are_unknown() {
        let looping = json!({ "projects": { "values": [], "nextPageToken": "same" } });
        for (body, why) in [
            (json!({}), "Jira did not list its projects"),
            (looping, "the same page"),
        ] {
            let server = site().await;
            mount_screen_workflow(&server, "10").await;
            mount_get(&server, "/rest/api/3/workflow/wf-1/projectUsages", body).await;
            let reach = client(&server).screen_reach(10).await;
            assert!(reach.unknown[0].contains(why), "{:?}", reach.unknown);
        }
    }

    #[tokio::test]
    async fn the_default_scheme_reaches_the_projects_given_no_other() {
        let server = site().await;
        mount_get(
            &server,
            "/rest/api/3/project/search",
            page(json!([
                { "id": "1001", "key": "WEB", "style": "classic" },
                { "id": "1006", "key": "OLD", "style": "classic" },
                { "id": "1003", "key": "TEAM", "style": "next-gen" }
            ])),
        )
        .await;
        // Ahead of the site's answer for project 1001 alone.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issuetypescreenscheme/project"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page(json!([
                { "issueTypeScreenScheme": { "id": "20" }, "projectIds": ["1001"] },
                { "issueTypeScreenScheme": { "id": "1" }, "projectIds": ["1006"] }
            ]))))
            .with_priority(1)
            .mount(&server)
            .await;
        let reach = client(&server).issue_type_screen_scheme_reach(1).await;
        assert_eq!(reach.unknown, Vec::<String>::new());
        assert_eq!(reach.project_keys(), ["OLD"]);
        assert!(reach.through_default);
        assert!(reach.is_broad());
        // The note about the default scheme leading to it is for what it
        // leads to; a change to it says that where it is planned.
        assert_eq!(
            reach.notes(),
            [
                "It reaches project OLD.",
                "Archived projects on the default scheme are not listed.",
            ]
        );
    }

    #[tokio::test]
    async fn a_project_of_no_reported_scheme_leaves_the_default_unknown() {
        let server = site().await;
        mount_get(
            &server,
            "/rest/api/3/project/search",
            page(json!([{ "id": "1006", "key": "OLD", "style": "classic" }])),
        )
        .await;
        mount_get(
            &server,
            "/rest/api/3/issuetypescreenscheme/project",
            page(json!([])),
        )
        .await;
        let reach = client(&server).issue_type_screen_scheme_reach(1).await;
        assert!(reach.unknown[0].contains("for OLD"), "{:?}", reach.unknown);
    }
}
