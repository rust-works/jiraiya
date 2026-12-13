//! What Jira would refuse of a new saved filter, checked by reading only, for
//! the dry run of `jira filter create` and `jira_filter_create`
//! (rust-works/jiraiya#517).
//!
//! Jira has no validate-only form of `POST /rest/api/3/filter`, so each
//! refusal here repeats one that Jira Cloud was seen to make when creating a
//! filter:
//!
//! - A name is required, is at most 255 UTF-16 code units, and is not that of
//!   another filter the caller owns, compared exactly (case and spaces count).
//! - The JQL passes the strict parse of `POST /rest/api/3/jql/parse`; an
//!   empty query is accepted.
//! - A project and a role named to share with, or to edit, exist.
//! - A group share or editor is one of the caller's own groups.
//! - A role share or editor is a role the caller is in, as a user or through
//!   a group.
//! - A user share or editor is a user.
//! - `authenticated` and `global` are not shared along with any other share
//!   target (editors are fine).
//!
//! Two refusals are jiraiya's own, which the create makes too: an editor that
//! is every logged-in user or everyone, and a role name the project lacks.
//!
//! A refusal is reported only when what was read settles it. A check that
//! cannot be made is listed in the plan's `not_checked` instead, as is a
//! missing "Share dashboards and filters" permission: Atlassian's reference
//! requires it to share an existing filter, and a create without it was not
//! tried. Server and Data Center get only the name's form, the credentials and
//! the JQL checked.

use anyhow::{bail, Result};
use serde::Deserialize;

use crate::atlassian::auth::AuthMode;
use crate::atlassian::client::{AtlassianClient, PlannedRequest};
use crate::atlassian::error::AtlassianError;
use crate::atlassian::jira_filter::{FilterListScope, NewFilter};
use crate::atlassian::jira_filter_share::{FilterShareSpec, ResolvedShare, ShareResolver};
use crate::atlassian::jira_permissions::JiraPermissionTarget;
use crate::atlassian::request_url::query_value;

/// The longest filter name Jira takes, in UTF-16 code units.
const MAX_FILTER_NAME_UNITS: usize = 255;

/// The global permission Jira requires of whoever shares a filter.
const SHARE_PERMISSION: &str = "CREATE_SHARED_OBJECTS";

/// The request a filter create would send, and what could not be checked
/// about it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FilterCreatePlan {
    /// The `POST` that would create the filter.
    pub request: PlannedRequest,
    /// Jira's warnings about the JQL, which do not stop the create.
    pub warnings: Vec<String>,
    /// What Jira may still refuse the filter for, each a phrase that says why
    /// it was not checked.
    pub not_checked: Vec<String>,
}

/// What the checks have found so far.
#[derive(Default)]
struct Findings {
    refusals: Vec<String>,
    warnings: Vec<String>,
    not_checked: Vec<String>,
}

impl Findings {
    fn refuse(&mut self, why: impl Into<String>) {
        self.refusals.push(why.into());
    }

    fn unchecked(&mut self, what: impl Into<String>) {
        self.not_checked.push(what.into());
    }

    /// Refuses for `err`, which the create would fail with, as one reason
    /// among several: without its final full stop.
    fn refuse_error(&mut self, err: &anyhow::Error) {
        self.refuse(format!("{err:#}").trim_end_matches('.'));
    }
}

/// The wire shape of `GET /rest/api/3/myself?expand=groups`.
#[derive(Deserialize)]
struct Myself {
    #[serde(rename = "accountId")]
    account_id: String,
    #[serde(default)]
    groups: Option<MyGroups>,
}

/// The caller's groups.
#[derive(Deserialize)]
struct MyGroups {
    /// How many there are; `items` can hold fewer.
    #[serde(default)]
    size: usize,
    #[serde(default)]
    items: Vec<MyGroup>,
}

/// One of the caller's groups.
#[derive(Deserialize)]
struct MyGroup {
    #[serde(default)]
    name: String,
    #[serde(rename = "groupId", default)]
    group_id: Option<String>,
}

impl Myself {
    /// Whether the caller is in the group with `name` (in any case, as Jira
    /// matches them) or `id`: `None` when the groups read are not all of them.
    fn is_in(&self, name: Option<&str>, id: Option<&str>) -> Option<bool> {
        let groups = self.groups.as_ref()?;
        let found = groups.items.iter().any(|g| {
            name.is_some_and(|name| g.name.to_lowercase() == name.to_lowercase())
                || id.is_some_and(|id| g.group_id.as_deref() == Some(id))
        });
        match found {
            true => Some(true),
            false if groups.items.len() < groups.size => None,
            false => Some(false),
        }
    }
}

/// The checks of a name that need nothing read.
fn check_name_form(name: &str, found: &mut Findings) {
    if name.trim().is_empty() {
        found.refuse("the name is blank");
    }
    let units = name.encode_utf16().count();
    if units > MAX_FILTER_NAME_UNITS {
        found.refuse(format!(
            "the name is {units} characters long; the most Jira takes is \
             {MAX_FILTER_NAME_UNITS}"
        ));
    }
}

/// Jira refuses a share with every logged-in user or everyone alongside any
/// other share. Editors are not counted: Jira takes them with either.
fn check_share_combination(shares: &[FilterShareSpec], found: &mut Findings) {
    for (spec, flag) in [
        (FilterShareSpec::Authenticated, "authenticated"),
        (FilterShareSpec::Global, "global"),
    ] {
        if shares.contains(&spec) && shares.iter().any(|other| *other != spec) {
            found.refuse(format!(
                "`{flag}` cannot be shared along with other targets"
            ));
        }
    }
}

/// jiraiya gives edit rights to no one as broad as every logged-in user or
/// everyone, so a create with such an editor fails.
fn check_editors(editors: &[FilterShareSpec], found: &mut Findings) {
    if let Some(err) = editors.iter().find_map(|spec| spec.ensure_editor().err()) {
        found.refuse_error(&err);
    }
}

/// True when `err` is Jira's answer with HTTP `status`.
fn is_status(err: &anyhow::Error, status: u16) -> bool {
    matches!(
        err.downcast_ref::<AtlassianError>(),
        Some(AtlassianError::ApiRequestFailed { status: s, .. }) if *s == status
    )
}

impl AtlassianClient {
    /// The request that would create `new`, after reading what Jira would
    /// check. Writes nothing.
    ///
    /// # Errors
    ///
    /// As [`Self::create_filter`] fails before it posts (an unknown project or
    /// role name, a list of shares on Server/Data Center), when Jira would
    /// refuse the filter, or when it does not accept the credentials.
    pub(crate) async fn plan_filter_create(&self, new: &NewFilter<'_>) -> Result<FilterCreatePlan> {
        let mut resolver = ShareResolver::new(self);
        let mut targets: Vec<&FilterShareSpec> = Vec::new();
        for spec in new.shares.iter().chain(new.editors) {
            if !targets.contains(&spec) {
                targets.push(spec);
            }
        }
        if !targets.is_empty() {
            resolver.require_share_lists()?;
        }

        let mut found = Findings::default();
        check_name_form(new.name, &mut found);
        check_share_combination(new.shares, &mut found);
        check_editors(new.editors, &mut found);
        self.check_name_is_free(new.name, &mut found).await?;
        self.check_filter_jql(new.jql, &mut found).await?;
        if !targets.is_empty() {
            self.check_may_share(&mut found).await;
            self.check_share_targets(&mut resolver, &targets, &mut found)
                .await?;
        }

        match found.refusals.as_slice() {
            [] => {}
            [why] => bail!("Jira would refuse to create filter {:?}: {why}.", new.name),
            several => bail!(
                "Jira would refuse to create filter {:?}:\n- {}",
                new.name,
                several.join("\n- ")
            ),
        }
        let body = self.filter_create_body(&mut resolver, new).await?;
        Ok(FilterCreatePlan {
            request: PlannedRequest {
                method: "POST",
                url: self.jira_api_url("filter"),
                body: Some(body),
            },
            warnings: found.warnings,
            not_checked: found.not_checked,
        })
    }

    /// Reads the caller, to see that Jira accepts the credentials.
    async fn check_credentials(&self) -> Result<()> {
        let response = self.get_json(&self.jira_api_url("myself")).await?;
        Self::ensure_success(response).await?;
        Ok(())
    }

    /// Looks for `name` among the caller's filters. On Server and Data Center,
    /// which list only favourites, it checks the credentials instead, as
    /// nothing else may be read there.
    async fn check_name_is_free(&self, name: &str, found: &mut Findings) -> Result<()> {
        const WHAT: &str = "whether you already have a filter with this name";
        if self.auth_mode() == AuthMode::Bearer {
            found.unchecked(format!(
                "{WHAT} (jiraiya cannot list your filters on Server/Data Center)"
            ));
            match self.check_credentials().await {
                Ok(()) => {}
                Err(err) if is_status(&err, 401) => return Err(err),
                Err(err) => {
                    found.unchecked(format!("whether Jira accepts your credentials ({err:#})"));
                }
            }
            return Ok(());
        }
        match self.get_filters(&FilterListScope::Mine, 0).await {
            Ok(mine) => {
                if let Some(taken) = mine.filters.iter().find(|f| f.name == name) {
                    found.refuse(format!(
                        "you already have a filter with this name (id: {})",
                        taken.id
                    ));
                }
            }
            Err(err) if is_status(&err, 401) => return Err(err),
            Err(err) => found.unchecked(format!("{WHAT} ({err:#})")),
        }
        Ok(())
    }

    /// Checks `jql` with Jira Cloud's parser. Server and Data Center have
    /// none, but their search validates what it is given. Refused credentials
    /// are an error.
    async fn check_filter_jql(&self, jql: &str, found: &mut Findings) -> Result<()> {
        // Jira saves a filter with an empty query.
        if jql.trim().is_empty() {
            return Ok(());
        }
        let server = self.auth_mode() == AuthMode::Bearer;
        let checked = if server {
            self.count_issues(jql).await.map(|_| Vec::new())
        } else {
            self.check_jql(jql).await.map(|check| {
                found.warnings.extend(check.warnings);
                check.errors
            })
        };
        let errors = match checked {
            Ok(errors) => errors,
            Err(err) if is_status(&err, 401) => return Err(err),
            // Server and Data Center answer a search of a bad query this way.
            Err(err) if server && is_status(&err, 400) => vec![format!("{err:#}")],
            Err(err) => {
                found.unchecked(format!("the JQL query ({err:#})"));
                return Ok(());
            }
        };
        if !errors.is_empty() {
            found.refuse(format!("the JQL query: {}", errors.join("; ")));
        }
        Ok(())
    }

    /// Checks what Jira requires of the caller to share with, or give edit
    /// rights to, each target.
    async fn check_share_targets(
        &self,
        resolver: &mut ShareResolver<'_>,
        targets: &[&FilterShareSpec],
        found: &mut Findings,
    ) -> Result<()> {
        // Read once, and only for the targets that depend on who the caller is.
        let mut myself: Option<Result<Myself, String>> = None;
        for &spec in targets {
            if let FilterShareSpec::Project { project, .. } = spec {
                match resolver.read_project(project).await {
                    Ok(()) => {}
                    Err(err) if is_status(&err, 404) => {
                        found.refuse(format!(
                            "{}: there is no such project (or none you may see)",
                            spec.describe()
                        ));
                        continue;
                    }
                    Err(err) => return Err(err),
                }
            }
            // The project is read, so what fails now is the target itself.
            let resolved = match resolver.resolve(spec).await {
                Ok(resolved) => resolved,
                Err(err) => {
                    found.refuse_error(&err);
                    continue;
                }
            };
            let needs_me = matches!(
                resolved,
                ResolvedShare::Group(_) | ResolvedShare::GroupId(_) | ResolvedShare::Role { .. }
            );
            if needs_me && myself.is_none() {
                myself = Some(self.myself_with_groups().await);
            }
            let me = match &myself {
                Some(Ok(me)) => Ok(me),
                Some(Err(why)) => Err(why.as_str()),
                None => Err("your account was not read"),
            };
            match &resolved {
                ResolvedShare::Group(name) => {
                    check_group(me, spec, Some(name), None, found);
                }
                ResolvedShare::GroupId(id) => {
                    check_group(me, spec, None, Some(id), found);
                }
                ResolvedShare::Role {
                    project_id,
                    role_id,
                } => {
                    let has_role = match spec {
                        FilterShareSpec::Project { project, .. } => {
                            resolver.has_role(project, role_id)
                        }
                        _ => None,
                    };
                    match has_role {
                        Some(true) => {
                            self.check_in_role(me, spec, project_id, role_id, found)
                                .await;
                        }
                        Some(false) => found
                            .refuse(format!("{}: the project has no such role", spec.describe())),
                        None => found.unchecked(format!(
                            "whether {} exists and you are in it (Jira listed none of the \
                             project's roles)",
                            spec.describe()
                        )),
                    }
                }
                ResolvedShare::User(account_id) => {
                    self.check_user(account_id, found).await;
                }
                ResolvedShare::Global => found.unchecked(
                    "whether the site lets you share with everyone (public sharing can be turned \
                     off)",
                ),
                ResolvedShare::Project(_)
                | ResolvedShare::UserKey(_)
                | ResolvedShare::Authenticated => {}
            }
        }
        Ok(())
    }

    /// Looks for the permission Jira requires to share a filter. Its absence
    /// is not a refusal: a create without it was not tried.
    async fn check_may_share(&self, found: &mut Findings) {
        const WHAT: &str = "whether you may share filters";
        let wanted = [SHARE_PERMISSION.to_string()];
        match self
            .get_my_permissions(&JiraPermissionTarget::Global, &wanted)
            .await
        {
            Ok(check) => match check.permissions.first() {
                Some(permission) if permission.have_permission => {}
                Some(_) => found.unchecked(
                    "whether Jira lets you set shares or editors: you lack the \"Share \
                     dashboards and filters\" global permission, which it requires to share an \
                     existing filter",
                ),
                None => found.unchecked(format!("{WHAT} (Jira did not say)")),
            },
            Err(err) => found.unchecked(format!("{WHAT} ({err:#})")),
        }
    }

    /// The caller's account ID and groups, or why they cannot be read.
    async fn myself_with_groups(&self) -> Result<Myself, String> {
        let url = self.jira_api_url("myself?expand=groups");
        let read = async {
            let response = self.get_json(&url).await?;
            Self::parse_json::<Myself>(
                Self::ensure_success(response).await?,
                "Failed to parse myself response",
            )
            .await
        };
        read.await.map_err(|err: anyhow::Error| format!("{err:#}"))
    }

    /// Jira shares with a role only those in it, as a user or through a group.
    async fn check_in_role(
        &self,
        me: Result<&Myself, &str>,
        spec: &FilterShareSpec,
        project_id: &str,
        role_id: &str,
        found: &mut Findings,
    ) {
        let what = format!(
            "whether you are in the role of {}, which Jira requires",
            spec.describe()
        );
        let me = match me {
            Ok(me) => me,
            Err(why) => return found.unchecked(format!("{what} ({why})")),
        };
        let Ok(role_id) = role_id.parse::<u64>() else {
            return found.unchecked(what);
        };
        let role = match self.get_project_role(project_id, role_id, false).await {
            Ok(role) => role,
            Err(err) => return found.unchecked(format!("{what} ({err:#})")),
        };
        let mut unsure = false;
        for actor in &role.actors {
            if actor.account_id.as_deref() == Some(me.account_id.as_str()) {
                return;
            }
            if actor.group_name.is_none() && actor.group_id.is_none() {
                continue;
            }
            match me.is_in(actor.group_name.as_deref(), actor.group_id.as_deref()) {
                Some(true) => return,
                Some(false) => {}
                None => unsure = true,
            }
        }
        if unsure {
            found.unchecked(format!("{what} (Jira did not list all your groups)"));
        } else {
            found.refuse(format!(
                "{}: you are not in that role, and Jira shares with a role only those in it",
                spec.describe()
            ));
        }
    }

    /// Checks a user to share with exists.
    async fn check_user(&self, account_id: &str, found: &mut Findings) {
        let url = format!(
            "{}?accountId={}",
            self.jira_api_url("user"),
            query_value(account_id)
        );
        let read = async {
            let response = self.get_json(&url).await?;
            Self::ensure_success(response).await.map(drop)
        };
        match read.await {
            Ok(()) => {}
            Err(err) if is_status(&err, 404) => found.refuse(format!(
                "user {account_id}: Jira found no such user (or none you may see)"
            )),
            Err(err) => found.unchecked(format!("whether user {account_id} exists ({err:#})")),
        }
    }
}

/// Jira shares with a group only those in it.
fn check_group(
    me: Result<&Myself, &str>,
    spec: &FilterShareSpec,
    name: Option<&str>,
    id: Option<&str>,
    found: &mut Findings,
) {
    let what = format!(
        "whether you are in {}, which Jira requires",
        spec.describe()
    );
    match me.map(|me| me.is_in(name, id)) {
        Ok(Some(true)) => {}
        Ok(Some(false)) => found.refuse(format!(
            "{}: you are not in that group (or there is no such group), and Jira shares only \
             with your own groups",
            spec.describe()
        )),
        Ok(None) => found.unchecked(format!("{what} (Jira did not list all your groups)")),
        Err(why) => found.unchecked(format!("{what} ({why})")),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const ME: &str = "0000000000000000000000aa";
    const OTHER: &str = "0000000000000000000000bb";

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap()
    }

    fn server_dc_client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::from_credentials(&crate::atlassian::auth::AtlassianCredentials {
            instance_url: server.uri(),
            auth: crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        })
        .unwrap()
    }

    fn filter<'a>(
        name: &'a str,
        shares: &'a [FilterShareSpec],
        editors: &'a [FilterShareSpec],
    ) -> NewFilter<'a> {
        NewFilter {
            name,
            jql: "type = Bug",
            description: None,
            favourite: false,
            shares,
            editors,
        }
    }

    fn specs(specs: &[&str]) -> Vec<FilterShareSpec> {
        specs.iter().map(|s| s.parse().unwrap()).collect()
    }

    async fn mount_get(server: &MockServer, at: &str, status: u16, body: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(server)
            .await;
    }

    /// The caller owns one filter, `Taken`.
    async fn mount_mine(server: &MockServer) {
        mount_get(
            server,
            "/rest/api/3/filter/my",
            200,
            serde_json::json!([{"id": "7", "name": "Taken"}]),
        )
        .await;
    }

    async fn mount_parse(server: &MockServer, errors: &[&str], warnings: &[&str]) {
        for (validation, errors, warnings) in
            [("strict", errors, &[][..]), ("warn", &[][..], warnings)]
        {
            Mock::given(method("POST"))
                .and(path("/rest/api/3/jql/parse"))
                .and(query_param("validation", validation))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "queries": [{"errors": errors, "warnings": warnings}]
                })))
                .mount(server)
                .await;
        }
    }

    /// The reads of a share: the caller, in group `devs` and in role 10100
    /// of `PROJ` as a user, and in role 10102 through the group.
    async fn mount_sharing(server: &MockServer, may_share: bool) {
        mount_get(
            server,
            "/rest/api/3/mypermissions",
            200,
            serde_json::json!({"permissions": {"CREATE_SHARED_OBJECTS": {
                "key": "CREATE_SHARED_OBJECTS",
                "name": "Share dashboards and filters",
                "type": "GLOBAL",
                "havePermission": may_share,
            }}}),
        )
        .await;
        mount_get(
            server,
            "/rest/api/3/project/PROJ",
            200,
            serde_json::json!({"id": "10001", "key": "PROJ", "roles": {
                "Mine": "https://x/rest/api/3/project/10001/role/10100",
                "Theirs": "https://x/rest/api/3/project/10001/role/10101",
                "Ours": "https://x/rest/api/3/project/10001/role/10102",
            }}),
        )
        .await;
        mount_get(
            server,
            "/rest/api/3/myself",
            200,
            serde_json::json!({"accountId": ME, "groups": {
                "size": 1,
                "items": [{"name": "Devs", "groupId": "g-1"}]
            }}),
        )
        .await;
        for (id, actor) in [
            (10100, serde_json::json!({"actorUser": {"accountId": ME}})),
            (
                10101,
                serde_json::json!({"actorUser": {"accountId": OTHER}}),
            ),
            (
                10102,
                serde_json::json!({"actorGroup": {"name": "Devs", "groupId": "g-1"}}),
            ),
        ] {
            let mut actor = actor;
            actor["displayName"] = "x".into();
            actor["type"] = "x".into();
            mount_get(
                server,
                &format!("/rest/api/3/project/10001/role/{id}"),
                200,
                serde_json::json!({"id": id, "name": "r", "actors": [actor]}),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn a_filter_jira_would_take_is_planned_without_writing() {
        let server = MockServer::start().await;
        mount_mine(&server).await;
        mount_parse(&server, &[], &["no such user"]).await;
        mount_sharing(&server, true).await;
        mount_get(&server, "/rest/api/3/user", 200, serde_json::json!({})).await;
        let shares = specs(&[
            "project:PROJ:Mine",
            "project:PROJ:Ours",
            "group:devs",
            "group-id:g-1",
            &format!("user:{OTHER}"),
        ]);
        let editors = specs(&["project:PROJ"]);
        let plan = client(&server)
            .plan_filter_create(&filter("Bugs", &shares, &editors))
            .await
            .unwrap();
        assert_eq!(plan.request.method, "POST");
        assert_eq!(
            plan.request.url,
            format!("{}/rest/api/3/filter", server.uri())
        );
        let body = plan.request.body.unwrap();
        assert_eq!(body["sharePermissions"].as_array().unwrap().len(), 5);
        assert_eq!(body["editPermissions"][0]["project"]["id"], "10001");
        assert_eq!(plan.warnings, ["no such user"]);
        assert_eq!(plan.not_checked, Vec::<String>::new());
        let requests = server.received_requests().await.unwrap();
        assert!(requests
            .iter()
            .all(|r| r.method == wiremock::http::Method::GET
                || r.url.path() == "/rest/api/3/jql/parse"));
    }

    #[tokio::test]
    async fn everything_jira_would_refuse_is_reported_at_once() {
        let server = MockServer::start().await;
        mount_mine(&server).await;
        mount_parse(&server, &["Field 'x' does not exist."], &[]).await;
        mount_sharing(&server, true).await;
        mount_get(
            &server,
            "/rest/api/3/project/NOPE",
            404,
            serde_json::json!({}),
        )
        .await;
        mount_get(&server, "/rest/api/3/user", 404, serde_json::json!({})).await;
        let shares = specs(&[
            "authenticated",
            "global",
            "project:PROJ:Theirs",
            "project:PROJ:999",
            "group:others",
            "group-id:g-2",
            &format!("user:{OTHER}"),
            "project:NOPE",
            "project:NOPE:Developers",
            "project:PROJ:Absent",
            "user:not an id",
        ]);
        let editors = specs(&["authenticated", "global"]);
        let err = client(&server)
            .plan_filter_create(&filter("Taken", &shares, &editors))
            .await
            .unwrap_err()
            .to_string();
        for why in [
            "you already have a filter with this name (id: 7)",
            "`authenticated` cannot be shared along with other targets",
            "`global` cannot be shared along with other targets",
            "the JQL query: Field 'x' does not exist.",
            "Edit permissions go to a project, project role, group or user",
            "project NOPE: there is no such project",
            "project NOPE, role Developers: there is no such project",
            "Project PROJ has no role named \"Absent\"",
            "The user to share with",
            "project PROJ, role Theirs: you are not in that role",
            "project PROJ, role 999: the project has no such role",
            "group others: you are not in that group",
            "group g-2: you are not in that group",
            "Jira found no such user",
        ] {
            assert!(err.contains(why), "{why}: {err}");
        }
        assert!(!err.contains(".."), "{err}");
    }

    #[tokio::test]
    async fn a_missing_permission_is_not_checked_rather_than_refused() {
        let server = MockServer::start().await;
        mount_mine(&server).await;
        mount_parse(&server, &[], &[]).await;
        mount_sharing(&server, false).await;
        let shares = specs(&["project:PROJ"]);
        let plan = client(&server)
            .plan_filter_create(&filter("Bugs", &shares, &[]))
            .await
            .unwrap();
        assert_eq!(plan.not_checked.len(), 1);
        assert!(
            plan.not_checked[0].contains("Share dashboards and filters"),
            "{:?}",
            plan.not_checked
        );
    }

    #[tokio::test]
    async fn a_role_id_is_not_checked_when_no_roles_are_listed() {
        for body in [
            serde_json::json!({"id": "10001"}),
            serde_json::json!({"id": "10001", "roles": {}}),
        ] {
            let server = MockServer::start().await;
            mount_mine(&server).await;
            mount_parse(&server, &[], &[]).await;
            mount_sharing(&server, true).await;
            mount_get(&server, "/rest/api/3/project/BARE", 200, body).await;
            let shares = specs(&["project:BARE:10100"]);
            let plan = client(&server)
                .plan_filter_create(&filter("Bugs", &shares, &[]))
                .await
                .unwrap();
            let listed = plan.not_checked.join("\n");
            assert!(
                listed.contains("whether project BARE, role 10100 exists"),
                "{listed}"
            );
        }
    }

    #[tokio::test]
    async fn a_project_that_cannot_be_read_fails_the_dry_run() {
        let server = MockServer::start().await;
        mount_mine(&server).await;
        mount_parse(&server, &[], &[]).await;
        mount_sharing(&server, true).await;
        mount_get(
            &server,
            "/rest/api/3/project/SHUT",
            403,
            serde_json::json!({}),
        )
        .await;
        let shares = specs(&["project:SHUT"]);
        let err = client(&server)
            .plan_filter_create(&filter("Bugs", &shares, &[]))
            .await
            .unwrap_err();
        assert!(is_status(&err, 403), "{err:#}");
    }

    #[tokio::test]
    async fn server_refused_credentials_fail_the_dry_run() {
        for (jql, myself, search) in [("type = Bug", 200, 401), ("", 401, 200)] {
            let server = MockServer::start().await;
            mount_get(&server, "/rest/api/2/myself", myself, serde_json::json!({})).await;
            Mock::given(method("POST"))
                .and(path("/rest/api/2/search"))
                .respond_with(ResponseTemplate::new(search).set_body_json(serde_json::json!({})))
                .mount(&server)
                .await;
            let new = NewFilter {
                jql,
                ..filter("Bugs", &[], &[])
            };
            let err = server_dc_client(&server)
                .plan_filter_create(&new)
                .await
                .unwrap_err();
            assert!(is_status(&err, 401), "{jql:?}: {err:#}");
        }
    }

    #[tokio::test]
    async fn server_says_when_the_credentials_could_not_be_checked() {
        let server = MockServer::start().await;
        mount_get(&server, "/rest/api/2/myself", 403, serde_json::json!({})).await;
        let new = NewFilter {
            jql: "",
            ..filter("Bugs", &[], &[])
        };
        let plan = server_dc_client(&server)
            .plan_filter_create(&new)
            .await
            .unwrap();
        let listed = plan.not_checked.join("\n");
        assert!(listed.contains("accepts your credentials ("), "{listed}");
    }

    #[tokio::test]
    async fn a_name_that_is_blank_or_too_long_is_refused() {
        let server = MockServer::start().await;
        mount_mine(&server).await;
        mount_parse(&server, &[], &[]).await;
        // 128 characters, but 256 UTF-16 code units.
        let long = "\u{1F600}".repeat(128);
        for (name, why) in [
            (" ", "the name is blank"),
            (long.as_str(), "the name is 256 characters long"),
        ] {
            let err = client(&server)
                .plan_filter_create(&filter(name, &[], &[]))
                .await
                .unwrap_err();
            assert!(err.to_string().contains(why), "{err}");
        }
        let longest = "a".repeat(MAX_FILTER_NAME_UNITS);
        for name in [longest.as_str(), "taken", "Taken "] {
            client(&server)
                .plan_filter_create(&filter(name, &[], &[]))
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn an_empty_query_and_an_unshared_filter_read_only_the_names() {
        let server = MockServer::start().await;
        mount_mine(&server).await;
        let new = NewFilter {
            jql: "",
            ..filter("Bugs", &[], &[])
        };
        let plan = client(&server).plan_filter_create(&new).await.unwrap();
        assert_eq!(plan.not_checked, Vec::<String>::new());
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn reads_that_fail_are_listed_as_not_checked() {
        let server = MockServer::start().await;
        mount_get(
            &server,
            "/rest/api/3/project/PROJ",
            200,
            serde_json::json!({"id": "10001", "roles": {
                "Mine": "https://x/rest/api/3/project/10001/role/10100"
            }}),
        )
        .await;
        mount_get(&server, "/rest/api/3/user", 403, serde_json::json!({})).await;
        let shares = specs(&[
            "global",
            "project:PROJ:Mine",
            "group:devs",
            &format!("user:{OTHER}"),
        ]);
        // Sharing `global` with others is refused, so it goes on its own.
        let err = client(&server)
            .plan_filter_create(&filter("Bugs", &shares, &[]))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("`global` cannot"), "{err}");

        let plan = client(&server)
            .plan_filter_create(&filter("Bugs", &shares[..1], &shares[1..]))
            .await
            .unwrap();
        let listed = plan.not_checked.join("\n");
        for what in [
            "whether you already have a filter with this name (",
            "the JQL query (",
            "whether you may share filters (",
            "everyone (public sharing can be turned off)",
            "whether you are in the role of project PROJ, role Mine, which Jira requires (",
            "whether you are in group devs, which Jira requires (",
            &format!("whether user {OTHER} exists ("),
        ] {
            assert!(listed.contains(what), "{what}: {listed}");
        }
    }

    #[tokio::test]
    async fn partial_groups_and_an_unreadable_role_are_not_refused() {
        let server = MockServer::start().await;
        mount_get(
            &server,
            "/rest/api/3/myself",
            200,
            serde_json::json!({"accountId": ME, "groups": {"size": 2, "items": []}}),
        )
        .await;
        mount_get(
            &server,
            "/rest/api/3/project/PROJ",
            200,
            serde_json::json!({"id": "10001", "roles": {
                "Grouped": "https://x/rest/api/3/project/10001/role/10100",
                "Hidden": "https://x/rest/api/3/project/10001/role/10101"
            }}),
        )
        .await;
        mount_get(
            &server,
            "/rest/api/3/project/10001/role/10100",
            200,
            serde_json::json!({"id": 10100, "name": "Grouped", "actors": [
                {"displayName": "g", "type": "g", "actorGroup": {"name": "devs"}}
            ]}),
        )
        .await;
        let editors = specs(&["group:devs", "project:PROJ:Grouped", "project:PROJ:Hidden"]);
        let plan = client(&server)
            .plan_filter_create(&filter("Bugs", &[], &editors))
            .await
            .unwrap();
        let listed = plan.not_checked.join("\n");
        for what in [
            "in group devs, which Jira requires (Jira did not list all your groups)",
            "role Grouped, which Jira requires (Jira did not list all your groups)",
            "role Hidden, which Jira requires (",
        ] {
            assert!(listed.contains(what), "{what}: {listed}");
        }
    }

    #[tokio::test]
    async fn refused_credentials_fail_the_dry_run() {
        let server = MockServer::start().await;
        mount_get(&server, "/rest/api/3/filter/my", 401, serde_json::json!({})).await;
        let err = client(&server)
            .plan_filter_create(&filter("Bugs", &[], &[]))
            .await
            .unwrap_err();
        assert!(is_status(&err, 401), "{err:#}");
    }

    #[tokio::test]
    async fn server_checks_the_query_by_searching_and_says_names_are_unchecked() {
        for (status, body, expected) in [
            (200, serde_json::json!({"total": 0, "issues": []}), None),
            (
                400,
                serde_json::json!({"errorMessages": ["bad"]}),
                Some(true),
            ),
            (500, serde_json::json!({}), Some(false)),
        ] {
            let server = MockServer::start().await;
            mount_get(&server, "/rest/api/2/myself", 200, serde_json::json!({})).await;
            Mock::given(method("POST"))
                .and(path("/rest/api/2/search"))
                .and(body_json(
                    serde_json::json!({"jql": "type = Bug", "maxResults": 0}),
                ))
                .respond_with(ResponseTemplate::new(status).set_body_json(body))
                .mount(&server)
                .await;
            let result = server_dc_client(&server)
                .plan_filter_create(&filter("Bugs", &[], &[]))
                .await;
            if expected == Some(true) {
                let err = result.unwrap_err().to_string();
                assert!(err.contains("the JQL query: "), "{err}");
                continue;
            }
            let plan = result.unwrap();
            assert!(plan.request.url.ends_with("/rest/api/2/filter"));
            let listed = plan.not_checked.join("\n");
            assert!(listed.contains("Server/Data Center"), "{listed}");
            assert_eq!(listed.contains("the JQL query ("), expected.is_some());
        }
    }

    #[tokio::test]
    async fn server_refuses_share_lists_before_any_check() {
        let server = MockServer::start().await;
        let shares = specs(&["authenticated"]);
        server_dc_client(&server)
            .plan_filter_create(&filter("Bugs", &shares, &[]))
            .await
            .unwrap_err();
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
