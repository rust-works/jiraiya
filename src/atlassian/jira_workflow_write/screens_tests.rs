use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{body_json, body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::super::test_fixtures::{
    body_sent, client, copy_export, copy_screens_site, export_with_shared_screens, mount,
    mount_validation, writes, COPY_ID, ID,
};
use super::*;
use crate::atlassian::interrupt::test_support::CancelOnRequest;

const UPDATE: &str = "/rest/api/3/workflows/update";

async fn plan(server: &MockServer) -> Result<WorkflowScreensPlan> {
    client(server)
        .plan_workflow_screens_copy(&WorkflowSelector::NameOrId("Gate".into()), "Gate 2", None)
        .await
}

async fn copy(server: &MockServer) -> Result<WorkflowScreensCopied> {
    let plan = plan(server).await.unwrap();
    client(server).send_workflow_screens_copy(&plan).await
}

/// Why nothing may be copied from `server`, which is then not written to.
async fn refusal(server: &MockServer) -> String {
    let error = plan(server).await.unwrap_err();
    assert!(writes(server).await.is_empty(), "{error:#}");
    format!("{error:#}")
}

/// Answers `verb` `at` with `response`, ahead of what the site has mounted.
async fn answer_first(server: &MockServer, verb: &str, at: &str, response: ResponseTemplate) {
    Mock::given(method(verb))
        .and(path(at))
        .respond_with(response)
        .with_priority(1)
        .mount(server)
        .await;
}

/// Answers a read of the workflow `id` with `live`, ahead of the site's.
async fn live(server: &MockServer, id: &str, live: &Value) {
    Mock::given(method("POST"))
        .and(path("/rest/api/3/workflows"))
        .and(body_partial_json(json!({"workflowIds": [id]})))
        .respond_with(ResponseTemplate::new(200).set_body_json(live))
        .with_priority(1)
        .mount(server)
        .await;
}

fn contains(text: &str, expected: &[&str]) {
    for expected in expected {
        assert!(text.contains(expected), "{expected}: {text}");
    }
}

#[tokio::test]
async fn the_plan_copies_each_screen_once_and_sends_nothing() {
    let server = copy_screens_site().await;
    let plan = plan(&server).await.unwrap();
    assert_eq!(
        plan.screen_lines(),
        [
            "screen 10021 \"Create screen\" to a new screen \"Create screen (Gate 2)\": 1 tab(s), \
             1 field(s)",
            "screen 10022 \"Done screen\" to a new screen \"Done screen (Gate 2)\": 1 tab(s), 1 \
             field(s)",
        ]
    );
    assert_eq!(
        plan.transition_lines(),
        [
            "Transition \"Create\" (ID 1): screen 10021 -> a new screen \"Create screen (Gate 2)\"",
            "Transition \"Done\" (ID 31): screen 10022 -> a new screen \"Done screen (Gate 2)\"",
            "Transition \"Reopen\" (ID 41): screen 10021 -> a new screen \"Create screen (Gate 2)\"",
        ]
    );
    assert!(writes(&server).await.is_empty());
}

#[tokio::test]
async fn a_copy_gives_the_new_workflow_screens_of_its_own() {
    let server = copy_screens_site().await;
    let copied = copy(&server).await.unwrap();
    assert_eq!(copied.workflow.id, COPY_ID);
    let screens: Vec<String> = copied.screens.iter().map(CopiedScreen::line).collect();
    assert_eq!(
        screens,
        [
            "screen 10021 \"Create screen\" to screen 40 \"Create screen (Gate 2)\": 1 tab(s), 1 \
             field(s)",
            "screen 10022 \"Done screen\" to screen 41 \"Done screen (Gate 2)\": 1 tab(s), 1 \
             field(s)",
        ]
    );
    let transitions: Vec<String> = copied
        .transitions
        .iter()
        .map(RepointedTransition::line)
        .collect();
    assert_eq!(
        transitions,
        [
            "Transition \"Create\" (ID 1): screen 40, copied from screen 10021",
            "Transition \"Done\" (ID 31): screen 41, copied from screen 10022",
            "Transition \"Reopen\" (ID 41): screen 40, copied from screen 10021",
        ]
    );
    assert_eq!(copied.shared_screens, Some(Vec::new()));
    assert!(copied.warnings.is_empty(), "{:?}", copied.warnings);
    assert!(copied
        .screens_summary()
        .starts_with("The new workflow shows no transition screen of the source."));

    // The workflow, then each screen, then the new workflow's transitions:
    // nothing else, and nothing of the source.
    assert_eq!(
        writes(&server).await,
        [
            "POST /rest/api/3/workflows/copy",
            "POST /rest/api/3/screens",
            "POST /rest/api/3/screens/40/tabs/400/fields",
            "POST /rest/api/3/screens",
            "PUT /rest/api/3/screens/41/tabs/410",
            "POST /rest/api/3/screens/41/tabs/410/fields",
            "POST /rest/api/3/workflows/update",
        ]
    );
    // The update is the copy as Jira has it, but for the screen IDs.
    let body = body_sent(&server, UPDATE).await;
    let mut expected = copy_export("40", "41")["workflows"][0].clone();
    for set_by_jira in ["scope", "isEditable", "name"] {
        expected.as_object_mut().unwrap().remove(set_by_jira);
    }
    expected["version"] = json!({"id": "copy-v", "versionNumber": 1});
    assert_eq!(body["workflows"], json!([expected]));
    assert_eq!(body["workflows"][0]["id"], COPY_ID);
    assert_ne!(body["workflows"][0]["id"], ID);
}

#[tokio::test]
async fn a_workflow_with_no_transition_screen_is_only_copied() {
    let server = copy_screens_site().await;
    let mut source = export_with_shared_screens();
    for transition in source["workflows"][0]["transitions"]
        .as_array_mut()
        .unwrap()
    {
        transition
            .as_object_mut()
            .unwrap()
            .remove("transitionScreen");
    }
    live(&server, ID, &source).await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/workflows"))
        .and(body_json(json!({"workflowNames": ["Gate"]})))
        .respond_with(ResponseTemplate::new(200).set_body_json(&source))
        .with_priority(1)
        .mount(&server)
        .await;

    let plan = plan(&server).await.unwrap();
    assert!(plan.screens.is_empty());
    let copied = client(&server)
        .send_workflow_screens_copy(&plan)
        .await
        .unwrap();
    assert!(copied.screens.is_empty() && copied.warnings.is_empty());
    assert_eq!(copied.shared_screens, Some(Vec::new()));
    assert_eq!(
        copied.screens_summary(),
        "The copy shares no transition screens with the source."
    );
    assert_eq!(writes(&server).await, ["POST /rest/api/3/workflows/copy"]);
    let sent = server.received_requests().await.unwrap();
    assert!(sent
        .iter()
        .all(|request| !request.url.path().contains("screens")));
}

#[tokio::test]
async fn a_new_screen_name_in_use_is_refused_before_anything_is_written() {
    // Whatever its case; a team-managed project's screen does not count, as
    // the successful copy shows.
    let server = copy_screens_site().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/screens"))
        .and(wiremock::matchers::query_param_is_missing("id"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"isLast": true, "values": [{"id": 12, "name": "done SCREEN (gate 2)"}]}),
        ))
        .with_priority(1)
        .mount(&server)
        .await;
    contains(
        &refusal(&server).await,
        &[
            "Nothing was written",
            "a new screen's name is already in use: \"Done screen (Gate 2)\" (screen 12)",
            "give the new workflow another name",
        ],
    );

    // A listing that fails does not say the names are free.
    let server = copy_screens_site().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/screens"))
        .and(wiremock::matchers::query_param_is_missing("id"))
        .respond_with(ResponseTemplate::new(500))
        .with_priority(1)
        .mount(&server)
        .await;
    contains(
        &refusal(&server).await,
        &["Could not check that the new screen names are free"],
    );
}

#[tokio::test]
async fn a_new_screen_name_that_cannot_be_made_is_refused() {
    let server = copy_screens_site().await;
    let name = "n".repeat(250);
    let error = client(&server)
        .plan_workflow_screens_copy(&WorkflowSelector::NameOrId("Gate".into()), &name, None)
        .await
        .unwrap_err()
        .to_string();
    contains(&error, &["is longer than the 255 characters"]);
    assert!(writes(&server).await.is_empty());

    // Two sources that would get one name.
    let server = copy_screens_site().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/screens"))
        .and(wiremock::matchers::query_param("id", "10022"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"isLast": true, "values": [{"id": 10022, "name": "create screen"}]}),
        ))
        .with_priority(1)
        .mount(&server)
        .await;
    contains(
        &refusal(&server).await,
        &["the copies of screens 10021 and 10022 would both be named"],
    );
}

#[tokio::test]
async fn a_screen_that_cannot_be_copied_is_refused_with_its_transition() {
    for (values, expected) in [
        (json!([]), "Screen 10022 was not found."),
        (
            json!([{"id": 10022, "name": "Done screen", "scope": {"type": "PROJECT"}}]),
            "team-managed",
        ),
    ] {
        let server = copy_screens_site().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens"))
            .and(wiremock::matchers::query_param("id", "10022"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"isLast": true, "values": values})),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        contains(
            &refusal(&server).await,
            &[
                "The screen of Transition \"Done\" (ID 31): screen 10022 cannot be copied",
                expected,
            ],
        );
    }
}

#[tokio::test]
async fn a_copy_that_could_not_be_sent_back_is_refused_before_it_is_made() {
    async fn refused(edit: impl FnOnce(&mut Value)) -> String {
        let server = copy_screens_site().await;
        let mut source = export_with_shared_screens();
        edit(&mut source);
        Mock::given(method("POST"))
            .and(path("/rest/api/3/workflows"))
            .and(body_json(json!({"workflowNames": ["Gate"]})))
            .respond_with(ResponseTemplate::new(200).set_body_json(&source))
            .with_priority(1)
            .mount(&server)
            .await;
        live(&server, ID, &source).await;
        refusal(&server).await
    }

    let error = refused(|d| d["workflows"][0]["transitions"][1]["surprise"] = json!(1)).await;
    contains(
        &error,
        &[
            "could not be pointed at new screens, so nothing was written",
            "jiraiya does not know: surprise",
        ],
    );
    let error = refused(|d| d["statuses"][1]["description"] = json!("Another")).await;
    contains(&error, &["Nothing was written", "differs from the site"]);
    let error = refused(|d| {
        d["workflows"][0]["transitions"][0]["transitionScreen"]["parameters"] =
            json!({"screenId": "none"});
    })
    .await;
    contains(
        &error,
        &["\"none\" is not a screen ID", "Transition \"Create\""],
    );
}

#[tokio::test]
async fn a_workflow_copy_that_fails_makes_no_screen() {
    let server = copy_screens_site().await;
    answer_first(
        &server,
        "POST",
        "/rest/api/3/workflows/copy",
        ResponseTemplate::new(400).set_body_string("no"),
    )
    .await;
    let error = format!("{:#}", copy(&server).await.unwrap_err());
    assert!(!error.contains("part-way"), "{error}");
    assert_eq!(writes(&server).await, ["POST /rest/api/3/workflows/copy"]);

    // Without the new workflow's ID its transitions could not be changed.
    let server = copy_screens_site().await;
    answer_first(
        &server,
        "POST",
        "/rest/api/3/workflows/copy",
        ResponseTemplate::new(200).set_body_json(json!({"workflows": [{"name": "Gate 2"}]})),
    )
    .await;
    let error = format!("{:#}", copy(&server).await.unwrap_err());
    contains(
        &error,
        &[
            "did not answer with the new workflow's ID",
            "`jira workflow delete \"Gate 2\"`",
        ],
    );
    assert_eq!(writes(&server).await.len(), 1);
}

#[tokio::test]
async fn a_screen_that_fails_names_what_was_made_and_deletes_nothing() {
    // The second screen is not made.
    let server = copy_screens_site().await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/screens"))
        .and(body_json(json!({"name": "Done screen (Gate 2)"})))
        .respond_with(ResponseTemplate::new(400).set_body_string("name in use"))
        .with_priority(1)
        .mount(&server)
        .await;
    let error = format!("{:#}", copy(&server).await.unwrap_err());
    contains(
        &error,
        &[
            "name in use",
            "The copy stopped part-way. The source workflow and its screens were not changed.",
            &format!("workflow \"Gate 2\" (ID {COPY_ID}), whose transitions still show"),
            "screen 40 \"Create screen (Gate 2)\"",
            &format!("`jira workflow delete {COPY_ID}`, `jira screen delete 40` (MCP:"),
            "Nothing was deleted",
        ],
    );
    assert!(!error.contains("screen 41"), "{error}");
    let writes_sent = writes(&server).await;
    assert!(writes_sent
        .iter()
        .all(|w| !w.starts_with("DELETE") && !w.ends_with("/update")));

    // The second screen is made and then not filled.
    let server = copy_screens_site().await;
    answer_first(
        &server,
        "POST",
        "/rest/api/3/screens/41/tabs/410/fields",
        ResponseTemplate::new(400).set_body_string("Invalid Field Id"),
    )
    .await;
    let error = format!("{:#}", copy(&server).await.unwrap_err());
    contains(
        &error,
        &[
            "Invalid Field Id",
            "screen 40 \"Create screen (Gate 2)\"; screen 41 \"Done screen (Gate 2)\" (incomplete)",
            "`jira screen delete 40`, `jira screen delete 41`",
        ],
    );
    // The report is this command's alone.
    assert!(!error.contains("Nothing else was made"), "{error}");
}

#[tokio::test]
async fn a_screen_that_may_exist_is_listed_with_how_to_find_it() {
    // The answer of its create is a server error, or names no ID.
    for response in [
        ResponseTemplate::new(502),
        ResponseTemplate::new(201).set_body_json(json!({})),
    ] {
        let server = copy_screens_site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens"))
            .and(body_json(json!({"name": "Done screen (Gate 2)"})))
            .respond_with(response)
            .with_priority(1)
            .mount(&server)
            .await;
        let error = format!("{:#}", copy(&server).await.unwrap_err());
        contains(
            &error,
            &[
                "screen 40 \"Create screen (Gate 2)\"; and perhaps one more screen, \"Done screen \
                 (Gate 2)\", whose ID is not known (find it with `jira screen list --query \"Done \
                 screen (Gate 2)\"`).",
                "`jira screen delete 40`, `jira screen delete` with that screen's ID, if it is \
                 there",
            ],
        );
    }

    // A refusal leaves nothing to look for.
    let server = copy_screens_site().await;
    answer_first(
        &server,
        "POST",
        "/rest/api/3/screens",
        ResponseTemplate::new(400),
    )
    .await;
    let error = format!("{:#}", copy(&server).await.unwrap_err());
    assert!(!error.contains("one more screen"), "{error}");
}

#[tokio::test]
async fn an_update_that_is_not_sent_or_refused_leaves_the_sources_screens() {
    let server = copy_screens_site().await;
    mount_validation(&server, json!([])).await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/workflows/update/validation"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"errors": [
            {"level": "ERROR", "message": "A rule is broken"},
            {"level": "WARNING", "message": "A rule is odd"}
        ]})))
        .with_priority(1)
        .mount(&server)
        .await;
    let error = format!("{:#}", copy(&server).await.unwrap_err());
    contains(
        &error,
        &[
            "The update of the new workflow was not sent:\n  - Jira: A rule is broken",
            "still show the source's screens",
            "screen 40 \"Create screen (Gate 2)\"; screen 41 \"Done screen (Gate 2)\".",
        ],
    );
    assert!(!writes(&server).await.iter().any(|w| w.ends_with("/update")));

    // Jira refuses it.
    let server = copy_screens_site().await;
    answer_first(
        &server,
        "POST",
        UPDATE,
        ResponseTemplate::new(400).set_body_string("no"),
    )
    .await;
    let error = format!("{:#}", copy(&server).await.unwrap_err());
    contains(
        &error,
        &["still show the source's screens", "stopped part-way"],
    );

    // It conflicts: the refusal is of the update, not of all that was done.
    let server = copy_screens_site().await;
    answer_first(&server, "POST", UPDATE, ResponseTemplate::new(409)).await;
    let error = format!("{:#}", copy(&server).await.unwrap_err());
    contains(
        &error,
        &[
            "The update changed nothing: the workflow changed since it was read",
            "This command made: workflow \"Gate 2\"",
        ],
    );
    assert!(!error.contains("Nothing was changed"), "{error}");

    // jiraiya finds a problem with the update itself, and asks Jira nothing.
    let server = copy_screens_site().await;
    let mut uneditable = copy_export("10021", "10022");
    uneditable["workflows"][0]["isEditable"] = json!(false);
    live(&server, COPY_ID, &uneditable).await;
    let error = format!("{:#}", copy(&server).await.unwrap_err());
    contains(
        &error,
        &[
            "The update of the new workflow was not sent:\n  - Jira does not let this workflow be \
             edited",
            "screen 40 \"Create screen (Gate 2)\"; screen 41 \"Done screen (Gate 2)\".",
        ],
    );
    let sent = server.received_requests().await.unwrap();
    assert!(sent
        .iter()
        .all(|request| !request.url.path().starts_with(UPDATE)));

    // The copy holds what an update cannot take.
    let server = copy_screens_site().await;
    let mut unknown = copy_export("10021", "10022");
    unknown["workflows"][0]["surprise"] = json!(1);
    live(&server, COPY_ID, &unknown).await;
    let error = format!("{:#}", copy(&server).await.unwrap_err());
    contains(
        &error,
        &[
            "The update of the new workflow was not sent: ",
            "jiraiya does not know: surprise",
            "stopped part-way",
        ],
    );

    // The source changed while it was being copied.
    let server = copy_screens_site().await;
    live(&server, COPY_ID, &copy_export("10021", "77")).await;
    let error = format!("{:#}", copy(&server).await.unwrap_err());
    contains(
        &error,
        &[
            "shows screen 77, which the source did not show",
            "stopped part-way",
        ],
    );

    // The copy cannot be read.
    let server = copy_screens_site().await;
    live(&server, COPY_ID, &json!({"statuses": [], "workflows": []})).await;
    let error = format!("{:#}", copy(&server).await.unwrap_err());
    contains(&error, &["was not found", "stopped part-way"]);
}

#[tokio::test]
async fn every_new_name_that_is_taken_is_listed() {
    let server = copy_screens_site().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/screens"))
        .and(wiremock::matchers::query_param_is_missing("id"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"isLast": true, "values": [
                {"id": 12, "name": "Create screen (Gate 2)"},
                {"id": 13, "name": "Done screen (Gate 2)"}
            ]})),
        )
        .with_priority(1)
        .mount(&server)
        .await;
    contains(
        &refusal(&server).await,
        &[
            "new screen names are already in use: \"Create screen (Gate 2)\" (screen 12), \"Done \
           screen (Gate 2)\" (screen 13)",
        ],
    );
}

#[tokio::test]
async fn a_copy_that_does_not_show_the_screens_as_read_is_not_updated_or_is_warned_of() {
    // Another workflow is answered for the copy's ID.
    let server = copy_screens_site().await;
    let mut other = copy_export("10021", "10022");
    other["workflows"][0]["id"] = ID.into();
    live(&server, COPY_ID, &other).await;
    let error = format!("{:#}", copy(&server).await.unwrap_err());
    contains(&error, &["was not found", "stopped part-way"]);

    // The copy shows no screen: there is nothing to send.
    let server = copy_screens_site().await;
    let mut bare = copy_export("10021", "10022");
    for transition in bare["workflows"][0]["transitions"].as_array_mut().unwrap() {
        transition
            .as_object_mut()
            .unwrap()
            .remove("transitionScreen");
    }
    live(&server, COPY_ID, &bare).await;
    let copied = copy(&server).await.unwrap();
    contains(
        &copied.warnings.join("\n"),
        &["transitions show these screens: [], not ["],
    );
    assert!(!writes(&server).await.iter().any(|w| w.ends_with("/update")));

    // Read back, a transition shows a screen that is neither a copy nor the
    // source's.
    let server = copy_screens_site().await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/workflows"))
        .and(body_partial_json(json!({"workflowIds": [COPY_ID]})))
        .respond_with(ResponseTemplate::new(200).set_body_json(copy_export("10021", "10022")))
        .up_to_n_times(2)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/workflows"))
        .and(body_partial_json(json!({"workflowIds": [COPY_ID]})))
        .respond_with(ResponseTemplate::new(200).set_body_json(copy_export("40", "77")))
        .with_priority(2)
        .mount(&server)
        .await;
    let copied = copy(&server).await.unwrap();
    assert_eq!(copied.transitions.len(), 2);
    assert_eq!(copied.shared_screens, Some(Vec::new()));
    contains(&copied.warnings.join("\n"), &["\"Done\": 77"]);
}

#[tokio::test]
async fn an_update_that_may_have_happened_says_so() {
    let server = copy_screens_site().await;
    answer_first(&server, "POST", UPDATE, ResponseTemplate::new(502)).await;
    let error = format!("{:#}", copy(&server).await.unwrap_err());
    contains(
        &error,
        &[
            "may have been updated",
            "may or may not show the new screens",
            "delete the workflow first and then any screens",
        ],
    );
}

#[tokio::test]
async fn jiras_warnings_and_a_task_of_the_update_are_reported() {
    let server = copy_screens_site().await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/workflows/update/validation"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"errors": [
            {"level": "WARNING", "message": "A rule is odd"}
        ]})))
        .with_priority(1)
        .mount(&server)
        .await;
    answer_first(
        &server,
        "POST",
        UPDATE,
        ResponseTemplate::new(200).set_body_json(json!({"taskId": "77", "workflows": []})),
    )
    .await;
    mount(
        &server,
        "GET",
        "/rest/api/3/task/77",
        200,
        json!({"id": "77", "status": "DEAD"}),
    )
    .await;
    // The update answered here does not change what a read gives.
    let copied = copy(&server).await.unwrap();
    let warnings = copied.warnings.join("\n");
    contains(
        &warnings,
        &[
            "A rule is odd",
            "Task 77 ended DEAD",
            "Read back, the new workflow's transitions show these screens",
        ],
    );
    assert_eq!(copied.shared_screens.as_ref().map(Vec::len), Some(3));
    assert!(copied.transitions.is_empty());
    assert!(copied.screens_summary().contains("could not be confirmed"));

    // A task that cannot be read does not stop the report.
    let server = copy_screens_site().await;
    answer_first(
        &server,
        "POST",
        UPDATE,
        ResponseTemplate::new(200).set_body_json(json!({"taskId": "78", "workflows": []})),
    )
    .await;
    let copied = copy(&server).await.unwrap();
    contains(&copied.warnings.join("\n"), &["waiting for task 78 failed"]);
}

#[tokio::test]
async fn a_copy_that_cannot_be_read_back_is_warned_of() {
    let server = copy_screens_site().await;
    // Two reads serve the update; the third is the read-back.
    Mock::given(method("POST"))
        .and(path("/rest/api/3/workflows"))
        .and(body_partial_json(json!({"workflowIds": [COPY_ID]})))
        .respond_with(ResponseTemplate::new(200).set_body_json(copy_export("10021", "10022")))
        .up_to_n_times(2)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/workflows"))
        .and(body_partial_json(json!({"workflowIds": [COPY_ID]})))
        .respond_with(ResponseTemplate::new(500))
        .with_priority(2)
        .mount(&server)
        .await;
    let copied = copy(&server).await.unwrap();
    contains(
        &copied.warnings.join("\n"),
        &["could not be read back", "jira workflow export"],
    );
    // Unknown, not none.
    assert_eq!(copied.shared_screens, None);
    assert!(copied.screens_summary().contains("could not be confirmed"));
}

#[tokio::test]
async fn a_screen_that_reads_back_differently_is_warned_of() {
    let server = copy_screens_site().await;
    answer_first(
        &server,
        "GET",
        "/rest/api/3/screens/40/tabs/400/fields",
        ResponseTemplate::new(200).set_body_json(json!([])),
    )
    .await;
    let copied = copy(&server).await.unwrap();
    contains(
        &copied.warnings.join("\n"),
        &["Screen 40: Read back, tab \"Field Tab\""],
    );
    assert_eq!(copied.shared_screens, Some(Vec::new()));
}

#[tokio::test]
async fn a_cancelled_copy_stops_between_its_steps_and_says_what_it_made() {
    // Cancelled while a screen is made: that screen is finished, and no more
    // is started.
    async fn cancelled_at(verb: &str, at: &str, response: ResponseTemplate) -> (String, usize) {
        let server = copy_screens_site().await;
        let token = CancellationToken::new();
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(CancelOnRequest {
                token: token.clone(),
                response,
            })
            .with_priority(1)
            .mount(&server)
            .await;
        let plan = plan(&server).await.unwrap();
        let error = interrupt::scope(token, client(&server).send_workflow_screens_copy(&plan))
            .await
            .unwrap_err();
        let Cancelled(report) = error.downcast::<Cancelled>().unwrap();
        (report, writes(&server).await.len())
    }

    let (report, sent) = cancelled_at(
        "POST",
        "/rest/api/3/screens/40/tabs/400/fields",
        ResponseTemplate::new(200).set_body_json(json!({"id": "summary"})),
    )
    .await;
    contains(
        &report,
        &[
            "The request was cancelled.",
            "screen 40 \"Create screen (Gate 2)\".",
        ],
    );
    assert_eq!(sent, 3);

    // Cancelled while the last screen is finished: the update is not sent.
    let (report, sent) = cancelled_at(
        "POST",
        "/rest/api/3/screens/41/tabs/410/fields",
        ResponseTemplate::new(200).set_body_json(json!({"id": "resolution"})),
    )
    .await;
    contains(
        &report,
        &[
            "The request was cancelled.",
            "screen 41 \"Done screen (Gate 2)\".",
            "still show the source's screens",
        ],
    );
    assert_eq!(sent, 6);
}

#[test]
fn only_screen_ids_are_replaced_and_every_other_parameter_is_kept() {
    let mut workflow = json!({"transitions": [
        {"name": "A", "transitionScreen": {"ruleKey": "system:transition-screen",
            "parameters": {"screenId": 10, "other": "10"}}},
        {"name": "B", "transitionScreen": {"parameters": {"screen": " 11 "}}},
        {"name": "C", "transitionScreen": {"parameters": {"screenId": ""}}},
        {"name": "D", "transitionScreen": {"parameters": {"screenId": true}}},
        {"name": "E", "validators": [{"parameters": {"screenId": "10"}}]}
    ]});
    let others = replace_screens(
        &mut workflow,
        &BTreeMap::from([("10".to_string(), "40".to_string())]),
    );
    assert_eq!(others, BTreeSet::from(["11".to_string()]));
    assert_eq!(
        workflow["transitions"][0]["transitionScreen"]["parameters"],
        json!({"screenId": "40", "other": "10"})
    );
    assert_eq!(
        workflow["transitions"][1]["transitionScreen"]["parameters"],
        json!({"screen": "11"})
    );
    assert_eq!(
        workflow["transitions"][3]["transitionScreen"]["parameters"]["screenId"],
        true
    );
    assert_eq!(
        workflow["transitions"][4]["validators"][0]["parameters"]["screenId"],
        "10"
    );
}

#[tokio::test]
async fn the_new_names_are_checked_against_a_listing_of_every_screen() {
    let server = copy_screens_site().await;
    plan(&server).await.unwrap();
    let sent = server.received_requests().await.unwrap();
    assert!(sent.iter().any(|request| {
        request.url.path() == "/rest/api/3/screens"
            && !request.url.query().unwrap_or_default().contains("id=")
            && !request
                .url
                .query()
                .unwrap_or_default()
                .contains("queryString")
    }));
}
