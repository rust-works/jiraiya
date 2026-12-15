//! A site with one workflow, shared by the tests of the client, the CLI and
//! the MCP tools.

use serde_json::{json, Value};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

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
