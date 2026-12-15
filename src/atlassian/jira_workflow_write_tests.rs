use std::time::Duration;

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::test_fixtures::{
    body_sent, client, export, mount, mount_statuses, mount_usages, mount_workflow, screen_site,
    site, usage_path, writes, ID,
};
use super::*;

fn definition(document: &Value) -> WorkflowDefinition {
    WorkflowDefinition::parse(&document.to_string()).unwrap()
}

/// [`export`] with `edit` applied.
fn edited(edit: impl FnOnce(&mut Value)) -> WorkflowDefinition {
    let mut document = export();
    edit(&mut document);
    definition(&document)
}

fn refusal(document: &Value) -> String {
    WorkflowDefinition::parse(&document.to_string())
        .unwrap_err()
        .to_string()
}

fn done(document: &mut Value) -> &mut Value {
    &mut document["workflows"][0]["transitions"][1]
}

// ── the definition ──────────────────────────────────────────────

#[test]
fn a_field_jira_would_ignore_is_refused_wherever_it_is() {
    for pointer in [
        "",
        "/workflows/0",
        "/statuses/0",
        "/workflows/0/statuses/0",
        "/workflows/0/transitions/1",
    ] {
        let mut document = export();
        document.pointer_mut(pointer).unwrap()["validator"] = json!([]);
        let message = refusal(&document);
        assert!(
            message.contains("jiraiya does not know: validator"),
            "{pointer}: {message}"
        );
    }
}

const DONE: &str = "/workflows/0/transitions/1";

/// [`export`] with `value` as the member `key` of the object at `pointer`.
fn with(pointer: &str, key: &str, value: Value) -> Value {
    let mut document = export();
    document.pointer_mut(pointer).unwrap()[key] = value;
    document
}

#[test]
fn conditions_of_the_wrong_shape_are_refused_rather_than_dropped() {
    let rule = json!({"ruleKey": "system:restrict-issue-transition", "parameters": {}});
    for conditions in [
        json!([rule]),
        rule.clone(),
        json!({"operator": "ALL", "rules": [rule]}),
        json!("ALL"),
        json!([]),
        json!({"conditions": rule}),
        json!({"conditionGroups": {"operation": "ALL"}}),
        json!({"operation": "ALL", "conditionGroups": [[rule]]}),
        json!({"operation": "ALL", "conditionGroups": [{"rules": [rule]}]}),
        json!({"operation": "ALL", "conditions": [null]}),
    ] {
        let message = refusal(&with(DONE, "conditions", conditions.clone()));
        assert!(message.contains("conditions"), "{conditions}: {message}");
    }
    // Only what says nothing is dropped.
    for conditions in [
        json!(null),
        json!({}),
        json!({"operation": null, "conditions": null, "conditionGroups": []}),
    ] {
        let body = definition(&with(DONE, "conditions", conditions))
            .update_body()
            .unwrap();
        assert!(body["workflows"][0]["transitions"][1]
            .get("conditions")
            .is_none());
    }
    // A group with rules and no operation is sent, for Jira to refuse.
    let body = definition(&with(DONE, "conditions", json!({"conditions": [rule]})))
        .update_body()
        .unwrap();
    assert_eq!(
        body["workflows"][0]["transitions"][1]["conditions"]["conditions"][0],
        rule
    );
}

#[test]
fn a_value_of_the_wrong_shape_is_refused_wherever_it_is() {
    for (pointer, key, value) in [
        (DONE, "validators", json!({"ruleKey": "system:x"})),
        (DONE, "actions", json!("system:x")),
        (DONE, "triggers", json!({})),
        (DONE, "transitionScreen", json!([])),
        (DONE, "transitionScreen", json!("10000")),
        (DONE, "properties", json!([])),
        (DONE, "properties", json!({"a": 1})),
        (DONE, "links", json!({"fromStatusReference": "1"})),
        (DONE, "links", json!(["1"])),
        (DONE, "customIssueEventId", json!(12)),
        (DONE, "toStatusReference", json!(6)),
        (DONE, "name", json!(["Done"])),
        ("/workflows/0/transitions/1/links/0", "fromPort", json!("1")),
        (
            "/workflows/0/transitions/1/validators/0",
            "parameters",
            json!([]),
        ),
        ("/workflows/0", "statusMappings", json!({})),
        ("/workflows/0", "defaultStatusMappings", json!({})),
        ("/workflows/0", "description", json!(["x"])),
        ("/workflows/0", "scope", json!("PROJECT")),
        ("/workflows/0", "startPointLayout", json!([1, 2])),
        ("/workflows/0/statuses/0", "properties", json!([])),
        ("/workflows/0/statuses/0", "layout", json!("0,0")),
        ("/workflows/0/statuses/0", "deprecated", json!("true")),
    ] {
        let message = refusal(&with(pointer, key, value));
        assert!(
            message.contains(key) && message.contains("is not"),
            "{key}: {message}"
        );
    }
    let message = refusal(&with("/workflows/0", "scope", json!({"type": "project"})));
    assert!(message.contains("`scope.type` is \"project\""), "{message}");
}

#[test]
fn an_unknown_field_of_a_nested_object_is_refused() {
    let mut document = export();
    document["workflows"][0]["scope"] = json!({"type": "PROJECT", "project": {"id": "10"}});
    document["workflows"][0]["statuses"][0]["approvalConfiguration"] = json!({"active": "true"});
    document["workflows"][0]["defaultStatusMappings"] =
        json!([{"oldStatusReference": "6", "newStatusReference": "1"}]);
    document["workflows"][0]["statusMappings"] = json!([
        {"projectId": "10", "issueTypeId": "3", "statusMigrations": [
            {"oldStatusReference": "6", "newStatusReference": "1"}
        ]}
    ]);
    document["workflows"][0]["transitions"][1]["transitionScreen"] =
        json!({"ruleKey": "system:transition-screen"});
    document["workflows"][0]["transitions"][1]["triggers"] =
        json!([{"ruleKey": "system:x", "parameters": {}}]);
    document["workflows"][0]["transitions"][1]["conditions"]["conditionGroups"] =
        json!([{"operation": "ANY", "conditions": [{"ruleKey": "system:x"}]}]);
    definition(&document);

    for pointer in [
        "/statuses/0/scope",
        "/workflows/0/scope",
        "/workflows/0/scope/project",
        "/workflows/0/version",
        "/workflows/0/startPointLayout",
        "/workflows/0/statuses/0/layout",
        "/workflows/0/statuses/0/approvalConfiguration",
        "/workflows/0/defaultStatusMappings/0",
        "/workflows/0/statusMappings/0",
        "/workflows/0/statusMappings/0/statusMigrations/0",
        "/workflows/0/transitions/1/links/0",
        "/workflows/0/transitions/1/transitionScreen",
        "/workflows/0/transitions/1/validators/0",
        "/workflows/0/transitions/1/actions/0",
        "/workflows/0/transitions/1/triggers/0",
        "/workflows/0/transitions/1/conditions",
        "/workflows/0/transitions/1/conditions/conditions/0",
        "/workflows/0/transitions/1/conditions/conditionGroups/0",
        "/workflows/0/transitions/1/conditions/conditionGroups/0/conditions/0",
    ] {
        let mut document = document.clone();
        document.pointer_mut(pointer).unwrap()["surprise"] = json!(1);
        let message = refusal(&document);
        assert!(
            message.contains("jiraiya does not know: surprise"),
            "{pointer}: {message}"
        );
    }
}

#[test]
fn a_definition_that_is_not_one_workflow_is_refused() {
    assert!(WorkflowDefinition::parse("statuses: []")
        .unwrap_err()
        .to_string()
        .contains("not JSON"));
    assert!(refusal(&json!([])).contains("not a JSON object"));
    assert!(refusal(&json!({"statuses": []})).contains("no `workflows` list"));
    assert!(refusal(&json!({"statuses": [], "workflows": []})).contains("holds 0"));
    assert!(refusal(&json!({"statuses": [], "workflows": [1]})).contains("not an object"));

    let mut document = export();
    let workflow = document["workflows"][0].clone();
    document["workflows"].as_array_mut().unwrap().push(workflow);
    assert!(refusal(&document).contains("holds 2"));

    let mut document = export();
    document["statuses"][0]["name"] = json!("");
    assert!(refusal(&document).contains("needs a `name`"));

    for field in ["id", "name", "description"] {
        let mut document = export();
        document["statuses"][0][field] = json!(1);
        let message = refusal(&document);
        assert!(
            message.contains(&format!(".{field}` is not text")),
            "{message}"
        );
    }

    let mut document = export();
    done(&mut document)["id"] = json!("1");
    assert_eq!(refusal(&document), "Two transitions have the ID 1");

    let mut document = export();
    done(&mut document).as_object_mut().unwrap().remove("id");
    assert!(refusal(&document).contains("has no `id`"));

    let mut document = export();
    document["workflows"][0]
        .as_object_mut()
        .unwrap()
        .remove("transitions");
    assert!(refusal(&document).contains("no `transitions` list"));
}

#[test]
fn a_byte_order_mark_and_an_empty_condition_group_are_dropped() {
    let mut document = export();
    document["workflows"][0]["transitions"][0]["conditions"] =
        json!({"conditions": [], "conditionGroups": []});
    let definition =
        WorkflowDefinition::parse(&format!("\u{feff}{document}")).expect("a BOM is not content");
    let body = definition.update_body().unwrap();
    assert!(body["workflows"][0]["transitions"][0]
        .get("conditions")
        .is_none());
    assert_eq!(
        body["workflows"][0]["transitions"][1]["conditions"]["operation"],
        "ALL"
    );
}

#[test]
fn a_create_leaves_out_what_jira_sets_and_keeps_the_rules() {
    let body = definition(&export()).create_body("Copy").unwrap();
    assert_eq!(body["scope"], json!({"type": "GLOBAL"}));
    assert!(body["statuses"][0].get("scope").is_none());
    let workflow = &body["workflows"][0];
    assert_eq!(workflow["name"], "Copy");
    for field in ["id", "version", "isEditable", "scope"] {
        assert!(workflow.get(field).is_none(), "{field}");
    }
    let original = export();
    for field in ["description", "startPointLayout", "statuses", "transitions"] {
        assert_eq!(workflow[field], original["workflows"][0][field], "{field}");
    }

    let team = edited(|d| {
        d["workflows"][0]["scope"] = json!({"type": "PROJECT", "project": {"id": "10"}});
    });
    assert_eq!(
        team.create_body("Copy").unwrap()["scope"]["project"]["id"],
        "10"
    );

    let mapped = edited(|d| d["workflows"][0]["statusMappings"] = json!([]));
    assert!(mapped
        .create_body("Copy")
        .unwrap_err()
        .to_string()
        .contains("only for an update"));
}

#[test]
fn an_update_sends_the_version_and_the_mappings_but_no_name() {
    let definition = edited(|d| {
        d["workflows"][0]["changeSummary"] = json!("why");
        d["workflows"][0]["defaultStatusMappings"] =
            json!([{"oldStatusReference": "6", "newStatusReference": "1"}]);
    });
    let body = definition.update_body().unwrap();
    let workflow = &body["workflows"][0];
    assert_eq!(workflow["id"], ID);
    assert_eq!(
        workflow["version"],
        json!({"id": "v-id", "versionNumber": 3})
    );
    assert_eq!(workflow["changeSummary"], "why");
    assert_eq!(
        workflow["defaultStatusMappings"][0]["oldStatusReference"],
        "6"
    );
    assert!(workflow.get("name").is_none());

    for field in ["id", "version"] {
        let without = edited(|d| {
            d["workflows"][0].as_object_mut().unwrap().remove(field);
        });
        assert!(without
            .update_body()
            .unwrap_err()
            .to_string()
            .contains(&format!("no `{field}`")));
    }
}

// ── statuses ────────────────────────────────────────────────────

#[tokio::test]
async fn an_existing_status_is_sent_only_as_the_site_has_it() {
    let server = MockServer::start().await;
    mount_statuses(&server).await;
    let definition = edited(|d| {
        d["statuses"][0]["name"] = json!("Opened");
        d["statuses"][1]
            .as_object_mut()
            .unwrap()
            .remove("description");
        d["statuses"].as_array_mut().unwrap().extend([
            json!({"id": "99", "statusReference": "99", "name": "Gone",
                   "statusCategory": "DONE"}),
            json!({"statusReference": "new-ref", "name": "Review",
                   "statusCategory": "IN_PROGRESS"}),
        ]);
    });
    let plan = client(&server)
        .plan_workflow_create(&definition, Some("Copy"))
        .await
        .unwrap();
    assert_eq!(plan.new_statuses, ["Review"]);
    let problems = plan.problems.join("\n");
    assert_eq!(plan.problems.len(), 3, "{problems}");
    assert!(problems.contains("`name` is \"Opened\" here and \"Open\" on the site"));
    assert!(problems.contains("`description` is \"\" here and \"Finished\" on the site"));
    assert!(problems.contains("has ID 99, which this site does not show"));
    let request = &server.received_requests().await.unwrap()[0];
    assert_eq!(request.url.query(), Some("id=1&id=6&id=99"));
}

// ── create and copy ─────────────────────────────────────────────

#[tokio::test]
async fn a_create_is_validated_before_it_is_sent() {
    let server = site(&[]).await;
    mount(
        &server,
        "POST",
        "/rest/api/3/workflows/create",
        200,
        json!({
            "workflows": [{"id": "new-id", "name": "Copy"}],
            "statuses": [{"id": "1", "name": "Open"}, {"id": "70", "name": "Review"}]
        }),
    )
    .await;
    let client = client(&server);
    let definition = edited(|d| {
        d["statuses"].as_array_mut().unwrap().push(json!(
            {"statusReference": "r", "name": "Review", "statusCategory": "IN_PROGRESS"}
        ));
    });
    let plan = client
        .plan_workflow_create(&definition, Some("Copy"))
        .await
        .unwrap();
    assert!(client
        .check_workflow_create(&plan)
        .await
        .unwrap()
        .is_empty());
    let sent = body_sent(&server, "/rest/api/3/workflows/create/validation").await;
    assert_eq!(sent["payload"], plan.body);
    let created = client.send_workflow_create(&plan).await.unwrap();
    assert_eq!(created.id, "new-id");
    assert_eq!(
        created.created_statuses,
        [CreatedStatus {
            id: "70".to_string(),
            name: "Review".to_string()
        }]
    );
    assert_eq!(
        body_sent(&server, "/rest/api/3/workflows/create").await,
        plan.body
    );
}

#[tokio::test]
async fn jiras_errors_stop_a_create_and_its_warnings_do_not() {
    let server = MockServer::start().await;
    mount_statuses(&server).await;
    super::test_fixtures::mount_validation(
        &server,
        json!([
            {"level": "WARNING", "code": "OLD", "message": "Old rule",
             "elementReference": {"ruleId": "val1", "transitionId": null}},
            {"level": "ERROR", "code": "NAME", "message": "Taken"}
        ]),
    )
    .await;
    let client = client(&server);
    let plan = client
        .plan_workflow_create(&definition(&export()), None)
        .await
        .unwrap();
    let error = client
        .check_workflow_create(&plan)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        "Nothing was written, for this reason:\n  - Jira: NAME: Taken"
    );
    let issues = client
        .validate_workflow(WorkflowWrite::Create, &plan.body)
        .await
        .unwrap();
    assert_eq!(warnings(&issues), ["OLD: Old rule (ruleId val1)"]);
    assert!(writes(&server).await.is_empty());
}

#[tokio::test]
async fn a_blank_name_is_refused() {
    let server = MockServer::start().await;
    let client = client(&server);
    assert!(client
        .plan_workflow_create(&definition(&export()), Some(" "))
        .await
        .is_err());
    assert!(client
        .plan_workflow_copy(&WorkflowSelector::NameOrId("Gate".into()), " ", None)
        .await
        .is_err());
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_copy_keeps_the_sources_description_and_refuses_a_taken_name() {
    let server = site(&[]).await;
    mount(
        &server,
        "POST",
        "/rest/api/3/workflows/copy",
        200,
        json!({"workflows": [{"id": "copy-id", "name": "Gate copy"}]}),
    )
    .await;
    let client = client(&server);
    let source = WorkflowSelector::NameOrId("Gate".into());
    let plan = client
        .plan_workflow_copy(&source, "Gate copy", None)
        .await
        .unwrap();
    assert_eq!(
        plan.body,
        json!({"workflowId": ID, "workflowName": "Gate copy", "description": "Gated done"})
    );
    assert_eq!(
        client.send_workflow_copy(&plan).await.unwrap().id,
        "copy-id"
    );
    let described = client
        .plan_workflow_copy(&source, "Gate copy", Some(""))
        .await
        .unwrap();
    assert_eq!(described.body["description"], "");

    let error = client
        .plan_workflow_copy(&source, "Gate", None)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("already exists"), "{error}");
}

#[tokio::test]
async fn a_copy_names_the_transition_screens_it_shares_with_the_source() {
    let server = screen_site().await;
    let plan = client(&server)
        .plan_workflow_copy(&WorkflowSelector::NameOrId("Gate".into()), "Mine", None)
        .await
        .unwrap();
    assert_eq!(
        plan.shared_screens,
        [
            SharedScreen {
                transition_id: "1".into(),
                transition_name: "Create".into(),
                screen_id: "10021".into()
            },
            SharedScreen {
                transition_id: "31".into(),
                transition_name: "Done".into(),
                screen_id: "10022".into()
            },
        ]
    );
    assert_eq!(
        plan.screen_lines(),
        [
            "Transition \"Create\" (ID 1): screen 10021",
            "Transition \"Done\" (ID 31): screen 10022"
        ]
    );
    assert!(plan
        .screens_summary()
        .contains("editing one of them changes both"));
    assert!(plan.screens_summary().contains("run workflow update"));
    assert!(plan.screens_summary().contains("jira screen copy"));
    // The request is unchanged: Jira's copy keeps the screens whatever is sent.
    assert_eq!(
        plan.body,
        json!({"workflowId": ID, "workflowName": "Mine", "description": "Gated done"})
    );
}

#[cfg(feature = "mcp")]
#[tokio::test]
async fn the_mcp_wording_names_the_tools_not_the_command_line() {
    let server = screen_site().await;
    let source = WorkflowSelector::NameOrId("Gate".into());
    let plan = client(&server)
        .plan_workflow_copy(&source, "Mine", None)
        .await
        .unwrap();
    let mcp = plan.screens_summary_mcp();
    assert!(mcp.contains("jira_workflow_export") && mcp.contains("jira_workflow_update"));
    assert!(mcp.contains("jira_screen_copy") && !mcp.contains("jira_screen_create"));
    assert!(!mcp.contains("user guide") && !mcp.contains("run workflow update"));
    assert!(plan.screens_summary().contains("run workflow update"));
    assert_eq!(
        client(&site(&[]).await)
            .plan_workflow_copy(&source, "Mine", None)
            .await
            .unwrap()
            .screens_summary_mcp(),
        "The copy shares no transition screens with the source."
    );
}

#[tokio::test]
async fn a_copy_of_a_workflow_with_no_transition_screen_says_so() {
    let server = site(&[]).await;
    let plan = client(&server)
        .plan_workflow_copy(&WorkflowSelector::NameOrId("Gate".into()), "Mine", None)
        .await
        .unwrap();
    assert!(plan.shared_screens.is_empty());
    assert!(plan.screen_lines().is_empty());
    assert_eq!(
        plan.screens_summary(),
        "The copy shares no transition screens with the source."
    );
}

#[test]
fn only_a_rule_that_names_a_screen_counts_as_one() {
    let workflow = json!({"transitions": [
        {"id": "1", "name": "A", "transitionScreen": {"ruleKey": "r", "parameters": {}}},
        {"id": "2", "name": "B", "transitionScreen": {"ruleKey": "r", "parameters": {"screenId": " "}}},
        {"id": "3", "name": "C", "transitionScreen": {"ruleKey": "r"}},
        {"id": "4", "name": "D", "transitionScreen": {"parameters": {"screen": "7"}}},
        {"id": "5", "name": "E"},
        {"id": "6", "name": "F", "transitionScreen": {"parameters": {"screenId": null, "screen": "7"}}}
    ]});
    // `screenId: null` falls back to `screen`; one screen on two transitions
    // is listed for each of them.
    let screens = transition_screens(&workflow);
    assert_eq!(
        screens
            .iter()
            .map(|s| (s.transition_name.as_str(), s.screen_id.as_str()))
            .collect::<Vec<_>>(),
        [("D", "7"), ("F", "7")]
    );
    assert!(transition_screens(&json!({})).is_empty());
    let hostile = SharedScreen {
        transition_id: "1".into(),
        transition_name: "Done\u{1b}[31m".into(),
        screen_id: "9".into(),
    };
    assert!(!hostile.line().contains('\u{1b}'));
}

#[tokio::test]
async fn a_copy_is_not_sent_unless_the_name_is_known_to_be_free() {
    for (status, body) in [
        (403, json!({"errorMessages": ["No"]})),
        (500, json!({"errorMessages": ["Broken"]})),
        (200, json!({})),
    ] {
        let server = site(&[]).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/workflows"))
            .and(wiremock::matchers::body_partial_json(
                json!({"workflowNames": ["Mine"]}),
            ))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .with_priority(1)
            .mount(&server)
            .await;
        let error = client(&server)
            .plan_workflow_copy(&WorkflowSelector::NameOrId("Gate".into()), "Mine", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("nothing was copied"), "{status}: {error}");
    }

    // Jira answers 404 when it has none of the name.
    let server = site(&[]).await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/workflows"))
        .and(wiremock::matchers::body_partial_json(
            json!({"workflowNames": ["Mine"]}),
        ))
        .respond_with(ResponseTemplate::new(404))
        .with_priority(1)
        .mount(&server)
        .await;
    client(&server)
        .plan_workflow_copy(&WorkflowSelector::NameOrId("Gate".into()), "Mine", None)
        .await
        .unwrap();
}

// ── update ──────────────────────────────────────────────────────

#[tokio::test]
async fn an_unedited_export_changes_nothing_even_with_other_rule_ids() {
    let server = MockServer::start().await;
    let mut live = export();
    // Jira gives some workflows' rules new IDs on every read.
    done(&mut live)["validators"][0]["id"] = json!("other");
    done(&mut live)["conditions"]["conditions"][0]["id"] = json!("other");
    mount_workflow(&server, &live).await;
    mount_statuses(&server).await;
    mount_usages(&server, &[], &[]).await;
    // What an export leaves out, or writes another way, is no change.
    let definition = edited(|d| {
        done(d)["validators"][0]["id"] = json!("mine");
        d["workflows"][0]["startPointLayout"] = json!({"x": -100, "y": 0});
        let first = &mut d["workflows"][0]["transitions"][0];
        for field in [
            "actions",
            "validators",
            "triggers",
            "properties",
            "description",
        ] {
            first.as_object_mut().unwrap().remove(field);
        }
        d["workflows"][0]["transitions"]
            .as_array_mut()
            .unwrap()
            .reverse();
    });
    let plan = client(&server)
        .plan_workflow_update(&definition)
        .await
        .unwrap();
    assert_eq!(plan.changes, Vec::<String>::new());
    assert_eq!(plan.problems, Vec::<String>::new());
    assert_eq!(plan.reach(), "No project uses it.");
}

async fn changes_of(edit: impl FnOnce(&mut Value)) -> Vec<String> {
    let server = site(&[]).await;
    client(&server)
        .plan_workflow_update(&edited(edit))
        .await
        .unwrap()
        .changes
}

#[tokio::test]
async fn every_change_to_a_rule_is_named() {
    assert_eq!(
        changes_of(|d| done(d)["validators"] = json!([])).await,
        ["Transition \"Done\" (ID 31): removes validator system:validate-field-value"]
    );
    assert_eq!(
        changes_of(|d| done(d)["validators"][0]["parameters"]["fieldsRequired"] = json!("cf_2"))
            .await,
        [
            "Transition \"Done\" (ID 31): changes validator system:validate-field-value: \
          fieldsRequired \"cf_1\" -> \"cf_2\""
        ]
    );
    assert_eq!(
        changes_of(|d| done(d)["actions"].as_array_mut().unwrap().reverse()).await,
        ["Transition \"Done\" (ID 31): reorders its post-functions"]
    );
    assert_eq!(
        changes_of(|d| {
            done(d)["actions"][0]["parameters"]
                .as_object_mut()
                .unwrap()
                .remove("value");
        })
        .await,
        [
            "Transition \"Done\" (ID 31): changes post-function system:update-field: \
          value \"1\" -> nothing"
        ]
    );
    assert_eq!(
        changes_of(|d| done(d)["conditions"]["operation"] = json!("ANY")).await,
        ["Transition \"Done\" (ID 31): changes how its conditions are combined"]
    );
    assert_eq!(
        changes_of(|d| {
            done(d).as_object_mut().unwrap().remove("conditions");
        })
        .await,
        ["Transition \"Done\" (ID 31): removes condition system:restrict-issue-transition"]
    );
    assert_eq!(
        changes_of(|d| {
            done(d)["conditions"]["conditionGroups"] = json!([{
                "operation": "ANY",
                "conditions": [{"ruleKey": "system:block-in-progress-approval"}]
            }]);
        })
        .await,
        ["Transition \"Done\" (ID 31): adds condition system:block-in-progress-approval"]
    );
    assert_eq!(
        changes_of(|d| {
            done(d)["transitionScreen"] =
                json!({"ruleKey": "system:transition-screen", "parameters": {"screenId": "3"}});
            done(d)["triggers"] = json!([{"ruleKey": "system:trigger", "parameters": {}}]);
        })
        .await,
        [
            "Transition \"Done\" (ID 31): adds screen rule system:transition-screen",
            "Transition \"Done\" (ID 31): adds trigger system:trigger"
        ]
    );
}

#[tokio::test]
async fn every_change_to_a_transition_and_workflow_is_named() {
    let changes = changes_of(|d| {
        let transition = done(d);
        transition["name"] = json!("Finish");
        transition["description"] = json!("Now");
        transition["type"] = json!("GLOBAL");
        transition["toStatusReference"] = json!("1");
        transition["links"] = json!([]);
        transition["properties"] = json!({});
        transition["customIssueEventId"] = json!("12");
        d["workflows"][0]["description"] = json!("Other");
        d["workflows"][0]["statuses"][1]["properties"] = json!({});
        d["workflows"][0]["statuses"][1]["approvalConfiguration"] = json!({"active": "true"});
        d["workflows"][0]["statuses"][0]["layout"] = json!({"x": 5.0, "y": 0.0});
    })
    .await;
    let done = "Transition \"Done\" (ID 31):";
    assert_eq!(
        changes,
        [
            "Changes the workflow's description".to_string(),
            "Changes the properties of status \"Done\"".to_string(),
            "Changes the approval configuration of status \"Done\"".to_string(),
            format!("{done} renames it to \"Finish\""),
            format!("{done} changes its description"),
            format!("{done} changes its type from DIRECTED to GLOBAL"),
            format!("{done} changes where it goes from \"Done\" to \"Open\""),
            format!("{done} changes where it starts from \"Open\" to no status"),
            format!("{done} changes its properties"),
            format!("{done} changes its custom event"),
            "Changes the diagram layout".to_string(),
        ]
    );
    assert_eq!(changes_of(done_port).await, ["Changes the diagram layout"]);
    assert_eq!(
        changes_of(|d| {
            d["workflows"][0]
                .as_object_mut()
                .unwrap()
                .remove("description");
        })
        .await,
        ["Clears the workflow's description"]
    );
}

#[tokio::test]
async fn a_reorder_is_a_change_except_of_the_initial_transition() {
    // Jira lists the initial transition where it likes.
    assert_eq!(
        changes_of(|d| d["workflows"][0]["transitions"]
            .as_array_mut()
            .unwrap()
            .reverse())
        .await,
        Vec::<String>::new()
    );
    assert_eq!(
        changes_of(|d| d["workflows"][0]["statuses"]
            .as_array_mut()
            .unwrap()
            .reverse())
        .await,
        ["Reorders the statuses"]
    );

    let mut live = export();
    let again = json!({"id": "41", "type": "GLOBAL", "toStatusReference": "1", "name": "Again"});
    live["workflows"][0]["transitions"]
        .as_array_mut()
        .unwrap()
        .push(again);
    let server = MockServer::start().await;
    mount_workflow(&server, &live).await;
    mount_statuses(&server).await;
    mount_usages(&server, &[], &[]).await;
    let mut swapped = live.clone();
    swapped["workflows"][0]["transitions"]
        .as_array_mut()
        .unwrap()
        .swap(1, 2);
    let plan = client(&server)
        .plan_workflow_update(&definition(&swapped))
        .await
        .unwrap();
    assert_eq!(plan.changes, ["Reorders the transitions"]);
}

#[tokio::test]
async fn a_deprecated_mark_jira_would_ignore_is_refused() {
    let marked = edited(|d| d["workflows"][0]["statuses"][1]["deprecated"] = json!(true));
    let server = site(&[]).await;
    let client_of = client(&server);
    let update = client_of.plan_workflow_update(&marked).await.unwrap();
    assert_eq!(
        update.problems,
        [
            "Status \"Done\" has `deprecated` true, which Jira ignores in a create and an update: \
          leave it as the export has it"
        ]
    );
    let create = client_of
        .plan_workflow_create(&marked, Some("Copy"))
        .await
        .unwrap();
    assert!(create.problems[0].ends_with("set it to false, or remove it"));

    // Kept as the site has it, it is no problem for an update; unmarked, it is.
    let mut live = export();
    live["workflows"][0]["statuses"][1]["deprecated"] = json!(true);
    let server = MockServer::start().await;
    mount_workflow(&server, &live).await;
    mount_statuses(&server).await;
    mount_usages(&server, &[], &[]).await;
    let client_of = client(&server);
    let kept = client_of.plan_workflow_update(&marked).await.unwrap();
    assert_eq!(kept.problems, Vec::<String>::new());
    let unmarked = client_of
        .plan_workflow_update(&definition(&export()))
        .await
        .unwrap();
    assert!(unmarked.problems[0].contains("has `deprecated` false"));
}

fn done_port(document: &mut Value) {
    done(document)["links"][0]["fromPort"] = json!(7);
}

#[tokio::test]
async fn statuses_and_transitions_added_and_removed_are_named() {
    let changes = changes_of(|d| {
        d["statuses"].as_array_mut().unwrap().push(json!(
            {"statusReference": "r", "name": "Review", "statusCategory": "IN_PROGRESS"}
        ));
        d["workflows"][0]["statuses"] = json!([
            {"statusReference": "1", "properties": {}, "layout": {"x": 0.0, "y": 0.0}},
            {"statusReference": "r", "properties": {}}
        ]);
        let transitions = d["workflows"][0]["transitions"].as_array_mut().unwrap();
        transitions.pop();
        transitions.push(json!({
            "id": "41", "type": "GLOBAL", "name": "Review", "toStatusReference": "r",
            "validators": [{"ruleKey": "system:check-permission-validator"}]
        }));
        transitions.push(json!(
            {"id": "51", "type": "GLOBAL", "name": "Reopen", "toStatusReference": "1"}
        ));
        d["workflows"][0]["statusMappings"] = json!([{
            "projectId": "10", "issueTypeId": "3",
            "statusMigrations": [{"oldStatusReference": "6", "newStatusReference": "r"}]
        }]);
        d["workflows"][0]["defaultStatusMappings"] =
            json!([{"oldStatusReference": "6", "newStatusReference": "1"}]);
    })
    .await;
    assert_eq!(
        changes,
        [
            "Removes status \"Done\"",
            "Adds status \"Review\"",
            "Creates the status \"Review\" on the site",
            "Removes transition \"Done\" (ID 31) and its rules: condition \
             system:restrict-issue-transition, validator system:validate-field-value, \
             post-function system:update-field, post-function system:change-assignee",
            "Adds transition \"Review\" (ID 41) to \"Review\" with: validator \
             system:check-permission-validator",
            "Adds transition \"Reopen\" (ID 51) to \"Open\"",
            "Moves issues from status \"Done\" to \"Open\"",
            "Moves issues from status \"Done\" to \"Review\" (project 10, issue type 3)",
        ]
    );
}

#[tokio::test]
async fn a_stale_renamed_or_read_only_workflow_is_a_problem() {
    let server = MockServer::start().await;
    let mut live = export();
    live["workflows"][0]["version"] = json!({"id": "v2", "versionNumber": 4});
    live["workflows"][0]["isEditable"] = json!(false);
    mount_workflow(&server, &live).await;
    mount_statuses(&server).await;
    mount_usages(&server, &[], &[]).await;
    let plan = client(&server)
        .plan_workflow_update(&edited(|d| d["workflows"][0]["name"] = json!("Other")))
        .await
        .unwrap();
    let problems = plan.problems.join("\n");
    assert!(problems.contains("does not let this workflow be edited"));
    assert!(problems.contains("exported at version 3, and the workflow is now at version 4"));
    assert!(problems.contains("does not rename a workflow"));
    assert_eq!(plan.named(), "workflow \"Gate\" (version 4)");
    assert!(refuse(&plan.problems, &[])
        .unwrap_err()
        .to_string()
        .starts_with("Nothing was written, for these 3 reasons:"));
}

#[tokio::test]
async fn an_update_names_the_projects_it_reaches() {
    let server = MockServer::start().await;
    mount_workflow(&server, &export()).await;
    mount_statuses(&server).await;
    Mock::given(method("GET"))
        .and(path(usage_path("projectUsages")))
        .and(query_param("nextPageToken", "a b"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                json!({"projects": {"values": [{"id": "12"}], "nextPageToken": ""}}),
            ),
        )
        .with_priority(1)
        .mount(&server)
        .await;
    mount(
        &server,
        "GET",
        &usage_path("projectUsages"),
        200,
        json!({"projects": {"values": [{"id": "10"}, {"id": "11"}], "nextPageToken": "a b"}}),
    )
    .await;
    mount(
        &server,
        "GET",
        "/rest/api/3/project/search",
        200,
        json!({"values": [
            {"id": "10", "key": "AAA", "name": "First"},
            {"id": "12", "key": "CCC", "name": "Third\nDelete?"}
        ]}),
    )
    .await;
    let plan = client(&server)
        .plan_workflow_update(&definition(&export()))
        .await
        .unwrap();
    assert_eq!(
        plan.reach(),
        "It applies at once to the 3 projects using it: AAA (First), project ID 11, CCC \
         (Third Delete?)."
    );
}

#[tokio::test]
async fn usages_that_cannot_be_read_stop_the_update() {
    for (body, expected) in [
        (json!({}), "no `projects`"),
        (json!({"projects": {}}), "Failed to parse"),
        (
            json!({"projects": {"nextPageToken": null}}),
            "Failed to parse",
        ),
        (json!({"projects": null}), "Failed to parse"),
        (
            json!({"projects": {"values": [], "nextPageToken": "again"}}),
            "repeated a page",
        ),
    ] {
        let server = MockServer::start().await;
        mount_workflow(&server, &export()).await;
        mount_statuses(&server).await;
        mount(&server, "GET", &usage_path("projectUsages"), 200, body).await;
        let error = client(&server)
            .plan_workflow_update(&definition(&export()))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{error}");
    }
}

#[tokio::test]
async fn an_update_returns_the_new_version_and_the_task() {
    let server = site(&[("10", "AAA")]).await;
    mount(
        &server,
        "POST",
        "/rest/api/3/workflows/update",
        200,
        json!({"taskId": "77", "workflows": [
            {"id": ID, "name": "Gate", "version": {"id": "v2", "versionNumber": 4}}
        ]}),
    )
    .await;
    let client = client(&server);
    let plan = client
        .plan_workflow_update(&edited(|d| done(d)["validators"] = json!([])))
        .await
        .unwrap();
    assert_eq!(
        plan.reach(),
        "It applies at once to the project using it: AAA (AAA project)."
    );
    assert!(client
        .check_workflow_update(&plan)
        .await
        .unwrap()
        .is_empty());
    let updated = client.send_workflow_update(&plan).await.unwrap();
    assert_eq!(updated.version_number, Some(4));
    assert_eq!(updated.task_id.as_deref(), Some("77"));
}

#[tokio::test]
async fn a_refused_or_unanswered_update_says_what_became_of_it() {
    for (status, expected) in [
        (
            409,
            "Nothing was changed: the workflow changed since it was read",
        ),
        (500, "may have been updated"),
        (400, "HTTP 400"),
    ] {
        let server = site(&[]).await;
        mount(
            &server,
            "POST",
            "/rest/api/3/workflows/update",
            status,
            json!({"errorMessages": ["no"]}),
        )
        .await;
        let client = client(&server);
        let plan = client
            .plan_workflow_update(&definition(&export()))
            .await
            .unwrap();
        let error = format!(
            "{:#}",
            client.send_workflow_update(&plan).await.unwrap_err()
        );
        assert!(error.contains(expected), "{status}: {error}");
    }
}

// ── tasks ───────────────────────────────────────────────────────

async fn site_with_task(status: &str) -> MockServer {
    let server = MockServer::start().await;
    mount(
        &server,
        "GET",
        "/rest/api/3/task/77",
        200,
        json!({"id": "77", "status": status, "progress": 40, "message": "moving"}),
    )
    .await;
    server
}

#[tokio::test]
async fn a_task_is_waited_for_until_it_ends() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/task/77"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"id": "77", "status": "RUNNING"})),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    mount(
        &server,
        "GET",
        "/rest/api/3/task/77",
        200,
        json!({"id": "77", "status": "COMPLETE", "progress": 100}),
    )
    .await;
    let task = client(&server)
        .wait_for_workflow_task("77", Duration::from_millis(1), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(task.status, "COMPLETE");
    assert_eq!(task.failure("workflow"), None);
}

#[tokio::test]
async fn a_task_that_fails_or_does_not_end_is_reported() {
    let server = site_with_task("FAILED").await;
    let task = client(&server)
        .wait_for_workflow_task("77", Duration::from_millis(1), Duration::from_secs(5))
        .await
        .unwrap();
    assert!(task
        .failure("workflow")
        .unwrap()
        .contains("ended FAILED: moving"));

    let server = site_with_task("RUNNING").await;
    let error = client(&server)
        .wait_for_workflow_task("77", Duration::from_millis(1), Duration::ZERO)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("has not finished after 0 s (status RUNNING, 40%)"));

    let jira = client(&server);
    let endless = jira.wait_for_workflow_task(
        "77",
        Duration::from_millis(1),
        Duration::from_secs(u64::MAX),
    );
    assert!(tokio::time::timeout(Duration::from_millis(20), endless)
        .await
        .is_err());

    let token = CancellationToken::new();
    token.cancel();
    let client = client(&server);
    let error = interrupt::scope(
        token,
        client.wait_for_workflow_task("77", Duration::from_secs(60), Duration::from_secs(60)),
    )
    .await
    .unwrap_err();
    assert!(error.is::<Cancelled>(), "{error}");
}

// ── delete ──────────────────────────────────────────────────────

#[tokio::test]
async fn an_unused_workflow_is_deleted() {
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
    let plan = client.plan_workflow_delete("Gate").await.unwrap();
    assert_eq!(plan.named(), "workflow \"Gate\"");
    client.send_workflow_delete(&plan).await.unwrap();
    assert_eq!(
        writes(&server).await,
        [format!("DELETE /rest/api/3/workflow/{ID}")]
    );
}

#[tokio::test]
async fn a_used_or_read_only_workflow_is_not_deleted() {
    let server = MockServer::start().await;
    mount_workflow(&server, &export()).await;
    mount_usages(&server, &["10"], &["200", "201"]).await;
    mount(
        &server,
        "GET",
        "/rest/api/3/project/search",
        200,
        json!({"values": [{"id": "10", "key": "AAA", "name": "First"}]}),
    )
    .await;
    mount(
        &server,
        "GET",
        "/rest/api/3/workflowscheme/200",
        200,
        json!({"id": 200, "name": "Software scheme"}),
    )
    .await;
    let error = client(&server)
        .plan_workflow_delete("Gate")
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        "Only an inactive workflow can be deleted, and the workflow \"Gate\" is in use by \
         workflow schemes: \"Software scheme\" (ID 200), ID 201; projects: AAA (First)"
    );

    let server = MockServer::start().await;
    let mut live = export();
    live["workflows"][0]["isEditable"] = json!(false);
    mount_workflow(&server, &live).await;
    let error = client(&server)
        .plan_workflow_delete("Gate")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("does not let the workflow \"Gate\""),
        "{error}"
    );
}

#[tokio::test]
async fn a_workflow_jira_does_not_find_is_named_as_not_found() {
    let server = MockServer::start().await;
    mount(
        &server,
        "POST",
        "/rest/api/3/workflows",
        404,
        json!({"errorMessages": ["Not found"]}),
    )
    .await;
    let client = client(&server);
    for workflow in ["Gate", ID] {
        let error = client
            .plan_workflow_delete(workflow)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(error, format!("Workflow {workflow:?} was not found."));
    }
}

#[tokio::test]
async fn server_and_data_center_are_refused_before_anything_is_sent() {
    let server = MockServer::start().await;
    let client = AtlassianClient::with_auth(
        &server.uri(),
        &crate::atlassian::auth::AtlassianAuth::Bearer {
            token: "pat".into(),
        },
    )
    .unwrap();
    assert!(client.plan_workflow_delete("Gate").await.is_err());
    assert!(client
        .plan_workflow_update(&definition(&export()))
        .await
        .is_err());
    assert!(client
        .validate_workflow(WorkflowWrite::Create, &json!({}))
        .await
        .is_err());
    assert!(server.received_requests().await.unwrap().is_empty());
}
