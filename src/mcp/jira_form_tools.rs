//! MCP tool handlers for Jira Forms (ProForma) on issues
//! (rust-works/jiraiya#478).
//!
//! Each tool builds a client with `create_client` and delegates to a `*_yaml`
//! helper so tests can drive it directly against a `wiremock` server.

use std::collections::BTreeMap;

use anyhow::{bail, Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::error::tool_error;
use super::server::JiraiyaServer;
use super::truncate::{build_record_result, build_truncated_result, write_result};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_form::{
    JiraFormAction, JiraFormAnswerInput, JiraFormAnswerPlan, JiraFormChange, JiraFormFieldWrite,
    JiraFormStatus, JiraFormTransition, JiraFormVisibility,
};
use crate::cli::atlassian::helpers::create_client;

/// Parameters for the `jira_form_list` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraFormListParams {
    /// Issue key or ID (e.g. `PROJ-123`).
    pub key: String,
}

/// Parameters for the `jira_form_get` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraFormGetParams {
    /// Issue key or ID (e.g. `PROJ-123`).
    pub key: String,
    /// The form's ID on the issue, from `jira_form_list`.
    pub form_id: String,
}

/// Parameters for the `jira_form_answer` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraFormAnswerParams {
    /// Issue key or ID (e.g. `PROJ-123`).
    pub key: String,
    /// The form's ID on the issue, from `jira_form_list`.
    pub form_id: String,
    /// Answers by question ID, key or label. A value is a string or number, or
    /// an array for several choices or users or the levels of a cascading
    /// choice from the top. A choice is its label or ID, a user an account ID
    /// or `me`, a date `YYYY-MM-DD`, a time `HH:MM`, both
    /// `YYYY-MM-DD HH:MM`, a paragraph markdown. `null`, `""`, `[]` or a
    /// blank paragraph clears the answer. Questions left out keep their
    /// answers.
    #[serde(default)]
    pub answers: BTreeMap<String, Value>,
    /// For a question with an "other" choice, by question: the text to give
    /// it, which also chooses it. Alone on a question where several choices
    /// can be made, it adds "other" to those already chosen.
    #[serde(default)]
    pub other: BTreeMap<String, String>,
    /// Must be `true` when the save would overwrite or empty Jira field
    /// values as the dry run lists under `overwrites`.
    #[serde(default)]
    pub allow_field_overwrite: bool,
    /// When `true`, check the answers and return what would be saved.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_form_submit` and `jira_form_reopen` tools.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JiraFormTransitionParams {
    /// Issue key or ID (e.g. `PROJ-123`).
    pub key: String,
    /// The form's ID on the issue, from `jira_form_list`.
    pub form_id: String,
    /// Must be `true` to go ahead (ignored when `dry_run: true`).
    #[serde(default)]
    pub confirm: bool,
    /// When `true`, return what would be done without doing it.
    #[serde(default)]
    pub dry_run: bool,
}

/// The dry run of a save.
#[derive(Serialize)]
struct AnswerDryRun<'a> {
    dry_run: bool,
    method: &'static str,
    /// Below the Forms API's root.
    path: String,
    #[serde(flatten)]
    plan: &'a JiraFormAnswerPlan,
}

/// What says that a save was done, which the response cap never cuts.
#[derive(Serialize)]
struct Saved<'a> {
    saved: bool,
    status: JiraFormStatus,
    issue: &'a str,
    form_id: &'a str,
    /// The Jira fields whose values were overwritten.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    overwritten: Vec<&'a str>,
}

/// What a save replaced and sent, which the response cap may cut.
#[derive(Serialize)]
struct SavedDetail<'a> {
    form_name: &'a str,
    visibility: JiraFormVisibility,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    warnings: &'a [String],
    changes: &'a [JiraFormChange],
    #[serde(skip_serializing_if = "<[JiraFormFieldWrite]>::is_empty")]
    overwrites: &'a [JiraFormFieldWrite],
    body: &'a Value,
}

/// The dry run of a submit or reopen.
#[derive(Serialize)]
struct TransitionDryRun<'a> {
    dry_run: bool,
    method: &'static str,
    /// Below the Forms API's root.
    path: String,
    #[serde(flatten)]
    transition: &'a JiraFormTransition,
}

/// The result of a submit or reopen.
#[derive(Serialize)]
struct Transitioned<'a> {
    key: &'a str,
    form_id: &'a str,
    status: JiraFormStatus,
    /// Whether anything was sent.
    changed: bool,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    warnings: &'a [String],
}

/// One `answers` value as the strings it gives.
fn answer_values(question: &str, value: &Value) -> Result<Vec<String>> {
    let one = |value: &Value| match value {
        Value::String(text) => Ok(text.clone()),
        Value::Number(number) => Ok(number.to_string()),
        other => bail!(
            "The answer to {question:?} must be a string, a number or an array of them, not {other}"
        ),
    };
    match value {
        Value::Null => Ok(Vec::new()),
        Value::String(text) if text.is_empty() => Ok(Vec::new()),
        Value::Array(items) => items.iter().map(one).collect(),
        value => Ok(vec![one(value)?]),
    }
}

/// The `answers` and `other` parameters, gathered by question.
fn answer_inputs(
    answers: &BTreeMap<String, Value>,
    other: &BTreeMap<String, String>,
) -> Result<Vec<JiraFormAnswerInput>> {
    let mut inputs = Vec::new();
    for (question, value) in answers {
        let values = answer_values(question, value)?;
        let other = other.get(question).cloned();
        if values.is_empty() && other.is_some() {
            bail!("{question:?} is both cleared and answered");
        }
        inputs.push(JiraFormAnswerInput {
            question: question.clone(),
            values,
            other,
        });
    }
    for (question, text) in other {
        if !answers.contains_key(question) {
            inputs.push(JiraFormAnswerInput {
                question: question.clone(),
                values: Vec::new(),
                other: Some(text.clone()),
            });
        }
    }
    if inputs.iter().any(|i| i.other.as_deref() == Some("")) {
        bail!("`other` takes a text");
    }
    Ok(inputs)
}

pub(crate) async fn form_list_yaml(client: &AtlassianClient, key: &str) -> Result<String> {
    let forms = client.list_issue_forms(key).await?;
    serde_norway::to_string(&forms).context("Failed to serialize Jira forms as YAML")
}

pub(crate) async fn form_get_yaml(
    client: &AtlassianClient,
    key: &str,
    form_id: &str,
) -> Result<String> {
    let form = client.get_issue_form(key, form_id).await?;
    serde_norway::to_string(&form).context("Failed to serialize the Jira form as YAML")
}

/// The answer of a save: the YAML, and how much of its start says what was
/// done.
pub(crate) async fn form_answer_yaml(
    client: &AtlassianClient,
    params: &JiraFormAnswerParams,
) -> Result<(String, usize)> {
    let inputs = answer_inputs(&params.answers, &params.other)?;
    let plan = client
        .plan_form_answers(&params.key, &params.form_id, &inputs)
        .await?;
    if params.dry_run {
        let yaml = serde_norway::to_string(&AnswerDryRun {
            dry_run: true,
            method: "PUT",
            path: AtlassianClient::form_answers_path(&plan)?,
            plan: &plan,
        })
        .context("Failed to serialize the dry run as YAML")?;
        return Ok((yaml, 0));
    }
    if !plan.overwrites.is_empty() && !params.allow_field_overwrite {
        bail!(
            "Nothing was saved. {}. Pass `allow_field_overwrite: true` to save anyway",
            plan.warnings.join(". ")
        );
    }
    let status = client.save_form_answers(&plan).await?;
    let context = "Failed to serialize the saved answers as YAML";
    let mut yaml = serde_norway::to_string(&Saved {
        saved: true,
        status,
        issue: &plan.issue,
        form_id: &plan.form_id,
        overwritten: plan
            .overwrites
            .iter()
            .map(|o| o.jira_field.as_str())
            .collect(),
    })
    .context(context)?;
    let record = yaml.len();
    let detail = serde_norway::to_string(&SavedDetail {
        form_name: &plan.form_name,
        visibility: plan.visibility,
        warnings: &plan.warnings,
        changes: &plan.changes,
        overwrites: &plan.overwrites,
        body: &plan.body,
    })
    .context(context)?;
    yaml.push_str(&detail);
    Ok((yaml, record))
}

/// Refuses an unconfirmed submit or reopen, before anything is read.
fn ensure_confirmed(params: &JiraFormTransitionParams, action: JiraFormAction) -> Result<()> {
    if params.confirm || params.dry_run {
        return Ok(());
    }
    bail!(
        "Refusing to {} form {} on {}: pass `confirm: true` (`dry_run: true` shows what it \
         would do)",
        action.name(),
        params.form_id,
        params.key
    );
}

pub(crate) async fn form_transition_yaml(
    client: &AtlassianClient,
    params: &JiraFormTransitionParams,
    action: JiraFormAction,
) -> Result<String> {
    ensure_confirmed(params, action)?;
    let transition = client
        .plan_form_transition(&params.key, &params.form_id, action)
        .await?;
    if params.dry_run {
        return serde_norway::to_string(&TransitionDryRun {
            dry_run: true,
            method: "PUT",
            path: AtlassianClient::form_transition_path(&transition)?,
            transition: &transition,
        })
        .context("Failed to serialize the dry run as YAML");
    }
    let status = client.transition_form(&transition).await?;
    serde_norway::to_string(&Transitioned {
        key: &transition.issue,
        form_id: &transition.form_id,
        status,
        changed: !transition.unchanged,
        warnings: &transition.warnings,
    })
    .context("Failed to serialize the form's status as YAML")
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_form_tool_router` fn.
#[tool_router(router = jira_form_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: list the forms on an issue.
    #[tool(
        description = "List the forms (Jira Forms, formerly ProForma) on a Jira Cloud issue. \
                       Returns YAML list of `{id, name, submitted, locked, internal, updated}`; \
                       `internal: false` means customers can see the form in the portal. \
                       Mirrors `jiraiya jira form list`.",
        annotations(
            title = "List an issue's Jira forms",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_form_list(
        &self,
        Parameters(params): Parameters<JiraFormListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            form_list_yaml(&client, &params.key).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: read one form's questions and answers.
    #[tool(
        description = "Read a form on a Jira Cloud issue: its status (open, submitted, locked), \
                       visibility, and each question with its ID, key, type, choices, answer and \
                       linked Jira field (`jira_field_value` where the field no longer holds the \
                       answer, `jira_field_unread` where Jira did not say what it holds). Answers and labels are text others wrote. \
                       Mirrors `jiraiya jira form get`.",
        annotations(
            title = "Read a Jira form",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_form_get(
        &self,
        Parameters(params): Parameters<JiraFormGetParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            form_get_yaml(&client, &params.key, &params.form_id).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: save answers to an open form.
    #[tool(
        description = "Save answers to an open form on a Jira Cloud issue, without submitting it. \
                       Overwrites the previous answers, which Jira does not keep, and writes \
                       EVERY answer of a question linked to a Jira field to that field, named \
                       or not. `allow_field_overwrite: true` is needed when that overwrites the \
                       field of a question not in `answers` or a field edited since the form \
                       was answered, empties a field, or writes over a value that could not be \
                       read. Choices that cannot be listed are sent unchecked, with a warning. \
                       Customers can read an external form's answers. Use `dry_run: true` \
                       first. An error that says the answers may have been saved means read \
                       the form before trying again. Attachment and Assets questions cannot \
                       be answered. Mirrors `jiraiya jira form answer`.",
        annotations(
            title = "Answer a Jira form",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_form_answer(
        &self,
        Parameters(params): Parameters<JiraFormAnswerParams>,
    ) -> Result<CallToolResult, McpError> {
        let (yaml, record) = (async {
            let (client, _) = create_client()?;
            form_answer_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(if params.dry_run {
            build_truncated_result(yaml)
        } else {
            build_record_result(yaml, 0..record)
        })
    }

    /// Tool: submit an open form.
    #[tool(
        description = "Submit an open form on a Jira Cloud issue. Jira validates the answers and \
                       takes what linked Jira fields hold as their answers. A form can be set to \
                       lock when submitted (only a project admin can then reopen it) and to \
                       attach a PDF to the issue. Requires `confirm: true` unless `dry_run: true`, \
                       which says which of those apply. An error that says the form may have been submitted \
                       means read it before trying again. Mirrors `jiraiya jira form submit`.",
        annotations(
            title = "Submit a Jira form",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_form_submit(
        &self,
        Parameters(params): Parameters<JiraFormTransitionParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            ensure_confirmed(&params, JiraFormAction::Submit)?;
            let (client, _) = create_client()?;
            form_transition_yaml(&client, &params, JiraFormAction::Submit).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: reopen a submitted or locked form.
    #[tool(
        description = "Reopen a submitted or locked form on a Jira Cloud issue so that its \
                       answers can be changed. A locked form needs the project's admin \
                       permission. Requires `confirm: true` unless `dry_run: true`. \
                       Mirrors `jiraiya jira form reopen`.",
        annotations(
            title = "Reopen a Jira form",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_form_reopen(
        &self,
        Parameters(params): Parameters<JiraFormTransitionParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            ensure_confirmed(&params, JiraFormAction::Reopen)?;
            let (client, _) = create_client()?;
            form_transition_yaml(&client, &params, JiraFormAction::Reopen).await
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::auth::test_util::EnvGuard;
    use crate::atlassian::jira_form::test_support::*;

    fn answer_params(value: Value) -> JiraFormAnswerParams {
        let mut object = json!({"key": ISSUE, "form_id": FORM});
        object
            .as_object_mut()
            .unwrap()
            .extend(value.as_object().unwrap().clone());
        serde_json::from_value(object).unwrap()
    }

    fn transition_params(confirm: bool, dry_run: bool) -> JiraFormTransitionParams {
        JiraFormTransitionParams {
            key: ISSUE.to_string(),
            form_id: FORM.to_string(),
            confirm,
            dry_run,
        }
    }

    async fn site(summary_answer: &str) -> MockServer {
        let server = MockServer::start().await;
        mount_form(
            &server,
            "o",
            "i",
            json!({"14": {"text": summary_answer}}),
            "Title",
        )
        .await;
        mount_get(&server, &format!("{API}/issue/{ISSUE}/form"), json!([])).await;
        Mock::given(method("PUT"))
            .and(path(form_path("")))
            .respond_with(ResponseTemplate::new(200).set_body_json(form_body("o", "i", json!({}))))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(form_path("/action/submit")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "submitted"})))
            .mount(&server)
            .await;
        server
    }

    #[test]
    fn values_are_strings_numbers_or_arrays_and_empty_ones_clear() {
        let answers: BTreeMap<String, Value> = serde_json::from_value(json!({
            "a": "x", "b": 2, "c": ["y", 3], "d": "", "e": null, "f": [],
        }))
        .unwrap();
        let other = BTreeMap::from([
            ("a".to_string(), "mine".to_string()),
            ("z".to_string(), "only".to_string()),
        ]);
        let inputs = answer_inputs(&answers, &other).unwrap();
        let values: Vec<Vec<&str>> = inputs
            .iter()
            .map(|i| i.values.iter().map(String::as_str).collect())
            .collect();
        let empty = Vec::<&str>::new;
        assert_eq!(
            values,
            [
                vec!["x"],
                vec!["2"],
                vec!["y", "3"],
                empty(),
                empty(),
                empty(),
                empty()
            ]
        );
        assert_eq!(inputs[0].other.as_deref(), Some("mine"));
        assert_eq!(inputs[6].question, "z");

        for bad in [json!({"a": true}), json!({"a": {}}), json!({"a": [null]})] {
            let answers = serde_json::from_value(bad).unwrap();
            assert!(answer_inputs(&answers, &BTreeMap::new()).is_err());
        }
        let cleared = BTreeMap::from([("a".to_string(), Value::Null)]);
        let texts = BTreeMap::from([("a".to_string(), "x".to_string())]);
        let both = answer_inputs(&cleared, &texts).unwrap_err().to_string();
        assert!(both.contains("both cleared and answered"), "{both}");
        let empty_text = BTreeMap::from([("a".to_string(), String::new())]);
        assert!(answer_inputs(&BTreeMap::new(), &empty_text).is_err());
    }

    #[tokio::test]
    async fn a_save_must_be_allowed_to_overwrite_an_edited_field() {
        let server = site("Old title").await;
        let client = client(&server);
        let params = |extra: Value| {
            let mut value = json!({"answers": {"short": "x"}});
            value
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            answer_params(value)
        };

        let (dry, _) = form_answer_yaml(&client, &params(json!({"dry_run": true})))
            .await
            .unwrap();
        assert!(dry.contains("dry_run: true"), "{dry}");
        assert!(dry.contains("overwrites:"), "{dry}");
        let refused = form_answer_yaml(&client, &params(json!({})))
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains("allow_field_overwrite: true"), "{refused}");
        assert!(refused.contains("summary"), "{refused}");
        assert!(writes(&server).await.is_empty());

        let (saved, record) =
            form_answer_yaml(&client, &params(json!({"allow_field_overwrite": true})))
                .await
                .unwrap();
        assert!(saved.contains("status: open"), "{saved}");
        assert!(saved.contains("body:"), "{saved}");
        assert_eq!(writes(&server).await.len(), 1);

        // What says the save was done is kept under any cap, and what it
        // replaced is not.
        let head = &saved[..record];
        assert!(head.contains("saved: true"), "{head}");
        assert!(head.contains("overwritten:\n- summary"), "{head}");
        assert!(!head.contains("Old title"), "{head}");
        let _cap = crate::mcp::truncate::capping::cap_responses_at(10);
        let result = build_record_result(saved.clone(), 0..record);
        let shown = crate::mcp::truncate::capping::texts(&result)[0].clone();
        assert!(shown.starts_with(head), "{shown}");
        assert!(!shown.contains("body:"), "{shown}");
    }

    #[tokio::test]
    async fn a_submit_is_refused_unconfirmed_and_dry_runs_without_writing() {
        let server = site("Title").await;
        let client = client(&server);

        let refused = form_transition_yaml(
            &client,
            &transition_params(false, false),
            JiraFormAction::Submit,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(refused.contains("confirm: true"), "{refused}");
        assert!(server.received_requests().await.unwrap().is_empty());

        let dry = form_transition_yaml(
            &client,
            &transition_params(false, true),
            JiraFormAction::Submit,
        )
        .await
        .unwrap();
        assert!(dry.contains("method: PUT"), "{dry}");
        assert!(dry.contains("/action/submit"), "{dry}");
        assert!(writes(&server).await.is_empty());

        let done = form_transition_yaml(
            &client,
            &transition_params(true, false),
            JiraFormAction::Submit,
        )
        .await
        .unwrap();
        assert!(done.contains("status: submitted"), "{done}");
        assert!(done.contains("changed: true"), "{done}");

        let reopened = form_transition_yaml(
            &client,
            &transition_params(true, false),
            JiraFormAction::Reopen,
        )
        .await
        .unwrap();
        assert!(reopened.contains("changed: false"), "{reopened}");
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn mcp_handlers_return_success() {
        let server = site("Title").await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let srv = JiraiyaServer::new();

        let list = srv
            .jira_form_list(Parameters(JiraFormListParams {
                key: ISSUE.to_string(),
            }))
            .await
            .unwrap();
        let get = srv
            .jira_form_get(Parameters(JiraFormGetParams {
                key: ISSUE.to_string(),
                form_id: FORM.to_string(),
            }))
            .await
            .unwrap();
        let answered = srv
            .jira_form_answer(Parameters(answer_params(
                json!({"answers": {"short": "x"}}),
            )))
            .await
            .unwrap();
        let submitted = srv
            .jira_form_submit(Parameters(transition_params(true, false)))
            .await
            .unwrap();
        let reopened = srv
            .jira_form_reopen(Parameters(transition_params(true, false)))
            .await
            .unwrap();
        for unconfirmed in [
            srv.jira_form_submit(Parameters(transition_params(false, false)))
                .await,
            srv.jira_form_reopen(Parameters(transition_params(false, false)))
                .await,
        ] {
            assert!(unconfirmed.is_err());
        }
        for result in [list, get, answered, submitted, reopened] {
            assert!(!result.is_error.unwrap_or(false));
        }
    }
}
