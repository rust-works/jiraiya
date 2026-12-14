use std::io::Cursor;

use serde_json::json;
use wiremock::{MockServer, ResponseTemplate};

use super::*;
use crate::atlassian::jira_workflow_scheme_write::tests::{
    client, mount, mount_assign, mount_scheme, mount_site, mount_update, mount_usage,
    redirect_to_task, task,
};
use crate::test_support::atlassian_env::AtlassianEnvGuard;

fn text(out: Vec<u8>) -> String {
    String::from_utf8(out).unwrap()
}

/// How many writes of a scheme `server` was sent.
async fn writes(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| {
            let path = r.url.path();
            r.method.as_str() != "GET"
                && path.starts_with("/rest/api/3/workflowscheme")
                && !path.ends_with("/read")
                && !path.ends_with("/mappings")
        })
        .count()
}

fn create(dry_run: bool) -> SchemeCreateCommand {
    SchemeCreateCommand {
        name: "Flows".to_string(),
        description: None,
        default_workflow: Some("Default flow".to_string()),
        mappings: vec!["Bug=Bug flow".parse().unwrap()],
        dry_run,
    }
}

#[tokio::test]
async fn create_shows_the_request_or_sends_it() {
    let server = MockServer::start().await;
    mount_site(&server).await;
    mount(
        &server,
        "POST",
        "/rest/api/3/workflowscheme",
        ResponseTemplate::new(201).set_body_json(json!({"id": 10150})),
    )
    .await;

    let mut out = Vec::new();
    create(true).run(&client(&server), &mut out).await.unwrap();
    let out = text(out);
    assert!(
        out.contains("Would create workflow scheme \"Flows\"."),
        "{out}"
    );
    assert!(out.contains("POST /rest/api/3/workflowscheme\n"), "{out}");
    assert!(out.contains("- Bug: \"Bug flow\""), "{out}");
    assert_eq!(writes(&server).await, 0);

    let mut out = Vec::new();
    create(false).run(&client(&server), &mut out).await.unwrap();
    let out = text(out);
    assert!(out.contains("(ID: 10150)"), "{out}");
    assert!(out.contains("assign PROJECT --scheme 10150"), "{out}");
}

fn update(moves: &[&str]) -> SchemeUpdateCommand {
    SchemeUpdateCommand {
        id: 500,
        name: None,
        description: None,
        default_workflow: None,
        map: Vec::new(),
        unmap: vec!["Bug".to_string()],
        moves: moves.iter().map(|m| m.parse().unwrap()).collect(),
        dry_run: false,
        force: false,
        no_wait: false,
        timeout: 5,
    }
}

async fn run_update(
    command: &SchemeUpdateCommand,
    server: &MockServer,
    answer: &str,
) -> (Result<()>, String) {
    let mut reader = Cursor::new(answer.as_bytes().to_vec());
    let mut out = Vec::new();
    let result = command
        .run_with_io(&client(server), &mut reader, &mut out)
        .await;
    (result, text(out))
}

#[tokio::test]
async fn update_names_the_projects_before_it_asks() {
    let server = MockServer::start().await;
    mount_update(&server).await;
    mount(
        &server,
        "POST",
        "/rest/api/3/workflowscheme/update",
        ResponseTemplate::new(200),
    )
    .await;

    let (result, out) = run_update(&update(&["3=2"]), &server, "n\n").await;
    result.unwrap();
    assert!(
        out.contains("It applies at once to the project using it: PROJ (Project). [y/N]"),
        "{out}"
    );
    assert!(out.contains("- Bug: \"In Progress\" to \"Done\""), "{out}");
    assert!(out.contains("Cancelled."), "{out}");
    assert_eq!(writes(&server).await, 0);

    let (result, out) = run_update(&update(&["3=2"]), &server, "y\n").await;
    result.unwrap();
    assert!(
        out.ends_with("Updated the workflow scheme \"Flows\" (ID 500).\n"),
        "{out}"
    );
    assert_eq!(writes(&server).await, 1);
}

#[tokio::test]
async fn update_dry_run_and_missing_moves_send_nothing() {
    let server = MockServer::start().await;
    mount_update(&server).await;

    let dry = SchemeUpdateCommand {
        dry_run: true,
        ..update(&[])
    };
    let (result, out) = run_update(&dry, &server, "").await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "The write would be refused: 1 error"
    );
    assert!(out.contains("Problems jiraiya found:"), "{out}");
    assert!(out.contains("PROJ (Project)"), "{out}");
    assert!(
        out.contains("POST /rest/api/3/workflowscheme/update"),
        "{out}"
    );

    let two = SchemeUpdateCommand {
        dry_run: true,
        ..update(&["Task:2=1"])
    };
    let (result, _) = run_update(&two, &server, "").await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "The write would be refused: 2 errors"
    );

    let (result, _) = run_update(&update(&[]), &server, "y\n").await;
    let error = result.unwrap_err().to_string();
    assert!(error.contains("Nothing was written"), "{error}");
    assert_eq!(writes(&server).await, 0);
}

#[tokio::test]
async fn update_that_changes_nothing_says_so() {
    let server = MockServer::start().await;
    mount_scheme(&server, "GLOBAL").await;
    mount_usage(&server, true).await;
    let same = SchemeUpdateCommand {
        name: Some("Flows".to_string()),
        unmap: Vec::new(),
        ..update(&[])
    };
    let (result, out) = run_update(&same, &server, "").await;
    result.unwrap();
    assert!(out.contains("Nothing to update"), "{out}");

    let dry = SchemeUpdateCommand {
        dry_run: true,
        ..same
    };
    let (result, out) = run_update(&dry, &server, "").await;
    result.unwrap();
    assert!(out.contains("nothing would be sent"), "{out}");
    assert!(!out.contains("POST "), "{out}");
}

/// A used scheme whose update Jira answers with task 77, and that task.
async fn server_with_task(status: &str, failed: u64) -> MockServer {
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
    mount(&server, "GET", "/rest/api/3/task/77", task(status, failed)).await;
    server
}

#[tokio::test]
async fn update_is_done_only_when_its_task_is() {
    let forced = SchemeUpdateCommand {
        force: true,
        ..update(&["3=2"])
    };
    let server = server_with_task("COMPLETE", 0).await;
    let (result, out) = run_update(&forced, &server, "").await;
    result.unwrap();
    assert!(out.contains("PROJ (Project)"), "{out}");
    assert!(
        out.contains("Task 77 is complete. Updated the workflow scheme"),
        "{out}"
    );

    for (status, failed, wanted) in [
        ("FAILED", 0, "ended FAILED"),
        ("COMPLETE", 2, "could not move 2 issue(s)"),
    ] {
        let server = server_with_task(status, failed).await;
        let (result, out) = run_update(&forced, &server, "").await;
        let error = result.unwrap_err().to_string();
        assert!(error.contains(wanted), "{error}");
        assert!(!out.contains("Updated the"), "{out}");
    }

    let server = server_with_task("RUNNING", 0).await;
    let impatient = SchemeUpdateCommand {
        timeout: 0,
        force: true,
        ..update(&["3=2"])
    };
    let (result, out) = run_update(&impatient, &server, "").await;
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("not known to be finished"), "{error}");
    assert!(error.contains("has not finished"), "{error}");
    assert!(!out.contains("Updated the"), "{out}");

    let unwaited = SchemeUpdateCommand {
        no_wait: true,
        force: true,
        ..update(&["3=2"])
    };
    let (result, out) = run_update(&unwaited, &server, "").await;
    result.unwrap();
    assert!(out.contains("not finished until that task is"), "{out}");
    assert!(!out.contains("Updated the"), "{out}");
}

async fn run_delete(
    command: &SchemeDeleteCommand,
    server: &MockServer,
    answer: &str,
) -> (Result<()>, String) {
    let mut reader = Cursor::new(answer.as_bytes().to_vec());
    let mut out = Vec::new();
    let result = command
        .run_with_io(&client(server), &mut reader, &mut out)
        .await;
    (result, text(out))
}

#[tokio::test]
async fn delete_asks_first() {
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
    let delete = |dry_run, force| SchemeDeleteCommand {
        id: 500,
        dry_run,
        force,
    };

    let (result, out) = run_delete(&delete(true, false), &server, "").await;
    result.unwrap();
    assert!(
        out.contains("DELETE /rest/api/3/workflowscheme/500"),
        "{out}"
    );
    let (result, _) = run_delete(&delete(false, false), &server, "n\n").await;
    result.unwrap();
    assert_eq!(writes(&server).await, 0);
    for (command, answer) in [(delete(false, false), "y\n"), (delete(false, true), "")] {
        let (result, out) = run_delete(&command, &server, answer).await;
        result.unwrap();
        assert!(
            out.contains("Deleted the workflow scheme \"Flows\""),
            "{out}"
        );
    }
    assert_eq!(writes(&server).await, 2);
}

async fn run_assign(
    command: &SchemeAssignCommand,
    server: &MockServer,
    answer: &str,
) -> (Result<()>, String) {
    let mut reader = Cursor::new(answer.as_bytes().to_vec());
    let mut out = Vec::new();
    let result = command
        .run_with_io(&client(server), &mut reader, &mut out)
        .await;
    (result, text(out))
}

fn assign(dry_run: bool) -> SchemeAssignCommand {
    SchemeAssignCommand {
        project: "PROJ".to_string(),
        scheme: 500,
        dry_run,
        force: false,
    }
}

#[tokio::test]
async fn assign_names_the_project_before_it_asks() {
    let server = MockServer::start().await;
    mount_scheme(&server, "GLOBAL").await;
    mount_assign(&server, "classic", json!({"id": 7, "name": "Old"}), 0).await;
    // The second read, after the answer, is by project ID.
    mount(
        &server,
        "GET",
        "/rest/api/3/project/10001",
        ResponseTemplate::new(200).set_body_json(
            json!({"id": "10001", "key": "PROJ", "name": "Project", "style": "classic"}),
        ),
    )
    .await;
    mount(
        &server,
        "PUT",
        "/rest/api/3/workflowscheme/project",
        ResponseTemplate::new(204),
    )
    .await;

    let (result, out) = run_assign(&assign(true), &server, "").await;
    result.unwrap();
    assert!(out.contains("Would assign the workflow scheme"), "{out}");
    assert!(
        out.contains("PUT /rest/api/3/workflowscheme/project"),
        "{out}"
    );
    let (result, out) = run_assign(&assign(false), &server, "n\n").await;
    result.unwrap();
    assert!(
        out.contains("to project PROJ (Project), replacing workflow scheme \"Old\" (ID 7)? [y/N]"),
        "{out}"
    );
    assert_eq!(writes(&server).await, 0);
    let (result, out) = run_assign(&assign(false), &server, "y\n").await;
    result.unwrap();
    assert!(out.contains("Assigned the workflow scheme"), "{out}");
    assert_eq!(writes(&server).await, 1);
}

#[tokio::test]
async fn assign_of_the_scheme_already_used_sends_nothing() {
    let server = MockServer::start().await;
    mount_scheme(&server, "GLOBAL").await;
    mount_assign(&server, "classic", json!({"id": 500, "name": "Flows"}), 1).await;
    let (result, out) = run_assign(&assign(false), &server, "").await;
    result.unwrap();
    assert!(out.contains("Nothing to do"), "{out}");
    assert_eq!(writes(&server).await, 0);
}

#[tokio::test]
async fn the_commands_use_the_configured_site() {
    let server = MockServer::start().await;
    mount_site(&server).await;
    mount_scheme(&server, "GLOBAL").await;
    mount_usage(&server, false).await;
    mount_assign(&server, "classic", json!({"id": 500, "name": "Flows"}), 0).await;
    let _env = AtlassianEnvGuard::new(&server.uri(), "u@example.com", "tok");

    create(true).execute().await.unwrap();
    SchemeUpdateCommand {
        dry_run: true,
        name: Some("Other".to_string()),
        unmap: Vec::new(),
        ..update(&[])
    }
    .execute()
    .await
    .unwrap();
    SchemeDeleteCommand {
        id: 500,
        dry_run: true,
        force: false,
    }
    .execute()
    .await
    .unwrap();
    assign(true).execute().await.unwrap();
    assert_eq!(writes(&server).await, 0);
}
