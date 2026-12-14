use serde_json::json;
use wiremock::{MockServer, ResponseTemplate};

use super::*;
use crate::atlassian::jira_workflow_scheme_write::tests::{
    client, mount, mount_assign, mount_scheme, mount_site, mount_update, mount_usage,
    redirect_to_task, task,
};
use crate::test_support::atlassian_env::AtlassianEnvGuard;

fn params<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> T {
    serde_json::from_value(value).unwrap()
}

#[tokio::test]
async fn create_returns_the_request_or_the_new_scheme() {
    let server = MockServer::start().await;
    mount_site(&server).await;
    mount(
        &server,
        "POST",
        "/rest/api/3/workflowscheme",
        ResponseTemplate::new(201).set_body_json(json!({"id": 10150})),
    )
    .await;
    let jira = client(&server);
    let create = |dry_run| {
        params::<JiraWorkflowSchemeCreateParams>(json!({
            "name": "Flows", "default_workflow": "Default flow",
            "mappings": {"Bug": "Bug flow"}, "dry_run": dry_run
        }))
    };
    let yaml = workflow_scheme_create_yaml(&jira, &create(true))
        .await
        .unwrap();
    assert!(yaml.contains("path: /rest/api/3/workflowscheme"), "{yaml}");
    let yaml = workflow_scheme_create_yaml(&jira, &create(false))
        .await
        .unwrap();
    assert!(yaml.contains("status: created"), "{yaml}");
    assert!(yaml.contains("id: 10150"), "{yaml}");
    assert!(yaml.contains("name: Bug flow"), "{yaml}");
}

fn update(extra: serde_json::Value) -> JiraWorkflowSchemeUpdateParams {
    let mut value = json!({
        "scheme_id": 500, "unmap": ["Bug"], "confirm": true,
        "status_moves": [{"from": "In Progress", "to": "Done"}]
    });
    for (key, field) in extra.as_object().unwrap() {
        value[key] = field.clone();
    }
    params(value)
}

#[tokio::test]
async fn update_needs_confirm_and_a_dry_run_names_the_projects() {
    let server = MockServer::start().await;
    mount_update(&server).await;
    let jira = client(&server);

    let error = workflow_scheme_update_yaml(&jira, &update(json!({"confirm": false})))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("confirm: true"), "{error}");
    assert!(server.received_requests().await.unwrap().is_empty());

    let dry = update(json!({"confirm": false, "dry_run": true, "status_moves": []}));
    let yaml = workflow_scheme_update_yaml(&jira, &dry).await.unwrap();
    assert!(yaml.contains("key: PROJ"), "{yaml}");
    assert!(yaml.contains("problems:"), "{yaml}");

    let same = update(json!({
        "confirm": false, "dry_run": true, "unmap": [], "status_moves": [], "name": "Flows"
    }));
    let yaml = workflow_scheme_update_yaml(&jira, &same).await.unwrap();
    assert!(yaml.contains("Nothing to change"), "{yaml}");
    let same = update(json!({"unmap": [], "status_moves": [], "name": "Flows"}));
    let yaml = workflow_scheme_update_yaml(&jira, &same).await.unwrap();
    assert!(yaml.contains("status: unchanged"), "{yaml}");

    let error = workflow_scheme_update_yaml(&jira, &update(json!({"status_moves": []})))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Nothing was written"), "{error}");
}

#[test]
fn a_misspelled_field_of_a_status_move_is_refused() {
    let result: Result<JiraStatusMove, _> =
        serde_json::from_value(json!({"from": "a", "to": "b", "issueType": "Bug"}));
    assert!(result.is_err());
}

#[tokio::test]
async fn update_says_updated_only_when_nothing_is_left_to_do() {
    for (task_status, failed, extra, wanted) in [
        ("COMPLETE", 0, json!({}), "status: updated"),
        ("COMPLETE", 1, json!({}), "status: failed"),
        ("FAILED", 0, json!({}), "status: failed"),
        (
            "RUNNING",
            0,
            json!({"timeout_seconds": 0}),
            "status: unfinished",
        ),
        ("COMPLETE", 0, json!({"wait": false}), "status: unfinished"),
    ] {
        let server = MockServer::start().await;
        mount_update(&server).await;
        let redirect = redirect_to_task(&server);
        mount(
            &server,
            "POST",
            "/rest/api/3/workflowscheme/update",
            redirect,
        )
        .await;
        mount(
            &server,
            "GET",
            "/rest/api/3/task/77",
            task(task_status, failed),
        )
        .await;
        let yaml = workflow_scheme_update_yaml(&client(&server), &update(extra))
            .await
            .unwrap();
        assert!(yaml.contains(wanted), "{yaml}");
        assert!(yaml.contains("task_id: '77'"), "{yaml}");
        assert_eq!(yaml.contains("failure:"), wanted != "status: updated");
    }

    // A task that cannot be read leaves the update unfinished.
    let server = MockServer::start().await;
    mount_update(&server).await;
    let redirect = redirect_to_task(&server);
    mount(
        &server,
        "POST",
        "/rest/api/3/workflowscheme/update",
        redirect,
    )
    .await;
    let yaml = workflow_scheme_update_yaml(&client(&server), &update(json!({})))
        .await
        .unwrap();
    assert!(yaml.contains("status: unfinished"), "{yaml}");
    assert!(yaml.contains("waiting for task 77 failed"), "{yaml}");

    // No task: done.
    let server = MockServer::start().await;
    mount_update(&server).await;
    mount(
        &server,
        "POST",
        "/rest/api/3/workflowscheme/update",
        ResponseTemplate::new(200),
    )
    .await;
    let yaml = workflow_scheme_update_yaml(&client(&server), &update(json!({})))
        .await
        .unwrap();
    assert!(yaml.contains("status: updated"), "{yaml}");
    assert!(!yaml.contains("task_id"), "{yaml}");
}

#[tokio::test]
async fn delete_needs_confirm() {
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
    let delete = |extra: serde_json::Value| {
        let mut value = json!({"scheme_id": 500});
        for (key, field) in extra.as_object().unwrap() {
            value[key] = field.clone();
        }
        params::<JiraWorkflowSchemeDeleteParams>(value)
    };
    let error = workflow_scheme_delete_yaml(&jira, &delete(json!({})))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("confirm: true"), "{error}");
    let yaml = workflow_scheme_delete_yaml(&jira, &delete(json!({"dry_run": true})))
        .await
        .unwrap();
    assert!(yaml.contains("would be deleted"), "{yaml}");
    let yaml = workflow_scheme_delete_yaml(&jira, &delete(json!({"confirm": true})))
        .await
        .unwrap();
    assert!(yaml.contains("status: deleted"), "{yaml}");
}

#[tokio::test]
async fn assign_needs_confirm() {
    let server = MockServer::start().await;
    mount_scheme(&server, "GLOBAL").await;
    mount_assign(&server, "classic", json!({"id": 7, "name": "Old"}), 0).await;
    mount(
        &server,
        "PUT",
        "/rest/api/3/workflowscheme/project",
        ResponseTemplate::new(204),
    )
    .await;
    let jira = client(&server);
    let assign = |confirm, dry_run| {
        params::<JiraWorkflowSchemeAssignParams>(json!({
            "project": "PROJ", "scheme_id": 500, "confirm": confirm, "dry_run": dry_run
        }))
    };
    let error = workflow_scheme_assign_yaml(&jira, &assign(false, false))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("confirm: true"), "{error}");
    let yaml = workflow_scheme_assign_yaml(&jira, &assign(false, true))
        .await
        .unwrap();
    assert!(yaml.contains("Would assign"), "{yaml}");
    let yaml = workflow_scheme_assign_yaml(&jira, &assign(true, false))
        .await
        .unwrap();
    assert!(yaml.contains("status: assigned"), "{yaml}");
    assert!(yaml.contains("replaced: workflow scheme"), "{yaml}");
}

#[tokio::test]
async fn the_tool_handlers_use_the_configured_site() {
    let server = MockServer::start().await;
    mount_site(&server).await;
    mount_scheme(&server, "GLOBAL").await;
    mount_usage(&server, false).await;
    mount_assign(&server, "classic", json!({"id": 500, "name": "Flows"}), 0).await;
    let _env = AtlassianEnvGuard::new(&server.uri(), "u@example.com", "tok");
    let mcp = JiraiyaServer::new();

    let shown = mcp
        .jira_workflow_scheme_create(Parameters(params(
            json!({"name": "Flows", "dry_run": true}),
        )))
        .await;
    assert!(shown.is_ok(), "{shown:?}");
    let shown = mcp
        .jira_workflow_scheme_update(Parameters(params(
            json!({"scheme_id": 500, "name": "Other", "dry_run": true}),
        )))
        .await;
    assert!(shown.is_ok(), "{shown:?}");
    let shown = mcp
        .jira_workflow_scheme_delete(Parameters(params(
            json!({"scheme_id": 500, "dry_run": true}),
        )))
        .await;
    assert!(shown.is_ok(), "{shown:?}");
    // The project uses the scheme already, so nothing is sent.
    let shown = mcp
        .jira_workflow_scheme_assign(Parameters(params(
            json!({"project": "PROJ", "scheme_id": 500, "confirm": true}),
        )))
        .await;
    assert!(shown.is_ok(), "{shown:?}");
}
