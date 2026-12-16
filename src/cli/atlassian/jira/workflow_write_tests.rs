use std::io::Cursor;

use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::super::workflow::WorkflowCommand;
use super::*;
use crate::atlassian::jira_workflow_write::test_fixtures::{
    client, copy_screens_site, export, mount, mount_statuses, mount_usages, mount_validation,
    mount_workflow, screen_site, site, writes, ID,
};

fn parse<C: Parser>(args: &[&str]) -> C {
    C::try_parse_from(std::iter::once("cmd").chain(args.iter().copied())).unwrap()
}

fn definition(edit: impl FnOnce(&mut Value)) -> WorkflowDefinition {
    let mut document = export();
    edit(&mut document);
    WorkflowDefinition::parse(&document.to_string()).unwrap()
}

/// The export without its `Done` validator.
fn ungated() -> WorkflowDefinition {
    definition(|d| d["workflows"][0]["transitions"][1]["validators"] = json!([]))
}

fn text(out: Vec<u8>) -> String {
    String::from_utf8(out).unwrap()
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

async fn run_update(
    server: &MockServer,
    args: &[&str],
    definition: &WorkflowDefinition,
    answer: &str,
) -> (String, Result<()>) {
    let command: WorkflowUpdateCommand = parse(args);
    let mut out = Vec::new();
    let result = command
        .run_with_io(
            &client(server),
            definition,
            &mut Cursor::new(answer.as_bytes().to_vec()),
            &mut out,
        )
        .await;
    (text(out), result)
}

#[tokio::test]
async fn an_update_shows_the_changes_and_projects_before_it_asks() {
    let server = site(&[("10", "AAA")]).await;
    mount_update(&server, None).await;

    let (out, result) = run_update(&server, &["f"], &ungated(), "n\n").await;
    result.unwrap();
    assert_eq!(
        out,
        "Changes:\n  - Transition \"Done\" (ID 31): removes validator \
         system:validate-field-value\nUpdate the workflow \"Gate\" (version 3)? It applies at \
         once to the project using it: AAA (AAA project). [y/N] Cancelled.\n"
    );
    assert!(writes(&server).await.is_empty());

    let (out, result) = run_update(&server, &["f"], &ungated(), "y\n").await;
    result.unwrap();
    assert!(out.ends_with("Updated the workflow \"Gate\" (version 3), now at version 4.\n"));
    assert_eq!(writes(&server).await, ["POST /rest/api/3/workflows/update"]);
}

#[tokio::test]
async fn a_forced_update_still_says_whom_it_reaches() {
    let server = site(&[("10", "AAA"), ("11", "BBB")]).await;
    mount_update(&server, None).await;
    let (out, result) = run_update(&server, &["f", "--force"], &ungated(), "").await;
    result.unwrap();
    assert!(out.contains("It applies at once to the 2 projects using it: AAA (AAA project), BBB"));
}

#[tokio::test]
async fn an_update_that_changes_nothing_sends_nothing() {
    let server = site(&[]).await;
    let (out, result) = run_update(&server, &["f"], &definition(|_| {}), "").await;
    result.unwrap();
    assert_eq!(
        out,
        "Nothing to update: the workflow \"Gate\" (version 3) is already as the file says.\n"
    );
    let (out, result) = run_update(&server, &["f", "--dry-run"], &definition(|_| {}), "").await;
    result.unwrap();
    assert!(out.contains("Nothing to change, so nothing would be sent"));
    assert!(!out.contains("POST /rest"));
    assert!(writes(&server).await.is_empty());
}

#[tokio::test]
async fn an_update_dry_run_prints_jiras_errors_and_fails() {
    let server = MockServer::start().await;
    mount_workflow(&server, &export()).await;
    mount_statuses(&server).await;
    mount_usages(&server, &[], &[]).await;
    mount_validation(
        &server,
        json!([
            {"level": "ERROR", "code": "NO", "message": "Cannot"},
            {"level": "WARNING", "message": "Hmm"}
        ]),
    )
    .await;
    let (out, result) = run_update(&server, &["f", "--dry-run"], &ungated(), "").await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "The write would be refused: 1 error"
    );
    assert!(out.contains("Would update the workflow \"Gate\" (version 3)."));
    assert!(out.contains("  ERROR NO: Cannot\n  WARNING Hmm\n"));
    assert!(out.contains("POST /rest/api/3/workflows/update\n{"));

    let (out, result) = run_update(&server, &["f", "--force"], &ungated(), "").await;
    assert!(result.unwrap_err().to_string().contains("Jira: NO: Cannot"));
    assert_eq!(out, "");
    assert!(writes(&server).await.is_empty());
}

#[tokio::test]
async fn a_stale_update_is_refused_without_asking() {
    let server = site(&[]).await;
    let stale = definition(|d| d["workflows"][0]["version"]["versionNumber"] = json!(2));
    let (out, result) = run_update(&server, &["f"], &stale, "y\n").await;
    assert!(result.unwrap_err().to_string().contains("is stale"));
    assert_eq!(out, "");
    assert!(writes(&server).await.is_empty());
}

#[tokio::test]
async fn nothing_is_sent_if_the_projects_change_while_asked() {
    let server = MockServer::start().await;
    mount_workflow(&server, &export()).await;
    mount_statuses(&server).await;
    mount_validation(&server, json!([])).await;
    Mock::given(method("GET"))
        .and(path(format!("/rest/api/3/workflow/{ID}/projectUsages")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"projects": {"values": []}})))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    mount_usages(&server, &["10"], &[]).await;
    mount(
        &server,
        "GET",
        "/rest/api/3/project/search",
        200,
        json!({"values": []}),
    )
    .await;
    let (_, result) = run_update(&server, &["f"], &ungated(), "y\n").await;
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("changed while you were asked"));
    assert!(writes(&server).await.is_empty());
}

#[tokio::test]
async fn an_update_waits_for_its_task_unless_told_not_to() {
    for (status, args, expected, fails) in [
        (
            "COMPLETE",
            &["f", "--force"][..],
            "Task 77 is complete.",
            None,
        ),
        (
            "FAILED",
            &["f", "--force"][..],
            "waiting...",
            Some("Task 77 ended FAILED"),
        ),
        (
            "RUNNING",
            &["f", "--force", "--timeout", "0"][..],
            "waiting...",
            Some("The workflow was updated, but waiting for task 77 failed"),
        ),
        (
            "RUNNING",
            &["f", "--force", "--no-wait"][..],
            "(task 77).",
            None,
        ),
    ] {
        let server = site(&[]).await;
        mount_update(&server, Some("77")).await;
        mount(
            &server,
            "GET",
            "/rest/api/3/task/77",
            200,
            json!({"id": "77", "status": status}),
        )
        .await;
        let (out, result) = run_update(&server, args, &ungated(), "").await;
        assert!(out.contains(expected), "{out}");
        match fails {
            Some(failure) => {
                let error = format!("{:#}", result.unwrap_err());
                assert!(error.contains(failure), "{error}");
            }
            None => result.unwrap(),
        }
    }
}

#[tokio::test]
async fn an_update_whose_task_left_issues_behind_fails() {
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
    let (out, result) = run_update(&server, &["f", "--force"], &ungated(), "").await;
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("could not move 2 issue(s)"), "{error}");
    assert!(error.contains("the change to the workflow,"), "{error}");
    assert!(!out.contains("Task 77 is complete."), "{out}");
}

#[tokio::test]
async fn create_validates_and_creates() {
    let server = site(&[]).await;
    mount(
        &server,
        "POST",
        "/rest/api/3/workflows/create",
        200,
        json!({
            "workflows": [{"id": "new-id", "name": "Mine"}],
            "statuses": [{"id": "70", "name": "Review"}]
        }),
    )
    .await;
    let definition = definition(|d| {
        d["statuses"].as_array_mut().unwrap().push(json!(
            {"statusReference": "r", "name": "Review", "statusCategory": "IN_PROGRESS"}
        ));
    });

    let dry_run: WorkflowCreateCommand = parse(&["f", "--name", "Mine", "--dry-run"]);
    let mut out = Vec::new();
    dry_run
        .run(&client(&server), &definition, &mut out)
        .await
        .unwrap();
    let out = text(out);
    assert!(out.starts_with(
        "Would create workflow \"Mine\".\nNew statuses this would create on the site:\n  - \
         Review\nJira's validation: no errors or warnings.\n\nPOST \
         /rest/api/3/workflows/create\n{"
    ));
    assert!(writes(&server).await.is_empty());

    let create: WorkflowCreateCommand = parse(&["f", "--name", "Mine"]);
    let mut out = Vec::new();
    create
        .run(&client(&server), &definition, &mut out)
        .await
        .unwrap();
    assert_eq!(
        text(out),
        "Created workflow \"Mine\" (ID: new-id).\nNew statuses created on the site:\n  - Review \
         (ID 70)\n"
    );
}

#[tokio::test]
async fn copy_copies_and_its_dry_run_sends_nothing() {
    let server = site(&[]).await;
    mount(
        &server,
        "POST",
        "/rest/api/3/workflows/copy",
        200,
        json!({"workflows": [{"id": "copy-id", "name": "Mine"}]}),
    )
    .await;
    for (args, expected) in [
        (
            &["Gate", "--name", "Mine", "--dry-run"][..],
            "Would copy workflow \"Gate\" to \"Mine\".\nThe copy shares no transition screens with \
             the source.\n\nPOST /rest/api/3/workflows/copy\n{",
        ),
        (
            &["Gate", "--name", "Mine"][..],
            "Copied workflow \"Gate\" to \"Mine\" (ID: copy-id).\nThe copy shares no transition \
             screens with the source.\n",
        ),
    ] {
        let command: WorkflowCopyCommand = parse(args);
        let mut out = Vec::new();
        command.run(&client(&server), &mut out).await.unwrap();
        assert!(text(out).starts_with(expected));
    }
    assert_eq!(writes(&server).await, ["POST /rest/api/3/workflows/copy"]);
}

#[tokio::test]
async fn copy_lists_the_transition_screens_it_shares_with_the_source() {
    let server = screen_site().await;
    let listing = "Transition screens the copy shares with the source:\n  - Transition \
                   \"Create\" (ID 1): screen 10021\n  - Transition \"Done\" (ID 31): screen \
                   10022\nThe copy keeps the source's transition screens, so editing one of them \
                   changes both workflows.";

    let command: WorkflowCopyCommand = parse(&["Gate", "--name", "Mine", "--dry-run"]);
    let mut out = Vec::new();
    command.run(&client(&server), &mut out).await.unwrap();
    let out = text(out);
    assert!(
        out.starts_with(&format!(
            "Would copy workflow \"Gate\" to \"Mine\".\n{listing}"
        )),
        "{out}"
    );
    assert!(out.contains(
        "(see \"Writing workflows\" in the user guide).\n\nPOST /rest/api/3/workflows/copy\n{"
    ));
    assert!(writes(&server).await.is_empty());

    let command: WorkflowCopyCommand = parse(&["Gate", "--name", "Mine"]);
    let mut out = Vec::new();
    command.run(&client(&server), &mut out).await.unwrap();
    let out = text(out);
    assert!(
        out.starts_with(&format!(
            "Copied workflow \"Gate\" to \"Mine\" (ID: copy-id).\n{listing}"
        )),
        "{out}"
    );
    assert_eq!(writes(&server).await, ["POST /rest/api/3/workflows/copy"]);
}

#[tokio::test]
async fn copy_screens_dry_run_lists_the_screens_and_transitions_and_writes_nothing() {
    let server = copy_screens_site().await;
    let command: WorkflowCopyCommand =
        parse(&["Gate", "--name", "Gate 2", "--copy-screens", "--dry-run"]);
    let mut out = Vec::new();
    command.run(&client(&server), &mut out).await.unwrap();
    let out = text(out);
    assert!(
        out.starts_with(
            "Would copy workflow \"Gate\" to \"Gate 2\".\nWould then copy:\n  - screen 10021 \
             \"Create screen\" to a new screen \"Create screen (Gate 2)\": 1 tab(s), 1 field(s)\n"
        ),
        "{out}"
    );
    for expected in [
        "And point these transitions of the new workflow at the copies:\n  - Transition \
         \"Create\" (ID 1): screen 10021 -> a new screen \"Create screen (Gate 2)\"\n",
        "\nPOST /rest/api/3/workflows/copy\n{",
        "POST /rest/api/3/workflows/update with the new workflow's transitions",
    ] {
        assert!(out.contains(expected), "{expected}: {out}");
    }
    assert!(writes(&server).await.is_empty());
}

#[tokio::test]
async fn copy_screens_says_what_it_made() {
    let server = copy_screens_site().await;
    let command: WorkflowCopyCommand = parse(&["Gate", "--name", "Gate 2", "--copy-screens"]);
    let mut out = Vec::new();
    command.run(&client(&server), &mut out).await.unwrap();
    assert_eq!(
        text(out),
        "Copied workflow \"Gate\" to \"Gate 2\" (ID: 99999999-2222-3333-4444-555555555555).\n\
         Transition screens copied for it:\n  \
         - screen 10021 \"Create screen\" to screen 40 \"Create screen (Gate 2)\": 1 tab(s), 1 \
         field(s)\n  \
         - screen 10022 \"Done screen\" to screen 41 \"Done screen (Gate 2)\": 1 tab(s), 1 \
         field(s)\n\
         Transitions of the new workflow that show the copies:\n  \
         - Transition \"Create\" (ID 1): screen 40, copied from screen 10021\n  \
         - Transition \"Done\" (ID 31): screen 41, copied from screen 10022\n  \
         - Transition \"Reopen\" (ID 41): screen 40, copied from screen 10021\n\
         The new workflow shows no transition screen of the source. The source workflow and its \
         screens were only read.\n"
    );
}

#[tokio::test]
async fn copy_screens_of_a_workflow_with_none_says_it_shares_none() {
    let server = site(&[]).await;
    mount(
        &server,
        "POST",
        "/rest/api/3/workflows/copy",
        200,
        json!({"workflows": [{"id": "copy-id", "name": "Mine"}]}),
    )
    .await;
    for (args, expected) in [
        (
            &["Gate", "--name", "Mine", "--copy-screens", "--dry-run"][..],
            "Would copy workflow \"Gate\" to \"Mine\".\nThe copy shares no transition screens \
             with the source.\n\nPOST /rest/api/3/workflows/copy\n{",
        ),
        (
            &["Gate", "--name", "Mine", "--copy-screens"][..],
            "Copied workflow \"Gate\" to \"Mine\" (ID: copy-id).\nThe copy shares no transition \
             screens with the source.\n",
        ),
    ] {
        let command: WorkflowCopyCommand = parse(args);
        let mut out = Vec::new();
        command.run(&client(&server), &mut out).await.unwrap();
        let out = text(out);
        assert!(out.starts_with(expected), "{out}");
        assert!(!out.contains("jira screen copy"), "{out}");
    }
    assert_eq!(writes(&server).await, ["POST /rest/api/3/workflows/copy"]);
}

#[tokio::test]
async fn validate_prints_what_is_found() {
    let server = site(&[]).await;
    for args in [
        &["f", "--for", "create", "--name", "Mine"][..],
        &["f", "--for", "update"][..],
    ] {
        let command: WorkflowValidateCommand = parse(args);
        let mut out = Vec::new();
        command
            .run(&client(&server), &definition(|_| {}), &mut out)
            .await
            .unwrap();
        assert_eq!(text(out), "Jira's validation: no errors or warnings.\n");
    }

    let command: WorkflowValidateCommand = parse(&["f", "--for", "update"]);
    let renamed = definition(|d| d["workflows"][0]["name"] = json!("Other"));
    let mut out = Vec::new();
    assert!(command
        .run(&client(&server), &renamed, &mut out)
        .await
        .is_err());
    assert!(text(out).contains("Problems jiraiya found:\n  - An update does not rename"));
    assert!(writes(&server).await.is_empty());

    let named: WorkflowValidateCommand = parse(&["f", "--for", "update", "--name", "x"]);
    assert!(named
        .execute()
        .await
        .unwrap_err()
        .to_string()
        .contains("`--name` is only for"));
}

#[tokio::test]
async fn delete_asks_and_its_dry_run_sends_nothing() {
    let server = site(&[]).await;
    mount(
        &server,
        "DELETE",
        &format!("/rest/api/3/workflow/{ID}"),
        204,
        json!({}),
    )
    .await;
    let run = |args: &'static [&'static str], answer: &'static str| {
        let client = client(&server);
        async move {
            let command: WorkflowDeleteCommand = parse(args);
            let mut out = Vec::new();
            command
                .run_with_io(&client, &mut Cursor::new(answer.as_bytes()), &mut out)
                .await
                .unwrap();
            text(out)
        }
    };
    let out = run(&["Gate", "--dry-run"], "").await;
    assert_eq!(
        out,
        format!("Would delete workflow \"Gate\".\n\nDELETE /rest/api/3/workflow/{ID}\n")
    );
    let out = run(&["Gate"], "n\n").await;
    assert!(out.ends_with("[y/N] Cancelled.\n"), "{out}");
    assert!(writes(&server).await.is_empty());

    let out = run(&["Gate"], "y\n").await;
    assert!(out.ends_with("Deleted workflow \"Gate\".\n"), "{out}");
    let out = run(&["Gate", "--force"], "").await;
    assert_eq!(out, "Deleted workflow \"Gate\".\n");
    assert_eq!(writes(&server).await.len(), 2);
}

#[test]
fn a_definition_file_is_read_and_checked() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("flow.json");
    std::fs::write(&file, export().to_string()).unwrap();
    assert_eq!(
        read_definition(file.to_str().unwrap()).unwrap().name(),
        "Gate"
    );
    std::fs::write(&file, "{}").unwrap();
    assert!(read_definition(file.to_str().unwrap()).is_err());
}

#[tokio::test]
async fn each_write_command_runs_from_its_arguments() {
    let server = site(&[]).await;
    let _env =
        crate::test_support::atlassian_env::AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("flow.json");
    std::fs::write(&file, export().to_string()).unwrap();
    let file = file.to_str().unwrap();

    for args in [
        &["copy", "Gate", "--name", "Mine", "--dry-run"][..],
        &["create", file, "--name", "Mine", "--dry-run"][..],
        &["update", file, "--dry-run"][..],
        &["validate", file, "--for", "create", "--name", "Mine"][..],
        &["delete", "Gate", "--dry-run"][..],
    ] {
        let command: WorkflowCommand = parse(args);
        command.execute().await.unwrap();
    }
    assert!(writes(&server).await.is_empty());
}

#[tokio::test]
async fn nothing_is_deleted_if_the_workflow_changes_while_asked() {
    let server = site(&[]).await;
    let mut renamed = export();
    renamed["workflows"][0]["name"] = json!("Renamed");
    // The first read is by name, and the one after the answer by ID.
    Mock::given(method("POST"))
        .and(path("/rest/api/3/workflows"))
        .and(wiremock::matchers::body_partial_json(
            json!({"workflowIds": [ID]}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(renamed))
        .with_priority(1)
        .mount(&server)
        .await;

    let command: WorkflowDeleteCommand = parse(&["Gate"]);
    let error = command
        .run_with_io(
            &client(&server),
            &mut Cursor::new(b"y\n".to_vec()),
            &mut Vec::new(),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().starts_with("Nothing was deleted"));
    assert!(writes(&server).await.is_empty());
}
