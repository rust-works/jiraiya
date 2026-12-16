use rmcp::handler::server::wrapper::Parameters;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use wiremock::MockServer;

use super::*;
use crate::atlassian::jira_workflow_write::test_fixtures::{
    client, copy_export, copy_screens_site, export, mount, mount_statuses, mount_usages,
    mount_validation, mount_workflow, screen_site, site, writes, COPY_ID, ID,
};
use crate::mcp::cancel::with_task_call;

fn params<T: for<'de> Deserialize<'de>>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}

/// The export without its `Done` validator, as text.
fn ungated() -> String {
    let mut document = export();
    document["workflows"][0]["transitions"][1]["validators"] = json!([]);
    document.to_string()
}

fn parsed(yaml: &str) -> Value {
    serde_norway::from_str(yaml).unwrap()
}

async fn mount_update(server: &MockServer, task: Option<&str>) {
    mount(
        server,
        "POST",
        "/rest/api/3/workflows/update",
        200,
        json!({"taskId": task, "workflows": [
            {"id": ID, "name": "Gate", "version": {"versionNumber": 4}}
        ]}),
    )
    .await;
}

async fn update(server: &MockServer, arguments: Value) -> Result<Value> {
    workflow_update_yaml(&client(server), &params(arguments))
        .await
        .map(|yaml| parsed(&yaml))
}

#[tokio::test]
async fn update_and_delete_need_confirm_before_anything_is_read() {
    let server = JiraiyaServer::new();
    let error = server
        .jira_workflow_update(Parameters(params(json!({"definition": "{}"}))))
        .await
        .unwrap_err();
    assert!(error.message.contains("dry_run: true"), "{}", error.message);
    let error = server
        .jira_workflow_delete(Parameters(params(json!({"workflow": "Gate"}))))
        .await
        .unwrap_err();
    assert!(error.message.contains("confirm: true"), "{}", error.message);
}

#[tokio::test]
async fn update_dry_run_names_the_changes_projects_and_validation() {
    let server = site(&[("10", "AAA")]).await;
    let report = update(&server, json!({"definition": ungated(), "dry_run": true}))
        .await
        .unwrap();
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["projects"][0]["key"], "AAA");
    assert_eq!(
        report["changes"][0],
        "Transition \"Done\" (ID 31): removes validator system:validate-field-value"
    );
    assert!(report["outcome"]
        .as_str()
        .unwrap()
        .contains("AAA (AAA project)"));
    assert_eq!(report["path"], "/rest/api/3/workflows/update");

    let report = update(
        &server,
        json!({"definition": export().to_string(), "dry_run": true}),
    )
    .await
    .unwrap();
    assert!(report["outcome"]
        .as_str()
        .unwrap()
        .starts_with("Nothing to change"));
    assert!(writes(&server).await.is_empty());
}

#[tokio::test]
async fn update_reports_what_it_did_and_its_task() {
    let server = site(&[("10", "AAA")]).await;
    mount_update(&server, Some("77")).await;
    mount(
        &server,
        "GET",
        "/rest/api/3/task/77",
        200,
        json!({"id": "77", "status": "DEAD"}),
    )
    .await;
    let report = update(&server, json!({"definition": ungated(), "confirm": true}))
        .await
        .unwrap();
    assert_eq!(report["status"], "updated");
    assert_eq!(report["version_number"], 4);
    assert_eq!(report["task_id"], "77");
    assert_eq!(report["task"]["status"], "DEAD");
    assert!(report["failure"].as_str().unwrap().contains("ended DEAD"));
    assert_eq!(report["projects"][0]["key"], "AAA");

    let report = update(
        &server,
        json!({"definition": ungated(), "confirm": true, "wait": false}),
    )
    .await
    .unwrap();
    assert_eq!(report["task_id"], "77");
    assert!(report.get("task").is_none());

    let report = update(
        &server,
        json!({"definition": export().to_string(), "confirm": true}),
    )
    .await
    .unwrap();
    assert_eq!(report["status"], "unchanged");
}

#[tokio::test]
async fn a_completed_task_that_left_issues_behind_is_a_failure() {
    let server = site(&[]).await;
    mount_update(&server, Some("77")).await;
    mount(
        &server,
        "GET",
        "/rest/api/3/task/77",
        200,
        json!({"id": "77", "status": "COMPLETE", "result": {"numberOfFailedIssues": 2}}),
    )
    .await;
    let report = update(&server, json!({"definition": ungated(), "confirm": true}))
        .await
        .unwrap();
    assert!(report["failure"]
        .as_str()
        .unwrap()
        .contains("could not move 2 issue(s)"));
    assert_eq!(report["task"]["result"]["numberOfFailedIssues"], 2);
}

#[tokio::test]
async fn a_task_that_cannot_be_read_keeps_its_id_in_the_answer() {
    let server = site(&[]).await;
    mount_update(&server, Some("77")).await;
    let report = update(&server, json!({"definition": ungated(), "confirm": true}))
        .await
        .unwrap();
    assert_eq!(report["task_id"], "77");
    assert!(report["failure"]
        .as_str()
        .unwrap()
        .contains("waiting for task 77 failed"));
}

#[tokio::test]
async fn a_cancelled_call_sends_no_update() {
    let server = site(&[]).await;
    mount_update(&server, None).await;
    let token = CancellationToken::new();
    token.cancel();
    let cancelled = update(&server, json!({"definition": ungated(), "confirm": true}));
    let error = with_task_call(TaskCall::with_token(token), Box::pin(cancelled))
        .await
        .unwrap_err();
    assert!(error.is::<Cancelled>(), "{error}");
    assert!(writes(&server).await.is_empty());
}

#[tokio::test]
async fn create_and_copy_dry_run_and_write() {
    let server = site(&[]).await;
    mount(
        &server,
        "POST",
        "/rest/api/3/workflows/create",
        200,
        json!({"workflows": [{"id": "new-id", "name": "Mine"}]}),
    )
    .await;
    mount(
        &server,
        "POST",
        "/rest/api/3/workflows/copy",
        200,
        json!({"workflows": [{"id": "copy-id", "name": "Mine"}]}),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("flow.json");
    std::fs::write(&file, export().to_string()).unwrap();
    let client = client(&server);

    let create = |dry_run: bool| {
        params(json!({"definition_path": file, "name": "Mine", "dry_run": dry_run}))
    };
    let report = parsed(&workflow_create_yaml(&client, &create(true)).await.unwrap());
    assert_eq!(report["outcome"], "Would create workflow \"Mine\".");
    assert_eq!(report["body"]["workflows"][0]["name"], "Mine");
    assert!(writes(&server).await.is_empty());
    let report = parsed(&workflow_create_yaml(&client, &create(false)).await.unwrap());
    assert_eq!(report["status"], "created");
    assert_eq!(report["id"], "new-id");

    let copy =
        |dry_run: bool| params(json!({"workflow": "Gate", "name": "Mine", "dry_run": dry_run}));
    let report = parsed(&workflow_copy_yaml(&client, &copy(true)).await.unwrap());
    assert_eq!(report["path"], "/rest/api/3/workflows/copy");
    let report = parsed(&workflow_copy_yaml(&client, &copy(false)).await.unwrap());
    assert_eq!(report["id"], "copy-id");

    assert!(
        workflow_copy_yaml(&client, &params(json!({"name": "Mine"})))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_copy_with_copy_screens_previews_and_reports_the_new_screens() {
    let copy = |dry_run: bool| {
        params(json!({
            "workflow": "Gate", "name": "Gate 2", "copy_screens": true, "dry_run": dry_run
        }))
    };
    let server = copy_screens_site().await;
    let client = client(&server);
    let report = parsed(&workflow_copy_yaml(&client, &copy(true)).await.unwrap());
    assert_eq!(report["dry_run"], true);
    assert_eq!(
        report["outcome"],
        "Would copy workflow \"Gate\" to \"Gate 2\". It would get copies of 2 transition screen(s)."
    );
    assert_eq!(report["path"], "/rest/api/3/workflows/copy");
    assert_eq!(
        report["warnings"][0],
        "Would copy screen 10021 \"Create screen\" to a new screen \"Create screen (Gate 2)\": 1 \
         tab(s), 1 field(s)"
    );
    assert_eq!(report["warnings"].as_array().unwrap().len(), 5);
    assert!(writes(&server).await.is_empty());

    let report = parsed(&workflow_copy_yaml(&client, &copy(false)).await.unwrap());
    assert_eq!(report["status"], "copied");
    assert_eq!(report["shared_screens"], json!([]));
    assert_eq!(report["copied_screens"][1]["id"], 41);
    assert_eq!(report["copied_screens"][1]["source_screen_id"], 10022);
    assert_eq!(
        report["transitions"][2],
        json!({"transition_id": "41", "transition_name": "Reopen",
               "source_screen_id": "10021", "screen_id": "40"})
    );
    assert!(report["screens_note"]
        .as_str()
        .unwrap()
        .starts_with("The new workflow shows no transition screen of the source."));
    assert!(report.get("warnings").is_none());
}

#[tokio::test]
async fn a_copy_with_copy_screens_of_a_workflow_with_none_says_so() {
    let server = site(&[]).await;
    let report = parsed(
        &workflow_copy_yaml(
            &client(&server),
            &params(json!({
                "workflow": "Gate", "name": "Mine", "copy_screens": true, "dry_run": true
            })),
        )
        .await
        .unwrap(),
    );
    assert!(report["outcome"]
        .as_str()
        .unwrap()
        .ends_with("The copy shares no transition screens with the source."));
    assert!(report.get("warnings").is_none());
    assert!(writes(&server).await.is_empty());
}

#[tokio::test]
async fn a_copy_with_copy_screens_that_cannot_be_read_back_leaves_out_shared_screens() {
    let server = copy_screens_site().await;
    // Two reads serve the update; the third is the read-back.
    for (response, times, priority) in [
        (
            wiremock::ResponseTemplate::new(200).set_body_json(copy_export("10021", "10022")),
            2,
            1,
        ),
        (wiremock::ResponseTemplate::new(500), u64::MAX, 2),
    ] {
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/workflows"))
            .and(wiremock::matchers::body_partial_json(
                json!({"workflowIds": [COPY_ID]}),
            ))
            .respond_with(response)
            .up_to_n_times(times)
            .with_priority(priority)
            .mount(&server)
            .await;
    }
    let report = parsed(
        &workflow_copy_yaml(
            &client(&server),
            &params(json!({"workflow": "Gate", "name": "Gate 2", "copy_screens": true})),
        )
        .await
        .unwrap(),
    );
    assert!(report.get("shared_screens").is_none(), "{report}");
    assert!(report["warnings"][0]
        .as_str()
        .unwrap()
        .contains("could not be read back"));
    assert!(report["screens_note"]
        .as_str()
        .unwrap()
        .contains("could not be confirmed"));
}

#[tokio::test]
async fn a_cancelled_copy_with_copy_screens_writes_nothing() {
    let server = copy_screens_site().await;
    let token = CancellationToken::new();
    token.cancel();
    let error = with_task_call(
        TaskCall::with_token(token),
        workflow_copy_yaml(
            &client(&server),
            &params(json!({"workflow": "Gate", "name": "Gate 2", "copy_screens": true})),
        ),
    )
    .await
    .unwrap_err();
    assert!(error.is::<Cancelled>(), "{error:#}");
    assert!(writes(&server).await.is_empty());
}

#[tokio::test]
async fn a_copy_says_which_transition_screens_it_shares_with_the_source() {
    let copy =
        |dry_run: bool| params(json!({"workflow": "Gate", "name": "Mine", "dry_run": dry_run}));

    let server = screen_site().await;
    let client = client(&server);
    let report = parsed(&workflow_copy_yaml(&client, &copy(true)).await.unwrap());
    assert_eq!(report["dry_run"], true);
    assert!(report["outcome"]
        .as_str()
        .unwrap()
        .starts_with("Would copy workflow \"Gate\" to \"Mine\". The copy keeps the source's"));
    assert_eq!(
        report["warnings"],
        json!([
            "Shared with the source: Transition \"Create\" (ID 1): screen 10021",
            "Shared with the source: Transition \"Done\" (ID 31): screen 10022"
        ])
    );
    assert!(report["outcome"]
        .as_str()
        .unwrap()
        .contains("jira_workflow_export"));
    assert!(!report["outcome"].as_str().unwrap().contains("user guide"));
    assert_eq!(report["body"]["workflowId"], ID);
    assert!(writes(&server).await.is_empty());

    let report = parsed(&workflow_copy_yaml(&client, &copy(false)).await.unwrap());
    assert_eq!(report["status"], "copied");
    assert_eq!(report["id"], "copy-id");
    assert_eq!(
        report["shared_screens"],
        json!([
            {"transition_id": "1", "transition_name": "Create", "screen_id": "10021"},
            {"transition_id": "31", "transition_name": "Done", "screen_id": "10022"}
        ])
    );
    let note = report["screens_note"].as_str().unwrap();
    assert!(note.contains("changes both workflows"));
    assert!(note.contains("jira_workflow_update") && !note.contains("user guide"));
    assert!(report["warnings"].is_null());

    // With no screen the lists are empty, and the note says so.
    let server = site(&[]).await;
    mount(
        &server,
        "POST",
        "/rest/api/3/workflows/copy",
        200,
        json!({"workflows": [{"id": "copy-id", "name": "Mine"}]}),
    )
    .await;
    let client = crate::atlassian::jira_workflow_write::test_fixtures::client(&server);
    let report = parsed(&workflow_copy_yaml(&client, &copy(true)).await.unwrap());
    assert!(report.get("warnings").is_none());
    assert!(report["outcome"]
        .as_str()
        .unwrap()
        .ends_with("The copy shares no transition screens with the source."));
    let report = parsed(&workflow_copy_yaml(&client, &copy(false)).await.unwrap());
    assert_eq!(report["shared_screens"], json!([]));
    assert_eq!(
        report["screens_note"],
        "The copy shares no transition screens with the source."
    );
}

#[tokio::test]
async fn validate_says_whether_the_definition_is_valid() {
    let server = MockServer::start().await;
    mount_workflow(&server, &export()).await;
    mount_statuses(&server).await;
    mount_usages(&server, &[], &[]).await;
    mount_validation(&server, json!([{"level": "WARNING", "message": "Hmm"}])).await;
    let client = client(&server);
    for write in ["create", "update"] {
        let report = parsed(
            &workflow_validate_yaml(
                &client,
                &params(json!({"definition": export().to_string(), "for": write})),
            )
            .await
            .unwrap(),
        );
        assert_eq!(report["valid"], true, "{write}");
        assert_eq!(report["validation"][0]["message"], "Hmm");
    }
    let error = workflow_validate_yaml(
        &client,
        &params(json!({"definition": "{}", "for": "update", "name": "x"})),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("`name` is only for"));
}

#[tokio::test]
async fn delete_dry_run_and_delete() {
    let server = site(&[]).await;
    mount(
        &server,
        "DELETE",
        &format!("/rest/api/3/workflow/{ID}"),
        204,
        json!({}),
    )
    .await;
    let client = client(&server);
    let report = parsed(
        &workflow_delete_yaml(
            &client,
            &params(json!({"workflow": "Gate", "dry_run": true})),
        )
        .await
        .unwrap(),
    );
    assert_eq!(report["method"], "DELETE");
    assert!(writes(&server).await.is_empty());
    let report = parsed(
        &workflow_delete_yaml(
            &client,
            &params(json!({"workflow": "Gate", "confirm": true})),
        )
        .await
        .unwrap(),
    );
    assert_eq!(report["status"], "deleted");
    assert_eq!(report["id"], ID);
}

#[tokio::test]
async fn each_tool_answers_from_the_environments_credentials() {
    let server = site(&[]).await;
    let _env =
        crate::test_support::atlassian_env::AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
    let definition = export().to_string();
    let jiraiya = JiraiyaServer::new();

    let results = [
        jiraiya
            .jira_workflow_copy(Parameters(params(
                json!({"workflow": "Gate", "name": "Mine", "dry_run": true}),
            )))
            .await,
        jiraiya
            .jira_workflow_create(Parameters(params(
                json!({"definition": definition, "name": "Mine", "dry_run": true}),
            )))
            .await,
        jiraiya
            .jira_workflow_update(Parameters(params(
                json!({"definition": definition, "dry_run": true}),
            )))
            .await,
        jiraiya
            .jira_workflow_validate(Parameters(params(
                json!({"definition": definition, "for": "update"}),
            )))
            .await,
        jiraiya
            .jira_workflow_delete(Parameters(params(
                json!({"workflow": "Gate", "dry_run": true}),
            )))
            .await,
    ];
    for result in results {
        assert_ne!(result.unwrap().is_error, Some(true));
    }
    assert!(writes(&server).await.is_empty());
}
