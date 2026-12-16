//! A site with one workflow, shared by the tests of the client, the CLI and
//! the MCP tools.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use wiremock::matchers::{body_json, body_partial_json, method, path, query_param};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use crate::atlassian::client::AtlassianClient;

/// The workflow's ID.
pub const ID: &str = "11111111-2222-3333-4444-555555555555";

/// A client of `server`.
pub fn client(server: &MockServer) -> AtlassianClient {
    AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
}

/// The export of the workflow "Gate": two statuses, a create transition and a
/// gated `Done`.
pub fn export() -> Value {
    json!({
        "statuses": [
            {"id": "1", "statusReference": "1", "name": "Open", "statusCategory": "TODO",
             "description": "", "scope": {"type": "GLOBAL"}},
            {"id": "6", "statusReference": "6", "name": "Done", "statusCategory": "DONE",
             "description": "Finished", "scope": {"type": "GLOBAL"}}
        ],
        "workflows": [{
            "id": ID,
            "name": "Gate",
            "description": "Gated done",
            "scope": {"type": "GLOBAL"},
            "isEditable": true,
            "version": {"id": "v-id", "versionNumber": 3},
            "startPointLayout": {"x": -100.0, "y": 0.0},
            "statuses": [
                {"statusReference": "1", "properties": {}, "deprecated": false,
                 "layout": {"x": 0.0, "y": 0.0}},
                {"statusReference": "6", "properties": {"jira.issue.editable": "false"},
                 "deprecated": false}
            ],
            "transitions": [
                {"id": "1", "type": "INITIAL", "toStatusReference": "1", "links": [],
                 "name": "Create", "description": "", "actions": [], "validators": [],
                 "triggers": [], "properties": {}},
                {"id": "31", "type": "DIRECTED", "toStatusReference": "6",
                 "links": [{"fromStatusReference": "1", "fromPort": 1, "toPort": 2}],
                 "name": "Done", "description": "",
                 "conditions": {"operation": "ALL", "conditionGroups": [], "conditions": [
                     {"id": "c1", "ruleKey": "system:restrict-issue-transition",
                      "parameters": {"accountIds": "allow-assignee"}}
                 ]},
                 "validators": [
                     {"id": "val1", "ruleKey": "system:validate-field-value",
                      "parameters": {"ruleType": "fieldRequired", "fieldsRequired": "cf_1"}}
                 ],
                 "actions": [
                     {"id": "a1", "ruleKey": "system:update-field",
                      "parameters": {"field": "resolution", "value": "1"}},
                     {"id": "a2", "ruleKey": "system:change-assignee",
                      "parameters": {"type": "to-selected-user"}}
                 ],
                 "triggers": [], "properties": {"opsbar-sequence": "10"}}
            ]
        }]
    })
}

/// [`export`] with a screen on the `Create` transition (its ID given as a
/// number) and another on `Done`.
pub fn export_with_screens() -> Value {
    let mut document = export();
    let transitions = &mut document["workflows"][0]["transitions"];
    transitions[0]["transitionScreen"] =
        json!({"ruleKey": "system:transition-screen", "parameters": {"screenId": 10021}});
    transitions[1]["transitionScreen"] =
        json!({"ruleKey": "system:transition-screen", "parameters": {"screenId": " 10022 "}});
    document
}

/// A site holding [`export_with_screens`] and answering a copy.
pub async fn screen_site() -> MockServer {
    let server = MockServer::start().await;
    mount_workflow(&server, &export_with_screens()).await;
    mount(
        &server,
        "POST",
        "/rest/api/3/workflows/copy",
        200,
        json!({"workflows": [{"id": "copy-id", "name": "Mine"}]}),
    )
    .await;
    server
}

/// The ID of the copy [`copy_screens_site`] makes.
pub const COPY_ID: &str = "99999999-2222-3333-4444-555555555555";

/// [`export_with_screens`] with a third transition, `Reopen`, that shows the
/// screen of `Create`.
pub fn export_with_shared_screens() -> Value {
    let mut document = export_with_screens();
    document["workflows"][0]["transitions"]
        .as_array_mut()
        .unwrap()
        .push(
            json!({"id": "41", "type": "DIRECTED", "toStatusReference": "1",
                   "links": [{"fromStatusReference": "6"}], "name": "Reopen",
                   "transitionScreen": {"ruleKey": "system:transition-screen",
                                        "parameters": {"screenId": "10021"}}}),
        );
    document
}

/// The export of the copy named "Gate 2", its transitions showing the screen
/// `create` (`Create` and `Reopen`) and `done`.
pub fn copy_export(create: &str, done: &str) -> Value {
    let mut document = export_with_shared_screens();
    let workflow = &mut document["workflows"][0];
    workflow["id"] = COPY_ID.into();
    workflow["name"] = "Gate 2".into();
    workflow["version"] = json!({"id": "copy-v", "versionNumber": 1});
    for (index, screen) in [(0, create), (1, done), (2, create)] {
        workflow["transitions"][index]["transitionScreen"]["parameters"] =
            json!({ "screenId": screen });
    }
    document
}

/// Answers a read of the copy: as `before` until `updated` is set, then as
/// `after`.
struct CopyRead {
    updated: Arc<AtomicBool>,
    before: Value,
    after: Value,
}

impl Respond for CopyRead {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let live = if self.updated.load(Ordering::SeqCst) {
            &self.after
        } else {
            &self.before
        };
        ResponseTemplate::new(200).set_body_json(live)
    }
}

/// Answers the update of the copy, and notes that it was made.
struct CopyUpdate(Arc<AtomicBool>);

impl Respond for CopyUpdate {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        self.0.store(true, Ordering::SeqCst);
        ResponseTemplate::new(200).set_body_json(json!({"workflows": [
            {"id": COPY_ID, "name": "Gate 2", "version": {"versionNumber": 2}}
        ]}))
    }
}

/// Mounts the listing of screens: `screens`, each `(ID, name)`, and a screen
/// of a team-managed project.
pub async fn mount_screen_list(server: &MockServer, screens: &[(u64, &str)]) {
    let mut values: Vec<Value> = screens
        .iter()
        .map(|(id, name)| json!({"id": id, "name": name}))
        .collect();
    values.push(json!({"id": 90, "name": "Done screen (Gate 2)",
                       "scope": {"type": "PROJECT", "project": {"id": "10"}}}));
    mount(
        server,
        "GET",
        "/rest/api/3/screens",
        200,
        json!({"isLast": true, "values": values}),
    )
    .await;
}

/// A site holding [`export_with_shared_screens`], whose copy named "Gate 2"
/// may be given screens of its own: screen 10021 `Create screen` (tab `Field
/// Tab` with `summary`) is copied to 40, and 10022 `Done screen` (tab
/// `Resolve` with `resolution`) to 41.
pub async fn copy_screens_site() -> MockServer {
    let server = MockServer::start().await;
    let updated = Arc::new(AtomicBool::new(false));
    Mock::given(method("POST"))
        .and(path("/rest/api/3/workflows"))
        .and(body_partial_json(json!({"workflowIds": [COPY_ID]})))
        .respond_with(CopyRead {
            updated: Arc::clone(&updated),
            before: copy_export("10021", "10022"),
            after: copy_export("40", "41"),
        })
        .with_priority(4)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/workflows/update"))
        .respond_with(CopyUpdate(updated))
        .mount(&server)
        .await;
    mount_workflow(&server, &export_with_shared_screens()).await;
    mount_statuses(&server).await;
    mount_validation(&server, json!([])).await;
    mount(
        &server,
        "GET",
        &format!("/rest/api/3/workflow/{COPY_ID}/projectUsages"),
        200,
        json!({"projects": {"values": []}}),
    )
    .await;
    mount(
        &server,
        "POST",
        "/rest/api/3/workflows/copy",
        200,
        json!({"workflows": [{"id": COPY_ID, "name": "Gate 2"}]}),
    )
    .await;

    mount_screen_list(&server, &[(10021, "Create screen"), (10022, "Done screen")]).await;
    for (source, new, tab, new_tab, name, tab_name, field) in [
        (10021, 40, 1, 400, "Create screen", "Field Tab", "summary"),
        (10022, 41, 2, 410, "Done screen", "Resolve", "resolution"),
    ] {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens"))
            .and(query_param("id", source.to_string()))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    json!({"isLast": true, "values": [{"id": source, "name": name}]}),
                ),
            )
            .with_priority(2)
            .mount(&server)
            .await;
        let fields = json!([{"id": field, "name": field}]);
        for (screen, tab) in [(source, tab), (new, new_tab)] {
            mount(
                &server,
                "GET",
                &format!("/rest/api/3/screens/{screen}/tabs/{tab}/fields"),
                200,
                fields.clone(),
            )
            .await;
        }
        mount(
            &server,
            "GET",
            &format!("/rest/api/3/screens/{source}/tabs"),
            200,
            json!([{"id": tab, "name": tab_name}]),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens"))
            .and(body_json(json!({"name": format!("{name} (Gate 2)")})))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": new})))
            .mount(&server)
            .await;
        // The new screen's own tab, then the copy's.
        Mock::given(method("GET"))
            .and(path(format!("/rest/api/3/screens/{new}/tabs")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!([{"id": new_tab, "name": "Field Tab"}])),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        mount(
            &server,
            "GET",
            &format!("/rest/api/3/screens/{new}/tabs"),
            200,
            json!([{"id": new_tab, "name": tab_name}]),
        )
        .await;
        mount(
            &server,
            "PUT",
            &format!("/rest/api/3/screens/{new}/tabs/{new_tab}"),
            200,
            json!({"id": new_tab, "name": tab_name}),
        )
        .await;
        mount(
            &server,
            "POST",
            &format!("/rest/api/3/screens/{new}/tabs/{new_tab}/fields"),
            200,
            json!({"id": field}),
        )
        .await;
    }
    server
}

/// Mounts `response` for `verb` `at`.
pub async fn mount(server: &MockServer, verb: &str, at: &str, status: u16, body: Value) {
    Mock::given(method(verb))
        .and(path(at))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(server)
        .await;
}

/// Mounts the read of workflows, which answers `live` for its ID and name and
/// nothing for any other.
pub async fn mount_workflow(server: &MockServer, live: &Value) {
    let workflow = &live["workflows"][0];
    for body in [
        json!({"workflowIds": [workflow["id"]]}),
        json!({"workflowNames": [workflow["name"]]}),
    ] {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/workflows"))
            .and(body_partial_json(body))
            .respond_with(ResponseTemplate::new(200).set_body_json(live))
            .mount(server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/rest/api/3/workflows"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"statuses": [], "workflows": []})),
        )
        .with_priority(9)
        .mount(server)
        .await;
}

/// The path of a usage read of the workflow.
pub fn usage_path(kind: &str) -> String {
    format!("/rest/api/3/workflow/{ID}/{kind}")
}

/// Mounts the usages of the workflow: the projects and schemes with these IDs.
pub async fn mount_usages(server: &MockServer, projects: &[&str], schemes: &[&str]) {
    let ids = |ids: &[&str]| ids.iter().map(|id| json!({"id": id})).collect::<Vec<_>>();
    mount(
        server,
        "GET",
        &usage_path("projectUsages"),
        200,
        json!({"projects": {"values": ids(projects), "nextPageToken": null}}),
    )
    .await;
    mount(
        server,
        "GET",
        &usage_path("workflowSchemes"),
        200,
        json!({"workflowSchemes": {"values": ids(schemes)}}),
    )
    .await;
}

/// Mounts a site holding the workflow as [`export`] gives it, its statuses and
/// the projects `projects`, each `(ID, key)`, and a validation that finds
/// nothing.
pub async fn site(projects: &[(&str, &str)]) -> MockServer {
    let server = MockServer::start().await;
    mount_workflow(&server, &export()).await;
    mount_statuses(&server).await;
    let ids: Vec<&str> = projects.iter().map(|(id, _)| *id).collect();
    mount_usages(&server, &ids, &[]).await;
    let values: Vec<Value> = projects
        .iter()
        .map(|(id, key)| json!({"id": id, "key": key, "name": format!("{key} project")}))
        .collect();
    mount(
        &server,
        "GET",
        "/rest/api/3/project/search",
        200,
        json!({ "values": values }),
    )
    .await;
    mount_validation(&server, json!([])).await;
    server
}

/// Mounts the statuses of [`export`] as the site has them.
pub async fn mount_statuses(server: &MockServer) {
    mount(
        server,
        "GET",
        "/rest/api/3/statuses",
        200,
        json!([
            {"id": "1", "name": "Open", "statusCategory": "TODO"},
            {"id": "6", "name": "Done", "statusCategory": "DONE", "description": "Finished"}
        ]),
    )
    .await;
}

/// Mounts both validations to answer `errors`.
pub async fn mount_validation(server: &MockServer, errors: Value) {
    for write in ["create", "update"] {
        mount(
            server,
            "POST",
            &format!("/rest/api/3/workflows/{write}/validation"),
            200,
            json!({ "errors": errors }),
        )
        .await;
    }
}

/// The requests that change the site: all but reads, among them the `POST`
/// that reads workflows and the validations.
pub async fn writes(server: &MockServer) -> Vec<String> {
    crate::test_support::writes_sent(server)
        .await
        .into_iter()
        .filter(|sent| sent != "POST /rest/api/3/workflows" && !sent.ends_with("/validation"))
        .collect()
}

/// The body of the last request `server` received for `at`.
pub async fn body_sent(server: &MockServer, at: &str) -> Value {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .rev()
        .find(|request| request.url.path() == at)
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .unwrap()
}
