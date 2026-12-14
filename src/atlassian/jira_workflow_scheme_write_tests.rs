use std::time::Duration;

use serde_json::{json, Value};
use wiremock::matchers::{body_json, method, path, query_param};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::*;
use crate::atlassian::jira_workflow_write::WorkflowTask;

pub(crate) fn client(server: &MockServer) -> AtlassianClient {
    AtlassianClient::new(&server.uri(), "u@example.com", "tok").unwrap()
}

fn ok(body: &Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(body)
}

pub(crate) async fn mount(
    server: &MockServer,
    verb: &str,
    at: &str,
    response: impl Respond + 'static,
) {
    Mock::given(method(verb))
        .and(path(at))
        .respond_with(response)
        .mount(server)
        .await;
}

/// `POST /rest/api/3/workflows` for the workflows `Default flow` (wf-d),
/// `Bug flow` (wf-b), `New flow` (wf-n) and the team-managed `Own flow`.
struct Workflows;

impl Respond for Workflows {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let wanted = body["workflowNames"][0]
            .as_str()
            .or_else(|| body["workflowIds"][0].as_str())
            .unwrap();
        let found = match wanted {
            "Default flow" => Some(("wf-d", "Default flow", "GLOBAL")),
            "Bug flow" => Some(("wf-b", "Bug flow", "GLOBAL")),
            "New flow" => Some(("wf-n", "New flow", "GLOBAL")),
            "Own flow" => Some(("wf-o", "Own flow", "PROJECT")),
            _ => None,
        };
        let workflows: Vec<Value> = found
            .into_iter()
            .map(|(id, name, scope)| json!({"id": id, "name": name, "scope": {"type": scope}}))
            .collect();
        ResponseTemplate::new(200).set_body_json(json!({"statuses": [], "workflows": workflows}))
    }
}

/// The site's issue types: Bug 1, Task 3, a team-managed Task 9, and two
/// types called Spike.
async fn mount_issue_types(server: &MockServer) {
    mount(
        server,
        "GET",
        "/rest/api/3/issuetype",
        ok(&json!([
            {"id": "1", "name": "Bug"},
            {"id": "3", "name": "Task"},
            {"id": "5", "name": "Sub-task"},
            {"id": "9", "name": "Task", "scope": {"type": "PROJECT"}},
            {"id": "20", "name": "Spike"},
            {"id": "21", "name": "Spike"}
        ])),
    )
    .await;
}

/// The site's issue types and workflows.
pub(crate) async fn mount_site(server: &MockServer) {
    mount_issue_types(server).await;
    mount(server, "POST", "/rest/api/3/workflows", Workflows).await;
}

/// Scheme 500: `Default flow`, with Bug on `Bug flow`.
pub(crate) async fn mount_scheme(server: &MockServer, scope: &str) {
    mount_issue_types(server).await;
    mount(
        server,
        "POST",
        "/rest/api/3/workflowscheme/read",
        ok(&json!([{
            "id": "500", "name": "Flows", "description": "Both",
            "scope": {"type": scope},
            "version": {"id": "v-1", "versionNumber": 2},
            "defaultWorkflow": {"id": "wf-d", "name": "Default flow"},
            "workflowsForIssueTypes": [
                {"workflow": {"id": "wf-b", "name": "Bug flow"}, "issueTypeIds": ["1"]}
            ]
        }])),
    )
    .await;
}

/// The projects of scheme 500: `PROJ` (10001) when `used`.
pub(crate) async fn mount_usage(server: &MockServer, used: bool) {
    let values = if used {
        json!([{"id": "10001"}])
    } else {
        json!([])
    };
    mount(
        server,
        "GET",
        "/rest/api/3/workflowscheme/500/projectUsages",
        ok(&json!({"workflowSchemeId": "500", "projects": {"values": values}})),
    )
    .await;
    mount(
        server,
        "GET",
        "/rest/api/3/project/search",
        ok(&json!({"values": [{"id": "10001", "key": "PROJ", "name": "Project"}]})),
    )
    .await;
}

/// What Jira asks for when Bug leaves `Bug flow` for the default workflow,
/// whose statuses lack In Progress (3).
pub(crate) fn bug_needs_in_progress() -> Value {
    json!({
        "statusMappingsByIssueTypes": [{"issueTypeId": "1", "statusIds": ["3"]}],
        "statusMappingsByWorkflows": [
            {"sourceWorkflowId": "wf-b", "targetWorkflowId": "wf-d", "statusIds": ["3"]}
        ],
        "statusesPerWorkflow": [
            {"workflowId": "wf-b", "statuses": ["1", "3"]},
            {"workflowId": "wf-d", "statuses": ["1", "2"]}
        ],
        "statuses": [
            {"id": "1", "name": "To Do"},
            {"id": "2", "name": "Done"},
            {"id": "3", "name": "In Progress"}
        ]
    })
}

pub(crate) async fn mount_required(server: &MockServer, required: Value) {
    mount(
        server,
        "POST",
        "/rest/api/3/workflowscheme/update/mappings",
        ok(&required),
    )
    .await;
}

/// A used scheme that needs one status move to unmap Bug.
pub(crate) async fn mount_update(server: &MockServer) {
    mount_site(server).await;
    mount_scheme(server, "GLOBAL").await;
    mount_usage(server, true).await;
    mount_required(server, bug_needs_in_progress()).await;
}

pub(crate) fn redirect_to_task(server: &MockServer) -> ResponseTemplate {
    ResponseTemplate::new(303).insert_header(
        "location",
        format!("{}/rest/api/3/task/77", server.uri()).as_str(),
    )
}

pub(crate) fn task(status: &str, failed: u64) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "id": "77", "status": status, "progress": 100, "message": "said",
        "result": {
            "numberOfFailedIssues": failed,
            "failedIssues": {},
            "simpleErrorCollection": {"errors": {}, "errorMessages": []}
        }
    }))
}

fn moves(text: &[&str]) -> Vec<StatusMoveArg> {
    text.iter().map(|m| m.parse().unwrap()).collect()
}

fn unmap_bug(move_args: &[&str]) -> WorkflowSchemeChange {
    WorkflowSchemeChange {
        unmap: vec!["bug".to_string()],
        moves: moves(move_args),
        ..Default::default()
    }
}

#[test]
fn mappings_and_moves_are_read_from_text() {
    let mapping: SchemeMappingArg = " Bug = PROJ: Bug flow = 2 ".parse().unwrap();
    assert_eq!(mapping.issue_type, "Bug");
    assert_eq!(mapping.workflow, "PROJ: Bug flow = 2");
    for bad in ["Bug", "=flow", "Bug="] {
        assert!(bad.parse::<SchemeMappingArg>().is_err(), "{bad}");
    }

    let everywhere: StatusMoveArg = "In Progress = Done".parse().unwrap();
    assert_eq!(
        (everywhere.issue_type, everywhere.from, everywhere.to),
        (None, "In Progress".to_string(), "Done".to_string())
    );
    let one: StatusMoveArg = "Bug:3=2".parse().unwrap();
    assert_eq!(one.issue_type.as_deref(), Some("Bug"));
    for bad in ["Done", "=Done", "Done=", ":Done=To Do", "Bug:=To Do"] {
        assert!(bad.parse::<StatusMoveArg>().is_err(), "{bad}");
    }
}

#[tokio::test]
async fn a_create_names_workflows_and_types_by_what_was_found() {
    let server = MockServer::start().await;
    mount_site(&server).await;
    let jira = client(&server);
    let plan = jira
        .plan_workflow_scheme_create(&NewWorkflowScheme {
            name: " Flows ".to_string(),
            description: Some("Both".to_string()),
            default_workflow: Some("Default flow".to_string()),
            mappings: vec![
                "task=Bug flow".parse().unwrap(),
                "1=Bug flow".parse().unwrap(),
            ],
        })
        .await
        .unwrap();
    assert_eq!(
        plan.body,
        json!({
            "name": "Flows",
            "description": "Both",
            "defaultWorkflow": "Default flow",
            "issueTypeMappings": {"1": "Bug flow", "3": "Bug flow"}
        })
    );
    assert_eq!(
        plan.lines(),
        [
            "Default workflow: \"Default flow\"",
            "Bug: \"Bug flow\"",
            "Task: \"Bug flow\""
        ]
    );

    Mock::given(method("POST"))
        .and(path("/rest/api/3/workflowscheme"))
        .and(body_json(&plan.body))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 10150})))
        .mount(&server)
        .await;
    assert_eq!(
        jira.send_workflow_scheme_create(&plan).await.unwrap(),
        10150
    );
}

#[tokio::test]
async fn a_create_without_workflows_takes_jiras_default() {
    let server = MockServer::start().await;
    let jira = client(&server);
    let plan = jira
        .plan_workflow_scheme_create(&NewWorkflowScheme {
            name: "Flows".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(plan.body, json!({"name": "Flows"}));
    assert_eq!(
        plan.lines(),
        ["Default workflow: \"jira\" (Jira's, none being given)"]
    );

    mount(
        &server,
        "POST",
        "/rest/api/3/workflowscheme",
        ResponseTemplate::new(500),
    )
    .await;
    let error = jira.send_workflow_scheme_create(&plan).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("may have been created"),
        "{error:#}"
    );
}

#[tokio::test]
async fn a_create_refuses_what_it_cannot_resolve() {
    let server = MockServer::start().await;
    mount_site(&server).await;
    let jira = client(&server);
    for (mappings, default, wanted) in [
        (
            vec!["Story=Bug flow"],
            None,
            "No issue type is called \"Story\"",
        ),
        (vec!["Spike=Bug flow"], None, "give the ID of one: 20, 21"),
        (vec!["Bug=Bug flow", "1=New flow"], None, "mapped twice"),
        (vec!["Bug=Nothing"], None, "was not found"),
        (vec![], Some("Own flow"), "team-managed"),
    ] {
        let error = jira
            .plan_workflow_scheme_create(&NewWorkflowScheme {
                name: "Flows".to_string(),
                default_workflow: default.map(str::to_string),
                mappings: mappings.iter().map(|m| m.parse().unwrap()).collect(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains(wanted), "{error:#}");
    }
    let error = jira
        .plan_workflow_scheme_create(&NewWorkflowScheme::default())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("blank"), "{error}");
}

#[tokio::test]
async fn an_update_keeps_what_it_is_not_told_to_change() {
    let server = MockServer::start().await;
    mount_site(&server).await;
    mount_scheme(&server, "GLOBAL").await;
    mount_usage(&server, true).await;
    mount_required(&server, json!({})).await;
    let jira = client(&server);

    // A new name alone sends the workflows as they were, and asks Jira for
    // no mappings.
    let plan = jira
        .plan_workflow_scheme_update(
            500,
            &WorkflowSchemeChange {
                name: Some("Renamed".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        plan.body,
        json!({
            "id": "500", "name": "Renamed", "description": "Both",
            "version": {"id": "v-1", "versionNumber": 2},
            "defaultWorkflowId": "wf-d",
            "workflowsForIssueTypes": [{"workflowId": "wf-b", "issueTypeIds": ["1"]}]
        })
    );
    assert_eq!(plan.changes, ["Name: \"Flows\" to \"Renamed\""]);
    assert!(plan.problems.is_empty());
    assert_eq!(
        plan.reach(),
        "It applies at once to the project using it: PROJ (Project)."
    );
    let asked = server.received_requests().await.unwrap();
    assert!(!asked.iter().any(|r| r.url.path().ends_with("/mappings")));

    // A mapping added keeps the others.
    let plan = jira
        .plan_workflow_scheme_update(
            500,
            &WorkflowSchemeChange {
                description: Some(String::new()),
                default_workflow: Some("New flow".to_string()),
                map: vec!["Task=Bug flow".parse().unwrap()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(plan.body["description"], "");
    assert_eq!(plan.body["defaultWorkflowId"], "wf-n");
    assert_eq!(
        plan.body["workflowsForIssueTypes"],
        json!([{"workflowId": "wf-b", "issueTypeIds": ["1", "3"]}])
    );
    assert_eq!(
        plan.changes,
        [
            "Description \"Both\" is cleared",
            "Default workflow: \"Default flow\" to \"New flow\"",
            "Task: the default workflow to \"Bug flow\"",
        ]
    );
}

#[tokio::test]
async fn an_update_gives_jira_the_status_moves_it_asks_for() {
    let server = MockServer::start().await;
    mount_update(&server).await;
    let jira = client(&server);

    let plan = jira
        .plan_workflow_scheme_update(500, &unmap_bug(&[]))
        .await
        .unwrap();
    assert_eq!(
        plan.changes,
        ["Bug: \"Bug flow\" to the default workflow \"Default flow\""]
    );
    assert_eq!(plan.problems.len(), 1);
    assert!(
        plan.problems[0].contains("from \"In Progress\" to one of To Do, Done"),
        "{}",
        plan.problems[0]
    );

    // For every issue type: by issue type and by workflow.
    let plan = jira
        .plan_workflow_scheme_update(500, &unmap_bug(&["in progress=done"]))
        .await
        .unwrap();
    assert!(plan.problems.is_empty(), "{:?}", plan.problems);
    assert_eq!(plan.moves, ["Bug: \"In Progress\" to \"Done\""]);
    let mapping = json!([{"oldStatusId": "3", "newStatusId": "2"}]);
    assert_eq!(
        plan.body["statusMappingsByIssueTypeOverride"],
        json!([{"issueTypeId": "1", "statusMappings": mapping}])
    );
    assert_eq!(
        plan.body["statusMappingsByWorkflows"],
        json!([{"oldWorkflowId": "wf-b", "newWorkflowId": "wf-d", "statusMappings": mapping}])
    );
    assert_eq!(plan.body["workflowsForIssueTypes"], json!([]));

    // For one issue type: by issue type alone.
    let plan = jira
        .plan_workflow_scheme_update(500, &unmap_bug(&["Bug:3=1"]))
        .await
        .unwrap();
    assert!(plan.problems.is_empty(), "{:?}", plan.problems);
    assert_eq!(plan.moves, ["Bug: \"In Progress\" to \"To Do\""]);
    assert!(plan.body.get("statusMappingsByWorkflows").is_none());

    // A move to a status the new workflow lacks, and one that moves nothing.
    let plan = jira
        .plan_workflow_scheme_update(
            500,
            &unmap_bug(&["In Progress=In Progress", "Task:Done=To Do"]),
        )
        .await
        .unwrap();
    assert_eq!(plan.problems.len(), 2, "{:?}", plan.problems);
    assert!(
        plan.problems[0].contains("cannot move"),
        "{:?}",
        plan.problems
    );
    assert!(
        plan.problems[1].contains("from \"Done\" of \"Task\" moves nothing"),
        "{:?}",
        plan.problems
    );
}

#[tokio::test]
async fn moves_by_workflow_alone_are_needed_too() {
    let server = MockServer::start().await;
    mount_site(&server).await;
    mount_scheme(&server, "GLOBAL").await;
    mount_usage(&server, true).await;
    let mut required = bug_needs_in_progress();
    required["statusMappingsByIssueTypes"] = json!([]);
    mount_required(&server, required).await;
    let jira = client(&server);

    let plan = jira
        .plan_workflow_scheme_update(500, &unmap_bug(&[]))
        .await
        .unwrap();
    assert!(
        plan.problems[0].contains("Status \"In Progress\" needs a new status"),
        "{:?}",
        plan.problems
    );
    let plan = jira
        .plan_workflow_scheme_update(500, &unmap_bug(&["3=2"]))
        .await
        .unwrap();
    assert!(plan.problems.is_empty(), "{:?}", plan.problems);
    assert!(plan.body.get("statusMappingsByWorkflows").is_some());
}

#[tokio::test]
async fn an_unused_scheme_sends_no_status_moves() {
    let server = MockServer::start().await;
    mount_site(&server).await;
    mount_scheme(&server, "GLOBAL").await;
    mount_usage(&server, false).await;
    mount_required(&server, bug_needs_in_progress()).await;
    let jira = client(&server);

    for given in [&[][..], &["In Progress=Done"][..]] {
        let plan = jira
            .plan_workflow_scheme_update(500, &unmap_bug(given))
            .await
            .unwrap();
        assert_eq!(
            plan.reach(),
            "Jira lists no project using it; one in the trash is not listed."
        );
        assert_eq!(plan.problems.len(), 1);
        assert!(
            plan.problems[0].contains("Bug (\"In Progress\")"),
            "{}",
            plan.problems[0]
        );
        assert!(plan.body.get("statusMappingsByIssueTypeOverride").is_none());
        assert!(plan.body.get("statusMappingsByWorkflows").is_none());
    }
}

/// The answer of a read of scheme 500 with `field` set to `value`, or left out.
fn scheme_read(field: &str, value: Option<Value>) -> ResponseTemplate {
    let mut scheme = json!({
        "id": "500", "name": "Flows", "description": "Both",
        "scope": {"type": "GLOBAL"},
        "version": {"id": "v-1", "versionNumber": 2},
        "defaultWorkflow": {"id": "wf-d", "name": "Default flow"},
        "workflowsForIssueTypes": [
            {"workflow": {"id": "wf-b", "name": "Bug flow"}, "issueTypeIds": ["1"]}
        ]
    });
    let fields = scheme.as_object_mut().unwrap();
    match value {
        Some(value) => fields.insert(field.to_string(), value),
        None => fields.remove(field),
    };
    ok(&json!([scheme]))
}

#[tokio::test]
async fn an_update_never_removes_what_the_read_left_out() {
    let rename = WorkflowSchemeChange {
        name: Some("Renamed".to_string()),
        ..Default::default()
    };
    let plan = |field: &'static str, value: Option<Value>| {
        let rename = rename.clone();
        async move {
            let server = MockServer::start().await;
            // Mounted first, so it answers instead of `mount_update`'s read.
            mount(
                &server,
                "POST",
                "/rest/api/3/workflowscheme/read",
                scheme_read(field, value),
            )
            .await;
            mount_update(&server).await;
            client(&server)
                .plan_workflow_scheme_update(500, &rename)
                .await
        }
    };

    for (field, value) in [
        ("workflowsForIssueTypes", None),
        (
            "workflowsForIssueTypes",
            Some(json!([{"workflow": {"id": "wf-b", "name": "Bug flow"}}])),
        ),
    ] {
        let error = plan(field, value).await.unwrap_err().to_string();
        assert!(error.contains("which an update would remove"), "{error}");
    }
    let error = plan("defaultWorkflow", None).await.unwrap_err().to_string();
    assert!(error.contains("without a default workflow"), "{error}");

    // Jira leaves the description out of a scheme that has none.
    let body = plan("description", None).await.unwrap().body;
    assert_eq!(body["description"], "");
    assert_eq!(body["workflowsForIssueTypes"][0]["workflowId"], "wf-b");
}

#[tokio::test]
async fn an_update_refuses_what_it_should_not_send() {
    let server = MockServer::start().await;
    mount_update(&server).await;
    let jira = client(&server);
    for (change, wanted) in [
        (WorkflowSchemeChange::default(), "Nothing to change"),
        (
            WorkflowSchemeChange {
                name: Some(" ".to_string()),
                ..Default::default()
            },
            "blank",
        ),
        (
            WorkflowSchemeChange {
                map: vec!["Bug=New flow".parse().unwrap()],
                unmap: vec!["1".to_string()],
                ..Default::default()
            },
            "both mapped and unmapped",
        ),
    ] {
        let error = jira
            .plan_workflow_scheme_update(500, &change)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains(wanted), "{error:#}");
    }

    let own = MockServer::start().await;
    mount_scheme(&own, "PROJECT").await;
    let error = client(&own)
        .plan_workflow_scheme_update(500, &unmap_bug(&[]))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("team-managed"), "{error}");
}

async fn planned_update(server: &MockServer) -> (AtlassianClient, SchemeUpdatePlan) {
    mount_update(server).await;
    let jira = client(server);
    let plan = jira
        .plan_workflow_scheme_update(500, &unmap_bug(&["3=2"]))
        .await
        .unwrap();
    (jira, plan)
}

#[tokio::test]
async fn an_update_answered_with_a_redirect_names_its_task() {
    let server = MockServer::start().await;
    let (jira, plan) = planned_update(&server).await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/workflowscheme/update"))
        .and(body_json(&plan.body))
        .respond_with(redirect_to_task(&server))
        .expect(1)
        .mount(&server)
        .await;
    let sent = jira.send_workflow_scheme_update(&plan).await.unwrap();
    assert_eq!(sent.task_id.as_deref(), Some("77"));
    // The redirect is read, not followed.
    let asked = server.received_requests().await.unwrap();
    assert!(!asked.iter().any(|r| r.url.path().contains("/task/")));
}

#[tokio::test]
async fn an_update_without_a_task_is_done_and_a_refusal_is_not() {
    for (response, wanted) in [
        (ResponseTemplate::new(200), None),
        (
            ResponseTemplate::new(409),
            Some("another workflow configuration update"),
        ),
        (
            ResponseTemplate::new(400).set_body_string("Version mismatch"),
            Some("Version mismatch"),
        ),
        (ResponseTemplate::new(502), Some("may have been updated")),
        (ResponseTemplate::new(303), Some("did not say which")),
    ] {
        let server = MockServer::start().await;
        let (jira, plan) = planned_update(&server).await;
        mount(
            &server,
            "POST",
            "/rest/api/3/workflowscheme/update",
            response,
        )
        .await;
        match (jira.send_workflow_scheme_update(&plan).await, wanted) {
            (Ok(sent), None) => assert_eq!(sent.task_id, None),
            (Err(error), Some(wanted)) => {
                assert!(format!("{error:#}").contains(wanted), "{error:#}");
            }
            (result, _) => panic!("{result:?}"),
        }
    }
}

#[test]
fn a_location_names_its_task() {
    assert_eq!(
        task_of("https://x/rest/api/3/task/46450?a=1").as_deref(),
        Some("46450")
    );
    assert_eq!(task_of("/rest/api/3/task/7/").as_deref(), Some("7"));
    for bad in [
        "https://x/rest/api/3/task/",
        "/elsewhere/7",
        "/task/7/cancel",
    ] {
        assert_eq!(task_of(bad), None, "{bad}");
    }
}

#[tokio::test]
async fn a_task_that_did_not_move_every_issue_is_a_failure() {
    let read = |status: &str, result: Value| -> WorkflowTask {
        serde_json::from_value(
            json!({"id": "77", "status": status, "message": "why", "result": result}),
        )
        .unwrap()
    };
    for done in [
        read("COMPLETE", json!({"numberOfFailedIssues": 0})),
        read("COMPLETE", json!(3)),
        read("RUNNING", json!({"numberOfFailedIssues": 2})),
    ] {
        assert_eq!(done.failure("workflow scheme"), None, "{done:?}");
    }
    for (task, wanted) in [
        (read("FAILED", Value::Null), "ended FAILED: why"),
        (
            read("COMPLETE", json!({"numberOfFailedIssues": 2})),
            "could not move 2 issue(s)",
        ),
        (
            read("COMPLETE", json!({"failedIssues": {"PROJ-1": "no"}})),
            "could not move 1 issue(s)",
        ),
        (
            read(
                "COMPLETE",
                json!({"simpleErrorCollection": {"errorMessages": ["broke"]}}),
            ),
            "finished with errors: broke",
        ),
    ] {
        let failure = task.failure("workflow scheme").unwrap();
        assert!(
            failure.contains("the change to the workflow scheme,"),
            "{failure}"
        );
        assert!(failure.contains(wanted), "{failure}");
        assert!(failure.contains("may not have been moved"), "{failure}");
    }

    let server = MockServer::start().await;
    mount(&server, "GET", "/rest/api/3/task/77", task("COMPLETE", 1)).await;
    let task = client(&server)
        .wait_for_workflow_task("77", Duration::from_millis(1), Duration::from_secs(5))
        .await
        .unwrap();
    assert!(task.failure("workflow scheme").is_some());
}

#[tokio::test]
async fn a_delete_is_refused_for_a_scheme_in_use() {
    let server = MockServer::start().await;
    mount_scheme(&server, "GLOBAL").await;
    mount_usage(&server, true).await;
    let error = client(&server)
        .plan_workflow_scheme_delete(500)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("is used by PROJ (Project)"),
        "{error}"
    );

    let server = MockServer::start().await;
    mount_scheme(&server, "GLOBAL").await;
    mount_usage(&server, false).await;
    mount(
        &server,
        "DELETE",
        "/rest/api/3/workflowscheme/500",
        ResponseTemplate::new(204),
    )
    .await;
    let jira = client(&server);
    let plan = jira.plan_workflow_scheme_delete(500).await.unwrap();
    assert_eq!(plan.named(), "workflow scheme \"Flows\" (ID 500)");
    jira.send_workflow_scheme_delete(&plan).await.unwrap();
}

#[tokio::test]
async fn a_delete_jira_refuses_names_the_trash() {
    let server = MockServer::start().await;
    mount_scheme(&server, "GLOBAL").await;
    mount_usage(&server, false).await;
    mount(
        &server,
        "DELETE",
        "/rest/api/3/workflowscheme/500",
        ResponseTemplate::new(400).set_body_json(json!({
            "errorMessages": ["Not allowed to delete active workflow scheme."]
        })),
    )
    .await;
    let jira = client(&server);
    let plan = jira.plan_workflow_scheme_delete(500).await.unwrap();
    let error = jira.send_workflow_scheme_delete(&plan).await.unwrap_err();
    let shown = format!("{error:#}");
    assert!(shown.contains("A project in the trash does"), "{shown}");
    assert!(shown.contains("Not allowed to delete"), "{shown}");
}

/// Project `PROJ` of `style`, using scheme `current`, with `issues` issues.
pub(crate) async fn mount_assign(server: &MockServer, style: &str, current: Value, issues: usize) {
    mount(
        server,
        "GET",
        "/rest/api/3/project/PROJ",
        ok(&json!({"id": "10001", "key": "PROJ", "name": "Project", "style": style})),
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/workflowscheme/project"))
        .and(query_param("projectId", "10001"))
        .respond_with(ok(&json!({"values": [{"workflowScheme": current}]})))
        .mount(server)
        .await;
    mount(
        server,
        "POST",
        "/rest/api/3/jql/parse",
        ok(&json!({"queries": [{"query": "project = \"PROJ\"", "errors": []}]})),
    )
    .await;
    let issues: Vec<Value> = (0..issues)
        .map(|i| json!({"id": "1", "key": format!("PROJ-{i}"), "fields": {"summary": "s"}}))
        .collect();
    mount(
        server,
        "POST",
        "/rest/api/3/search/jql",
        ok(&json!({"issues": issues, "isLast": true})),
    )
    .await;
}

#[tokio::test]
async fn an_assignment_names_the_project_and_both_schemes() {
    let server = MockServer::start().await;
    mount_scheme(&server, "GLOBAL").await;
    mount_assign(&server, "classic", json!({"id": 7, "name": "Old"}), 0).await;
    let jira = client(&server);
    let plan = jira.plan_workflow_scheme_assign("PROJ", 500).await.unwrap();
    assert_eq!(plan.project.named(), "PROJ (Project)");
    assert_eq!(
        plan.replacing(),
        ", replacing workflow scheme \"Old\" (ID 7)"
    );
    assert_eq!(
        plan.workflows,
        ["Default workflow: \"Default flow\"", "Bug: \"Bug flow\""]
    );
    assert!(!plan.unchanged);
    Mock::given(method("PUT"))
        .and(path("/rest/api/3/workflowscheme/project"))
        .and(body_json(
            json!({"projectId": "10001", "workflowSchemeId": "500"}),
        ))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    jira.send_workflow_scheme_assign(&plan).await.unwrap();
}

#[tokio::test]
async fn an_assignment_of_the_default_scheme_or_the_same_one() {
    let server = MockServer::start().await;
    mount_scheme(&server, "GLOBAL").await;
    mount_assign(
        &server,
        "classic",
        json!({"name": "Default Workflow Scheme"}),
        0,
    )
    .await;
    let plan = client(&server)
        .plan_workflow_scheme_assign("PROJ", 500)
        .await
        .unwrap();
    assert_eq!(
        plan.replacing(),
        ", replacing Jira's Default Workflow Scheme"
    );

    // The scheme the project uses already is not refused for its issues.
    let server = MockServer::start().await;
    mount_scheme(&server, "GLOBAL").await;
    mount_assign(&server, "classic", json!({"id": 500, "name": "Flows"}), 1).await;
    let plan = client(&server)
        .plan_workflow_scheme_assign("PROJ", 500)
        .await
        .unwrap();
    assert!(plan.unchanged);
}

#[tokio::test]
async fn an_assignment_is_refused_where_jira_cannot_make_it() {
    for (style, issues, scope, wanted) in [
        ("classic", 1, "GLOBAL", "has issues"),
        ("next-gen", 0, "GLOBAL", "takes no workflow scheme"),
        ("classic", 0, "PROJECT", "team-managed project's own"),
    ] {
        let server = MockServer::start().await;
        mount_scheme(&server, scope).await;
        mount_assign(&server, style, json!({"id": 7, "name": "Old"}), issues).await;
        let error = client(&server)
            .plan_workflow_scheme_assign("PROJ", 500)
            .await
            .unwrap_err();
        assert!(error.to_string().contains(wanted), "{error}");
    }
    let server = MockServer::start().await;
    let error = client(&server)
        .plan_workflow_scheme_assign(" ", 500)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("must not be empty"), "{error}");
}

#[tokio::test]
async fn server_and_data_center_are_refused_before_anything_is_sent() {
    let server = MockServer::start().await;
    let jira = AtlassianClient::with_auth(
        &server.uri(),
        &crate::atlassian::auth::AtlassianAuth::Bearer {
            token: "pat".to_string().into(),
        },
    )
    .unwrap();
    let errors = [
        jira.plan_workflow_scheme_create(&NewWorkflowScheme::default())
            .await
            .map(|_| ()),
        jira.plan_workflow_scheme_update(500, &unmap_bug(&[]))
            .await
            .map(|_| ()),
        jira.plan_workflow_scheme_delete(500).await.map(|_| ()),
        jira.plan_workflow_scheme_assign("PROJ", 500)
            .await
            .map(|_| ()),
    ];
    for result in errors {
        let error = result.unwrap_err().to_string();
        assert!(error.contains("Cloud"), "{error}");
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}
