//! Creating and updating a Jira project component, with its lead and default
//! assignee: `POST /rest/api/3/component` and
//! `PUT /rest/api/3/component/{id}`.
//!
//! The lead is named by account ID on Jira Cloud (`leadAccountId`) and by user
//! name on Server and Data Center (`leadUserName`), or as `me`, the current
//! user. An update removes it by sending an empty string.
//!
//! Jira Cloud answers a create or update naming a lead it does not know with
//! HTTP 400, and still saves the rest of it: the component is created, or
//! renamed. So a lead is looked up before it is sent, and a refusal that Jira
//! makes for the lead all the same says what may have been saved.
//!
//! The assignee type (`assigneeType`) says whom Jira nominally gives a new
//! issue of the component. Jira keeps a type it cannot apply, such as the
//! component lead of a component with none, and reports the one it applies
//! instead as `realAssigneeType`, so a write that touches either is warned of
//! such a fallback.

use anyhow::{bail, Context, Result};

use crate::atlassian::account_id::ACCOUNT_ID_FORMS;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::error::AtlassianError;
use crate::atlassian::jira_deployment::JiraUserId;
use crate::atlassian::jira_types::{
    JiraComponent, JiraComponentAssigneeType, JiraComponentEdit, JiraComponentEntry,
    JiraComponentLeadChange, JiraNewComponent,
};
use crate::atlassian::unconfirmed_create::Create;
use crate::atlassian::warnings;

impl AtlassianClient {
    /// Creates a component on a JIRA project, with Jira's default lead (none)
    /// and assignee type. See [`Self::create_component_with`].
    pub async fn create_component(
        &self,
        project_key: &str,
        name: &str,
        description: Option<&str>,
    ) -> Result<JiraComponent> {
        let new = JiraNewComponent {
            name,
            description,
            ..JiraNewComponent::default()
        };
        self.create_component_with(project_key, &new).await
    }

    /// Creates a component on a JIRA project.
    ///
    /// `POST /rest/api/3/component`. A lead of `me` is looked up first. Once
    /// the component exists, an answer that does not show the lead or
    /// assignee type asked for is reported as a warning, not an error, so that
    /// the create is not run again; so is an assignee type Jira cannot apply.
    ///
    /// # Errors
    ///
    /// When [`Self::resolve_component_lead`] refuses the lead, or the create
    /// fails.
    pub async fn create_component_with(
        &self,
        project_key: &str,
        new: &JiraNewComponent<'_>,
    ) -> Result<JiraComponent> {
        let url = self.jira_api_url("component");
        let name = new.name;
        let mut body = serde_json::json!({ "project": project_key, "name": name });
        if let Some(d) = new.description {
            body["description"] = d.into();
        }
        let lead = match new.lead {
            Some(who) => Some(self.resolve_component_lead(who).await?),
            None => None,
        };
        if let Some(lead) = &lead {
            body[component_lead_key(self.jira_user_id())] = lead.as_str().into();
        }
        if let Some(assignee_type) = new.assignee_type {
            body["assigneeType"] = assignee_type.as_str().into();
        }
        let create = Create::new(
            format!("The component {name:?} may have been created in project {project_key}"),
            format!(
                "with `jira component list --project {project_key}` (MCP: `jira_component_list`)"
            ),
        );
        let response = self.post_create(&url, &body, &create).await?;
        let response =
            Self::ensure_created(response, &create)
                .await
                .map_err(|error| match lead {
                    Some(_) if refuses_the_lead(&error) => error.context(format!(
                        "Jira refused the component lead, but may have created the component \
                     {name:?} in project {project_key} without it; check with `jira component \
                     list --project {project_key}` (MCP: `jira_component_list`)"
                    )),
                    _ => error,
                })?;
        let entry: JiraComponentEntry = Self::parse_created(
            response,
            "Failed to parse component create response",
            &create,
        )
        .await?;
        let component = JiraComponent::from(entry);

        if lead.is_some() || new.assignee_type.is_some() {
            let lead = lead
                .as_deref()
                .map_or(JiraComponentLeadChange::Keep, JiraComponentLeadChange::Set);
            let missing = unshown(self.jira_user_id(), &component, lead, new.assignee_type);
            if !missing.is_empty() {
                warnings::report(format!(
                    "Jira created component {id} but its answer does not show {missing}; check \
                     with `jira component list --project {project_key}` (MCP: \
                     `jira_component_list`), and set it with `jira component update {id}` (MCP: \
                     `jira_component_update`)",
                    id = component.id,
                    missing = missing.join(" or "),
                ));
            }
            report_assignee_fallback(&component);
        }
        Ok(component)
    }

    /// Updates a JIRA component's name and/or description. To change its lead
    /// or assignee type, use [`Self::edit_component`].
    pub async fn update_component(
        &self,
        component_id: &str,
        name: Option<&str>,
        description: Option<&str>,
    ) -> Result<()> {
        let edit = JiraComponentEdit {
            name,
            description,
            ..JiraComponentEdit::default()
        };
        self.edit_component(component_id, &edit).await
    }

    /// Makes the changes of `edit` to a component, in one
    /// `PUT /rest/api/3/component/{id}` with only what `edit` changes.
    ///
    /// When the lead or assignee type is changed, the component Jira answers
    /// with is read: an answer that does not show the change, or cannot be
    /// read, is an error, and an assignee type Jira cannot apply is reported
    /// as a warning.
    ///
    /// # Errors
    ///
    /// When the ID or [`Self::resolve_component_lead`] is refused, the update
    /// fails, or its answer does not confirm it.
    pub async fn edit_component(
        &self,
        component_id: &str,
        edit: &JiraComponentEdit<'_>,
    ) -> Result<()> {
        let url = self.component_url(component_id)?;
        let mut body = serde_json::Map::new();
        if let Some(n) = edit.name {
            body.insert("name".to_string(), n.into());
        }
        if let Some(d) = edit.description {
            body.insert("description".to_string(), d.into());
        }
        let resolved;
        let lead = match edit.lead {
            JiraComponentLeadChange::Set(who) => {
                resolved = self.resolve_component_lead(who).await?;
                JiraComponentLeadChange::Set(&resolved)
            }
            other => other,
        };
        let sent = match lead {
            JiraComponentLeadChange::Keep => None,
            JiraComponentLeadChange::Set(id) => Some(id),
            JiraComponentLeadChange::Clear => Some(""),
        };
        if let Some(id) = sent {
            body.insert(
                component_lead_key(self.jira_user_id()).to_string(),
                id.into(),
            );
        }
        if let Some(assignee_type) = edit.assignee_type {
            body.insert("assigneeType".to_string(), assignee_type.as_str().into());
        }
        let response = self
            .put_json(&url, &serde_json::Value::Object(body))
            .await?;
        let others =
            edit.name.is_some() || edit.description.is_some() || edit.assignee_type.is_some();
        let response = Self::ensure_success(response).await.map_err(|error| {
            if sent.is_some() && others && refuses_the_lead(&error) {
                error.context(format!(
                    "Jira refused the component lead, but may have saved the rest of the update \
                     of component {component_id}; check with `jira component list --project \
                     <KEY>` (MCP: `jira_component_list`)"
                ))
            } else {
                error
            }
        })?;
        if lead == JiraComponentLeadChange::Keep && edit.assignee_type.is_none() {
            return Ok(());
        }
        let entry: JiraComponentEntry = response.json().await.with_context(|| {
            format!(
                "Jira accepted the update of component {component_id}, but its answer could not \
                 be read, so check the component with `jira component list \
                 --project <KEY>` (MCP: `jira_component_list`)"
            )
        })?;
        let component = JiraComponent::from(entry);
        let missing = unshown(self.jira_user_id(), &component, lead, edit.assignee_type);
        if !missing.is_empty() {
            bail!(
                "Jira accepted the update of component {component_id} but its answer does not \
                 show {}",
                missing.join(" or ")
            );
        }
        report_assignee_fallback(&component);
        Ok(())
    }

    /// What names `who` as a component's lead in a request: `me` (in any
    /// case) is looked up as the current user; anything else is sent as
    /// written, once it can name a user (an account ID on Jira Cloud, a user
    /// name on Server and Data Center) and a lookup of it does not say that
    /// there is no such user.
    ///
    /// # Errors
    ///
    /// When `who` is empty or, on Cloud, not an account ID, Jira has no such
    /// user, the credentials are rejected, or a lookup cannot be made.
    pub async fn resolve_component_lead(&self, who: &str) -> Result<String> {
        let who = who.trim();
        let kind = self.jira_user_id();
        if who.is_empty() {
            let wanted = match kind {
                JiraUserId::AccountId => "an account ID",
                JiraUserId::UserName => "a user name",
            };
            bail!(
                "The component lead is empty: give {wanted} or `me`. To remove a component's \
                 lead, pass `--clear-lead` to `jira component update` (MCP: `clear_lead: true`)."
            );
        }
        if who.eq_ignore_ascii_case("me") {
            let me = self.get_myself().await?;
            let id = match kind {
                JiraUserId::AccountId => Some(me.account_id),
                JiraUserId::UserName => me.name,
            };
            return id.filter(|id| !id.is_empty()).with_context(|| {
                format!(
                    "Jira did not give the current user's {}, so `me` cannot be the lead",
                    kind.noun()
                )
            });
        }
        if !self.could_name_a_user(who) {
            bail!(
                "The component lead {who:?} is not an account ID or `me`: {ACCOUNT_ID_FORMS}. \
                 `jira user search` (MCP: `jira_user_search`) finds a user's."
            );
        }
        self.require_known_lead(who).await?;
        Ok(who.to_string())
    }

    /// Fails when a lookup of the user `id` names finds no such user. A
    /// lookup that does not say, such as a refusal to let the caller look
    /// users up, leaves the write to Jira.
    async fn require_known_lead(&self, id: &str) -> Result<()> {
        let exists = self
            .jira_account_exists(id)
            .await
            .context("Failed to look up the component lead, so nothing was changed")?;
        if exists == Some(false) {
            bail!(
                "Jira has no user with the {noun} {id:?} that you can see, so nothing was \
                 changed. `jira user search` (MCP: `jira_user_search`) finds users.",
                noun = self.jira_user_id().noun()
            );
        }
        Ok(())
    }
}

/// Whether Jira refused a component write because of its lead.
fn refuses_the_lead(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<AtlassianError>(),
        Some(AtlassianError::ApiRequestFailed { status: 400, body })
            if ["componentLead", "leadAccountId", "leadUserName"]
                .iter()
                .any(|field| body.contains(field))
    )
}

/// The request field that names a component's lead.
const fn component_lead_key(kind: JiraUserId) -> &'static str {
    match kind {
        JiraUserId::AccountId => "leadAccountId",
        JiraUserId::UserName => "leadUserName",
    }
}

/// What a write asked of a component's lead and assignee type that the
/// component Jira answered with does not show, each in words.
fn unshown(
    kind: JiraUserId,
    component: &JiraComponent,
    lead: JiraComponentLeadChange<'_>,
    assignee_type: Option<JiraComponentAssigneeType>,
) -> Vec<String> {
    let shown = match kind {
        JiraUserId::AccountId => component.lead_account_id.as_deref(),
        JiraUserId::UserName => component.lead_user_name.as_deref(),
    };
    let mut missing = Vec::new();
    match lead {
        JiraComponentLeadChange::Set(id) if !shown.is_some_and(|s| kind.matches(s, id)) => {
            missing.push("the new lead".to_string());
        }
        JiraComponentLeadChange::Clear if shown.is_some() => {
            missing.push("the lead removed".to_string());
        }
        _ => {}
    }
    if let Some(wanted) = assignee_type {
        if component.assignee_type.as_deref() != Some(wanted.as_str()) {
            missing.push(format!("the assignee type {}", wanted.as_str()));
        }
    }
    missing
}

/// Warns when Jira keeps the component's assignee type but applies another.
fn report_assignee_fallback(component: &JiraComponent) {
    if let Some(real) = component.assignee_fallback() {
        warnings::report(format!(
            "Jira cannot apply the assignee type {kept} of component {id} (a component lead who \
             is missing or cannot be assigned issues, say), so it applies {real} to new issues",
            kept = component.assignee_type.as_deref().unwrap_or_default(),
            id = component.id,
        ));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::{json, Value};
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::auth::AtlassianAuth;

    const ALICE: &str = "123456:00000000-0000-0000-0000-00000000000a";
    const BOB: &str = "123456:00000000-0000-0000-0000-00000000000b";

    fn cloud(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap()
    }

    fn data_center(server: &MockServer) -> AtlassianClient {
        AtlassianClient::with_auth(
            &server.uri(),
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    /// A component 10000 with `extra` among its fields.
    fn component(extra: Value) -> Value {
        let mut component = json!({"id": "10000", "name": "Backend"});
        for (key, value) in extra.as_object().unwrap() {
            component[key] = value.clone();
        }
        component
    }

    /// Mounts a write of `verb` to `at` sending `body`, answered with `answer`
    /// and expected once.
    async fn mount_write(
        server: &MockServer,
        verb: &str,
        at: &str,
        body: Value,
        answer: ResponseTemplate,
    ) {
        Mock::given(method(verb))
            .and(path(at))
            .and(body_json(body))
            .respond_with(answer)
            .expect(1)
            .mount(server)
            .await;
    }

    fn ok(body: Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(body)
    }

    async fn mount_myself(server: &MockServer, at: &str, me: Value) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ok(me))
            .expect(1)
            .mount(server)
            .await;
    }

    /// A server of Jira Cloud that knows the users `ALICE` and `BOB`.
    async fn server_with_users() -> MockServer {
        let server = MockServer::start().await;
        for id in [ALICE, BOB] {
            Mock::given(method("GET"))
                .and(path("/rest/api/3/user"))
                .and(query_param("accountId", id))
                .respond_with(ok(json!({"accountId": id})))
                .mount(&server)
                .await;
        }
        server
    }

    /// What Jira Cloud answers a write naming a lead it does not know.
    fn lead_refusal() -> ResponseTemplate {
        ResponseTemplate::new(400).set_body_json(json!({
            "errorMessages": [],
            "errors": {"componentLead": "The user does not exist."},
        }))
    }

    /// Runs `future`, returning its result and the warnings it reported.
    async fn warned<T>(future: impl std::future::Future<Output = T>) -> (T, Vec<String>) {
        warnings::collect(future).await
    }

    fn lead_edit(lead: JiraComponentLeadChange<'_>) -> JiraComponentEdit<'_> {
        JiraComponentEdit {
            lead,
            ..JiraComponentEdit::default()
        }
    }

    #[tokio::test]
    async fn create_sends_the_lead_and_assignee_type() {
        let server = server_with_users().await;
        mount_write(
            &server,
            "POST",
            "/rest/api/3/component",
            json!({
                "project": "PROJ", "name": "Backend",
                "leadAccountId": ALICE, "assigneeType": "COMPONENT_LEAD",
            }),
            ResponseTemplate::new(201).set_body_json(component(json!({
                "lead": {"accountId": ALICE, "displayName": "Alice"},
                "assigneeType": "COMPONENT_LEAD",
                "realAssigneeType": "COMPONENT_LEAD",
            }))),
        )
        .await;
        let new = JiraNewComponent {
            name: "Backend",
            lead: Some(ALICE),
            assignee_type: Some(JiraComponentAssigneeType::ComponentLead),
            ..JiraNewComponent::default()
        };
        let (created, warnings) = warned(cloud(&server).create_component_with("PROJ", &new)).await;
        let created = created.unwrap();
        assert_eq!(created.lead.as_deref(), Some("Alice"));
        assert_eq!(created.lead_account_id.as_deref(), Some(ALICE));
        assert_eq!(created.lead_user_name, None);
        assert_eq!(created.assignee_type.as_deref(), Some("COMPONENT_LEAD"));
        assert_eq!(created.assignee_fallback(), None);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[tokio::test]
    async fn create_warns_of_what_the_answer_does_not_show() {
        let server = server_with_users().await;
        mount_write(
            &server,
            "POST",
            "/rest/api/3/component",
            json!({
                "project": "PROJ", "name": "Backend",
                "leadAccountId": ALICE, "assigneeType": "UNASSIGNED",
            }),
            ResponseTemplate::new(201).set_body_json(component(json!({}))),
        )
        .await;
        let new = JiraNewComponent {
            name: "Backend",
            lead: Some(ALICE),
            assignee_type: Some(JiraComponentAssigneeType::Unassigned),
            ..JiraNewComponent::default()
        };
        let (created, warnings) = warned(cloud(&server).create_component_with("PROJ", &new)).await;
        assert_eq!(created.unwrap().id, "10000");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with(
                "Jira created component 10000 but its answer does not show the new lead or the \
                 assignee type UNASSIGNED; check with `jira component list --project PROJ`"
            ),
            "{}",
            warnings[0]
        );
    }

    #[tokio::test]
    async fn create_warns_of_an_assignee_type_jira_cannot_apply() {
        let server = MockServer::start().await;
        mount_write(
            &server,
            "POST",
            "/rest/api/3/component",
            json!({"project": "PROJ", "name": "Backend", "assigneeType": "COMPONENT_LEAD"}),
            ResponseTemplate::new(201).set_body_json(component(json!({
                "assigneeType": "COMPONENT_LEAD",
                "realAssigneeType": "PROJECT_DEFAULT",
            }))),
        )
        .await;
        let new = JiraNewComponent {
            name: "Backend",
            assignee_type: Some(JiraComponentAssigneeType::ComponentLead),
            ..JiraNewComponent::default()
        };
        let (created, warnings) = warned(cloud(&server).create_component_with("PROJ", &new)).await;
        assert_eq!(
            created.unwrap().assignee_fallback(),
            Some("PROJECT_DEFAULT")
        );
        assert_eq!(
            warnings,
            [
                "Jira cannot apply the assignee type COMPONENT_LEAD of component 10000 (a \
             component lead who is missing or cannot be assigned issues, say), so it applies \
             PROJECT_DEFAULT to new issues"
            ]
        );
    }

    /// A component that keeps an inapplicable type is not warned of by a write
    /// that touches neither it nor the lead.
    #[tokio::test]
    async fn a_write_of_neither_lead_nor_type_reads_no_more_of_the_answer() {
        let server = MockServer::start().await;
        mount_write(
            &server,
            "POST",
            "/rest/api/3/component",
            json!({"project": "PROJ", "name": "Backend"}),
            ResponseTemplate::new(201).set_body_json(component(json!({
                "assigneeType": "COMPONENT_LEAD",
                "realAssigneeType": "PROJECT_DEFAULT",
            }))),
        )
        .await;
        mount_write(
            &server,
            "PUT",
            "/rest/api/3/component/10000",
            json!({"description": "Server side"}),
            ResponseTemplate::new(200).set_body_string("<html>"),
        )
        .await;
        let client = cloud(&server);
        let (result, warnings) = warned(async {
            client.create_component("PROJ", "Backend", None).await?;
            client
                .update_component("10000", None, Some("Server side"))
                .await
        })
        .await;
        result.unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[tokio::test]
    async fn edit_sets_the_current_user_as_lead() {
        let server = MockServer::start().await;
        mount_myself(
            &server,
            "/rest/api/3/myself",
            json!({"accountId": ALICE, "displayName": "Alice"}),
        )
        .await;
        mount_write(
            &server,
            "PUT",
            "/rest/api/3/component/10000",
            json!({"name": "API", "leadAccountId": ALICE, "assigneeType": "PROJECT_LEAD"}),
            ok(component(json!({
                "lead": {"accountId": ALICE, "displayName": "Alice"},
                "assigneeType": "PROJECT_LEAD",
                "realAssigneeType": "PROJECT_LEAD",
            }))),
        )
        .await;
        let edit = JiraComponentEdit {
            name: Some("API"),
            lead: JiraComponentLeadChange::Set("Me"),
            assignee_type: Some(JiraComponentAssigneeType::ProjectLead),
            ..JiraComponentEdit::default()
        };
        let (result, warnings) = warned(cloud(&server).edit_component("10000", &edit)).await;
        result.unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[tokio::test]
    async fn edit_removes_the_lead_with_an_empty_string_and_warns_of_the_fallback() {
        let server = MockServer::start().await;
        mount_write(
            &server,
            "PUT",
            "/rest/api/3/component/10000",
            json!({"leadAccountId": ""}),
            ok(component(json!({
                "assigneeType": "COMPONENT_LEAD",
                "realAssigneeType": "PROJECT_DEFAULT",
            }))),
        )
        .await;
        let edit = lead_edit(JiraComponentLeadChange::Clear);
        let (result, warnings) = warned(cloud(&server).edit_component("10000", &edit)).await;
        result.unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("COMPONENT_LEAD of component 10000"));
    }

    #[tokio::test]
    async fn edit_fails_when_the_answer_does_not_show_the_change() {
        let kept = json!({
            "lead": {"accountId": BOB, "displayName": "Bob"},
            "assigneeType": "PROJECT_DEFAULT",
        });
        for (edit, body, missing) in [
            (
                lead_edit(JiraComponentLeadChange::Clear),
                json!({"leadAccountId": ""}),
                "the lead removed",
            ),
            (
                lead_edit(JiraComponentLeadChange::Set(ALICE)),
                json!({"leadAccountId": ALICE}),
                "the new lead",
            ),
            (
                JiraComponentEdit {
                    assignee_type: Some(JiraComponentAssigneeType::Unassigned),
                    ..JiraComponentEdit::default()
                },
                json!({"assigneeType": "UNASSIGNED"}),
                "the assignee type UNASSIGNED",
            ),
        ] {
            let server = server_with_users().await;
            mount_write(
                &server,
                "PUT",
                "/rest/api/3/component/10000",
                body,
                ok(component(kept.clone())),
            )
            .await;
            let err = cloud(&server)
                .edit_component("10000", &edit)
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "Jira accepted the update of component 10000 but its answer does not show \
                     {missing}"
                )
            );
        }
    }

    #[tokio::test]
    async fn edit_fails_when_the_answer_cannot_be_read() {
        let server = MockServer::start().await;
        mount_write(
            &server,
            "PUT",
            "/rest/api/3/component/10000",
            json!({"leadAccountId": ""}),
            ResponseTemplate::new(200).set_body_string("<html>"),
        )
        .await;
        let err = cloud(&server)
            .edit_component("10000", &lead_edit(JiraComponentLeadChange::Clear))
            .await
            .unwrap_err();
        assert!(
            err.to_string().starts_with(
                "Jira accepted the update of component 10000, but its answer could not be read"
            ),
            "{err}"
        );
    }

    /// Jira saves the rest of a write it refuses for its lead, so the failure
    /// says so.
    #[tokio::test]
    async fn a_write_refused_for_its_lead_says_what_may_have_been_saved() {
        let server = server_with_users().await;
        mount_write(
            &server,
            "POST",
            "/rest/api/3/component",
            json!({"project": "PROJ", "name": "Backend", "leadAccountId": ALICE}),
            lead_refusal(),
        )
        .await;
        mount_write(
            &server,
            "PUT",
            "/rest/api/3/component/10000",
            json!({"name": "API", "leadAccountId": ALICE}),
            lead_refusal(),
        )
        .await;
        // With nothing else to save, the refusal is all there is to say.
        mount_write(
            &server,
            "PUT",
            "/rest/api/3/component/10000",
            json!({"leadAccountId": ALICE}),
            lead_refusal(),
        )
        .await;
        let client = cloud(&server);
        let new = JiraNewComponent {
            name: "Backend",
            lead: Some(ALICE),
            ..JiraNewComponent::default()
        };
        let err = client
            .create_component_with("PROJ", &new)
            .await
            .unwrap_err();
        let err = format!("{err:#}");
        assert!(
            err.starts_with(
                "Jira refused the component lead, but may have created the component \
                 \"Backend\" in project PROJ without it; check with `jira component list"
            ),
            "{err}"
        );
        assert!(err.contains("The user does not exist."), "{err}");

        let mut edit = lead_edit(JiraComponentLeadChange::Set(ALICE));
        edit.name = Some("API");
        let err = client.edit_component("10000", &edit).await.unwrap_err();
        assert!(
            format!("{err:#}").starts_with(
                "Jira refused the component lead, but may have saved the rest of the update of \
                 component 10000"
            ),
            "{err:#}"
        );

        let err = client
            .edit_component("10000", &lead_edit(JiraComponentLeadChange::Set(ALICE)))
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").starts_with("Atlassian API request failed: HTTP 400"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn another_refusal_is_left_as_it_is() {
        let server = server_with_users().await;
        let refusal = ResponseTemplate::new(400)
            .set_body_json(json!({"errors": {"name": "A component with the name exists."}}));
        mount_write(
            &server,
            "POST",
            "/rest/api/3/component",
            json!({"project": "PROJ", "name": "Backend", "leadAccountId": ALICE}),
            refusal.clone(),
        )
        .await;
        mount_write(
            &server,
            "PUT",
            "/rest/api/3/component/10000",
            json!({"name": "Backend", "leadAccountId": ALICE}),
            refusal,
        )
        .await;
        let client = cloud(&server);
        let new = JiraNewComponent {
            name: "Backend",
            lead: Some(ALICE),
            ..JiraNewComponent::default()
        };
        let created = client.create_component_with("PROJ", &new).await.map(drop);
        let mut edit = lead_edit(JiraComponentLeadChange::Set(ALICE));
        edit.name = Some("Backend");
        for result in [created, client.edit_component("10000", &edit).await] {
            let err = format!("{:#}", result.unwrap_err());
            assert!(
                err.starts_with("Atlassian API request failed: HTTP 400"),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn a_lead_jira_does_not_know_is_refused_before_the_write() {
        let server = server_with_users().await;
        let unknown = "123456:00000000-0000-0000-0000-00000000000c";
        let client = cloud(&server);
        let new = JiraNewComponent {
            name: "Backend",
            lead: Some(unknown),
            ..JiraNewComponent::default()
        };
        let refused = format!(
            "Jira has no user with the account ID \"{unknown}\" that you can see, so nothing \
             was changed."
        );
        let err = client
            .create_component_with("PROJ", &new)
            .await
            .unwrap_err();
        assert!(err.to_string().starts_with(&refused), "{err}");
        let err = client
            .edit_component("10000", &lead_edit(JiraComponentLeadChange::Set(unknown)))
            .await
            .unwrap_err();
        assert!(err.to_string().starts_with(&refused), "{err}");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// A lookup answered as an anonymous caller's is not read as a missing
    /// user.
    #[tokio::test]
    async fn a_lookup_with_rejected_credentials_says_so() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user"))
            .respond_with(
                ResponseTemplate::new(404)
                    .insert_header("X-Seraph-LoginReason", "AUTHENTICATED_FAILED"),
            )
            .mount(&server)
            .await;
        let err = data_center(&server)
            .resolve_component_lead("alice")
            .await
            .unwrap_err();
        let err = format!("{err:#}");
        assert!(!err.contains("Jira has no user"), "{err}");
        assert!(
            err.starts_with("Failed to look up the component lead"),
            "{err}"
        );
        assert!(
            matches!(
                data_center(&server)
                    .resolve_component_lead("alice")
                    .await
                    .unwrap_err()
                    .downcast_ref::<AtlassianError>(),
                Some(AtlassianError::CredentialsRejected { .. })
            ),
            "{err}"
        );
    }

    /// A caller who may not look users up can still name a lead.
    #[tokio::test]
    async fn a_lead_that_cannot_be_looked_up_is_left_to_jira() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user"))
            .respond_with(ResponseTemplate::new(403))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            cloud(&server).resolve_component_lead(ALICE).await.unwrap(),
            ALICE
        );
        let unreachable =
            AtlassianClient::new("http://127.0.0.1:1", "user@example.com", "token").unwrap();
        let err = unreachable.resolve_component_lead(ALICE).await.unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Failed to look up the component lead"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_lead_that_cannot_name_a_user_is_refused_before_any_request() {
        let server = MockServer::start().await;
        let client = cloud(&server);
        for (who, starts) in [
            (
                "",
                "The component lead is empty: give an account ID or `me`",
            ),
            ("  ", "The component lead is empty"),
            (
                "Alice Smith",
                "The component lead \"Alice Smith\" is not an account ID or `me`",
            ),
        ] {
            let new = JiraNewComponent {
                name: "Backend",
                lead: Some(who),
                ..JiraNewComponent::default()
            };
            let err = client
                .create_component_with("PROJ", &new)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.starts_with(starts), "{err}");
            let err = client
                .edit_component("10000", &lead_edit(JiraComponentLeadChange::Set(who)))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.starts_with(starts), "{err}");
        }
        // As is a component ID that cannot be one, before `me` is looked up.
        assert!(client
            .edit_component("a/b", &lead_edit(JiraComponentLeadChange::Set("me")))
            .await
            .is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn data_center_names_the_lead_by_user_name() {
        let server = MockServer::start().await;
        mount_myself(
            &server,
            "/rest/api/2/myself",
            json!({"name": "alice", "key": "alice", "displayName": "Alice"}),
        )
        .await;
        mount_write(
            &server,
            "POST",
            "/rest/api/2/component",
            json!({"project": "PROJ", "name": "Backend", "leadUserName": "alice"}),
            ResponseTemplate::new(201).set_body_json(component(json!({
                // User names compare ignoring ASCII case.
                "lead": {"name": "Alice", "displayName": "Alice A"},
            }))),
        )
        .await;
        mount_write(
            &server,
            "PUT",
            "/rest/api/2/component/10000",
            json!({"leadUserName": ""}),
            ok(component(json!({}))),
        )
        .await;
        let client = data_center(&server);
        let new = JiraNewComponent {
            name: "Backend",
            lead: Some("me"),
            ..JiraNewComponent::default()
        };
        let (result, warnings) = warned(async {
            let created = client.create_component_with("PROJ", &new).await?;
            client
                .edit_component("10000", &lead_edit(JiraComponentLeadChange::Clear))
                .await?;
            anyhow::Ok(created)
        })
        .await;
        let created = result.unwrap();
        assert_eq!(created.lead_user_name.as_deref(), Some("Alice"));
        assert_eq!(created.lead_account_id, None);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[tokio::test]
    async fn me_without_an_id_is_an_error() {
        let server = MockServer::start().await;
        mount_myself(&server, "/rest/api/3/myself", json!({"displayName": "A"})).await;
        let err = cloud(&server)
            .resolve_component_lead("me")
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Jira did not give the current user's account ID, so `me` cannot be the lead"
        );
    }
}
