//! CLI command for moving JIRA issues to another project or issue type.

use std::io::{self, BufRead, Write};

use anyhow::Result;
use clap::Parser;

use super::bulk::{submit_with_io, BulkWriteArgs, IssueSelectionArgs, Submission, WaitPolicy};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::custom_fields::parse_field_arg;
use crate::atlassian::jira_bulk::{
    check_move_parent, issue_count, move_request_body, resolve_issue_type, BulkOperation,
};
use crate::atlassian::jira_bulk_move::{parse_status_map_args, resolve_move_mappings};
use crate::atlassian::jira_move_subtasks::{
    plan_move_subtasks, MoveDestination, MoveSubtasks, SubtaskChoices,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;

/// Moves issues to another project, issue type or parent (mirrors the
/// `jira_move` MCP tool).
#[derive(Parser)]
pub struct MoveCommand {
    /// The issues to move.
    #[command(flatten)]
    pub selection: IssueSelectionArgs,

    /// Destination project key.
    /// Also takes the project's URL.
    #[arg(long, value_name = "KEY", value_parser = pasted_url::project_key)]
    pub project: String,

    /// Destination issue type, by name (any case) or ID, as the destination
    /// project offers it.
    #[arg(long = "type", value_name = "NAME|ID")]
    pub issue_type: String,

    /// Destination parent issue (key or ID). Required when the type is a
    /// subtask type; makes the issues children of an epic otherwise. The
    /// prompt and the dry run refuse a parent Jira would: one of the issues
    /// moved, one that is not a level above the type, or, for a subtask, one
    /// in another project. Also takes the issue's URL.
    #[arg(long, value_name = "KEY", value_parser = pasted_url::issue_key)]
    pub parent: Option<String>,

    /// Moves the issues in status FROM to the destination's status TO, each a
    /// name (any case) or ID: `--status-map "In Review=In Progress"`. Can be
    /// used multiple times. FROM is a status the issues are in and the
    /// destination workflow lacks (Jira keeps a status it has), TO one of the
    /// destination workflow's. With it Jira stops sending statuses the
    /// destination lacks to its initial status, so each such status must be
    /// mapped. It does not reach subtasks that move with the issues: see
    /// --subtask-status-map.
    #[arg(long = "status-map", value_name = "FROM=TO")]
    pub status_map: Vec<String>,

    /// Gives a value for a field the destination requires, by name (any
    /// case) or ID on its create screen: `--field "Fix versions=1.0"`. Can
    /// be used multiple times. Issues that have a value keep it. VALUE is
    /// text: JFM for a rich-text field; for a list field, comma-separated
    /// values or `[a, b]`. Select options, versions, components and other
    /// values the screen lists are named (any case) or given by ID, and sent
    /// as IDs; other values as written. A field the destination does not
    /// require is refused, since Jira ignores it. With it Jira stops
    /// inferring required field values, so give one for each required field
    /// some issue leaves empty. It does not reach subtasks that move with the
    /// issues: see --subtask-field.
    #[arg(long = "field", value_name = "NAME=VALUE")]
    pub fields: Vec<String>,

    /// The type the subtasks that move to the destination project with the
    /// issues take there, by name (any case) or ID: one of its subtask types.
    /// Without it, and without --subtask-status-map or --subtask-field, Jira
    /// picks one. The subtasks must stay subtasks, so not with a --type above a
    /// task, such as an epic. With a subtask --type they go under --parent
    /// beside the issues.
    #[arg(long = "subtask-type", value_name = "NAME|ID")]
    pub subtask_type: Option<String>,

    /// Moves the subtasks that go to the destination project with the issues
    /// and are in status FROM to the status TO of their type's workflow there,
    /// each a name (any case) or ID, as --status-map does for the issues. Can
    /// be used multiple times. With it, map every status that workflow lacks
    /// among them. Without it such a subtask goes to the initial status; with
    /// a subtask --type and no --subtask option Jira refuses the move instead.
    /// Where the destination has more than one subtask type, name theirs with
    /// --subtask-type.
    #[arg(long = "subtask-status-map", value_name = "FROM=TO")]
    pub subtask_status_map: Vec<String>,

    /// Gives the subtasks that move to the destination project with the
    /// issues a value for a field their type there requires, as --field gives
    /// the issues one. Can be used multiple times. Subtasks that have a value
    /// keep it. With it Jira stops inferring required field values for them,
    /// so give one for each required field some subtask leaves empty. Where
    /// the destination has more than one subtask type, name theirs with
    /// --subtask-type.
    #[arg(long = "subtask-field", value_name = "NAME=VALUE")]
    pub subtask_fields: Vec<String>,

    /// Notification, wait, confirmation and dry-run flags.
    #[command(flatten)]
    pub write: BulkWriteArgs,
}

impl MoveCommand {
    /// Executes the move.
    pub async fn execute(self) -> Result<()> {
        let (client, _) = create_client()?;
        let mut reader = crate::cli::confirm::stdin_reader();
        self.run_with_io(
            &client,
            WaitPolicy::default(),
            &mut reader,
            &mut io::stdout(),
        )
        .await
    }

    pub(crate) async fn run_with_io(
        &self,
        client: &AtlassianClient,
        wait: WaitPolicy,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let status_map = parse_status_map_args("--status-map", &self.status_map)?;
        let parse = |flag: &str, fields: &[String]| {
            fields
                .iter()
                .map(|f| parse_field_arg(flag, f))
                .collect::<Result<Vec<_>>>()
        };
        let fields = parse("--field", &self.fields)?;
        let subtask_fields = parse("--subtask-field", &self.subtask_fields)?;
        let subtask_status_map =
            parse_status_map_args("--subtask-status-map", &self.subtask_status_map)?;
        let choices = SubtaskChoices {
            issue_type: self.subtask_type.as_deref(),
            status_map: &subtask_status_map,
            fields: &subtask_fields,
        };
        let keys = self.selection.resolve(client).await?;
        let types = client.get_project_all_issue_types(&self.project).await?;
        let issue_type = resolve_issue_type(&self.project, &self.issue_type, &types)?;
        check_move_parent(issue_type, self.parent.as_deref())?;
        // Only the prompt and the dry run tell of the sub-tasks, so a forced
        // move looks them up only to map them as chosen.
        let tell = !self.write.force || self.write.dry_run;
        let subtasks = if !tell && choices.is_empty() {
            MoveSubtasks::default()
        } else {
            let destination = MoveDestination {
                project: &self.project,
                issue_type,
                types: &types,
                parent: self.parent.as_deref(),
            };
            plan_move_subtasks(client, &keys, destination, choices, tell).await?
        };
        // After the sub-tasks' plan, which refuses a selection or a parent that
        // no mapping would make good.
        let mut mappings = resolve_move_mappings(
            client,
            &keys,
            &self.project,
            issue_type,
            &status_map,
            &fields,
        )
        .await?;
        mappings.subtasks = subtasks.mapping.clone();
        let body = move_request_body(
            &keys,
            &self.project,
            &issue_type.id,
            self.parent.as_deref(),
            &mappings,
            !self.write.no_notify,
        )?;
        let under = self
            .parent
            .as_deref()
            .map(|p| format!(" under {p}"))
            .unwrap_or_default();
        let submission = Submission {
            operation: BulkOperation::Move,
            summary: format!(
                "move {} to {} as {}{under}",
                subtasks.describe_moved(&issue_count(keys.len()), &keys),
                self.project,
                issue_type.name
            ),
            notes: subtasks.notes,
            body,
        };
        submit_with_io(client, &submission, &self.write, wait, reader, writer).await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod tests {
    use super::*;
    use crate::atlassian::jira_move_subtasks::tests::{mount_parents, mount_place, parent};
    use crate::cli::atlassian::jira::bulk::tests::{
        forced, mock_client, mount_task, run_out, selection, FAST,
    };
    use crate::test_support::writes_sent;
    use wiremock::matchers::{body_json, body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn mount_project(server: &MockServer) {
        crate::test_support::mount_named_keys(server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/DEST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "DEST",
                "issueTypes": [
                    {"id": "10113", "name": "Subtask", "subtask": true},
                    {"id": "10115", "name": "Story", "subtask": false},
                ],
            })))
            .mount(server)
            .await;
    }

    fn move_cmd(write: BulkWriteArgs) -> MoveCommand {
        MoveCommand {
            selection: selection(&["P-1", "P-2"]),
            project: "DEST".to_string(),
            issue_type: "story".to_string(),
            parent: None,
            status_map: vec![],
            fields: vec![],
            subtask_type: None,
            subtask_status_map: vec![],
            subtask_fields: vec![],
            write,
        }
    }

    #[tokio::test]
    async fn move_resolves_the_type_and_sends_the_mapping() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/move"))
            .and(body_json(serde_json::json!({
                "sendBulkNotification": true,
                "targetToSourcesMapping": {"DEST,10115": {
                    "inferClassificationDefaults": true,
                    "inferFieldDefaults": true,
                    "inferStatusDefaults": true,
                    "inferSubtaskTypeDefault": true,
                    "issueIdsOrKeys": ["P-1", "P-2"],
                }},
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = move_cmd(forced());
        let (result, out) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        result.unwrap();
        assert!(out.contains("Submitted bulk move task 77."), "{out}");
    }

    /// The destination workflow, the issues' statuses and the create screen,
    /// for a move with mappings.
    pub(crate) async fn mount_mapping_reads(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/DEST/statuses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "10113", "name": "Subtask", "subtask": true, "statuses": []},
                {"id": "10115", "name": "Story", "subtask": false, "statuses": [
                    {"id": "3", "name": "In Progress"},
                    {"id": "4", "name": "Done"},
                ]},
            ])))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_json(serde_json::json!({
                "issueIdsOrKeys": ["P-1", "P-2"],
                "fields": ["status"],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [
                    {"id": "1", "key": "P-1", "fields": {"status": {"id": "1", "name": "Review"}}},
                    {"id": "2", "key": "P-2", "fields": {"status": {"id": "4", "name": "Done"}}},
                ],
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/createmeta/DEST/issuetypes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0, "maxResults": 100, "total": 1,
                "issueTypes": [{"id": "10115", "name": "Story", "subtask": false}],
            })))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/createmeta/DEST/issuetypes/10115"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0, "maxResults": 100, "total": 4,
                "fields": [
                    {"fieldId": "fixVersions", "name": "Fix versions", "required": true,
                     "schema": {"type": "array", "items": "version", "system": "fixVersions"},
                     "allowedValues": [{"id": "10009", "name": "1.0"}, {"id": "10010", "name": "2.0"}]},
                    {"fieldId": "description", "name": "Description", "required": true,
                     "schema": {"type": "string", "system": "description"}},
                    {"fieldId": "customfield_10100", "name": "Team", "required": true,
                     "schema": {"type": "option",
                                "custom": "com.atlassian.jira.plugin.system.customfieldtypes:select"},
                     "allowedValues": [{"id": "10200", "value": "Red"}, {"id": "10201", "value": "Blue"}]},
                    {"fieldId": "labels", "name": "Labels", "required": false,
                     "schema": {"type": "array", "items": "string", "system": "labels"}},
                ],
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn move_with_mappings_sends_target_status_and_fields() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        mount_mapping_reads(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/move"))
            .and(body_json(serde_json::json!({
                "sendBulkNotification": true,
                "targetToSourcesMapping": {"DEST,10115": {
                    "inferClassificationDefaults": true,
                    "inferFieldDefaults": false,
                    "inferStatusDefaults": false,
                    "inferSubtaskTypeDefault": true,
                    "issueIdsOrKeys": ["P-1", "P-2"],
                    "targetStatus": [{"statuses": {"3": ["1"]}}],
                    "targetMandatoryFields": [{"fields": {
                        "fixVersions": {"retain": true, "type": "raw",
                                        "value": ["10009", "10010"]},
                        "customfield_10100": {"retain": true, "type": "raw", "value": ["10201"]},
                    }}],
                }},
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "77"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let mut cmd = move_cmd(forced());
        cmd.status_map = vec!["review=In Progress".to_string()];
        // Versions and options are named, or given by ID, and sent as IDs.
        cmd.fields = vec![
            "fix versions=1.0, 10010".to_string(),
            "team=blue".to_string(),
        ];
        let (result, out) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        result.unwrap();
        assert!(out.contains("Submitted bulk move task 77."), "{out}");
    }

    #[tokio::test]
    async fn move_refuses_values_jira_would_reject_or_ignore() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        mount_mapping_reads(&server).await;
        let client = mock_client(&server.uri());
        let mut cmd = move_cmd(forced());
        cmd.fields = vec!["Team=Purple".to_string()];
        let (result, _) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.contains("\"Purple\" is not one of its options: \"Red\" (id: 10200)"),
            "{err}"
        );
        let mut cmd = move_cmd(forced());
        cmd.fields = vec!["Labels=a".to_string()];
        let (result, _) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("is not required in the destination"), "{err}");
        // P-2 is in Done, which the destination has.
        let mut cmd = move_cmd(forced());
        cmd.status_map = vec!["Review=Done".to_string(), "Done=In Progress".to_string()];
        let (result, _) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("has status \"Done\" too"), "{err}");
    }

    #[tokio::test]
    async fn move_mapping_arguments_are_checked_before_any_request() {
        let client = mock_client("http://127.0.0.1:1");
        let mut cmd = move_cmd(forced());
        cmd.status_map = vec!["Review".to_string()];
        let (result, _) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        assert!(result.unwrap_err().to_string().contains("FROM=TO"));
        let mut cmd = move_cmd(forced());
        cmd.fields = vec!["Fix versions".to_string()];
        let (result, _) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        assert!(result.unwrap_err().to_string().contains("NAME=VALUE"));
    }

    #[tokio::test]
    async fn move_prompt_names_the_destination_and_parent() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        mount_parents(
            &server,
            vec![parent("P-1", "P", &[]), parent("P-2", "P", &[])],
        )
        .await;
        mount_place(&server, "DEST-5", "DEST", 0).await;
        let client = mock_client(&server.uri());
        let mut cmd = move_cmd(BulkWriteArgs::default());
        cmd.issue_type = "10113".to_string();
        cmd.parent = Some("DEST-5".to_string());
        let mut input = std::io::Cursor::new(b"\n".to_vec());
        let mut output = Vec::new();
        cmd.run_with_io(&client, FAST, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(
            out.contains("Move 2 issues (P-1, P-2) to DEST as Subtask under DEST-5? [y/N]"),
            "{out}"
        );
        assert!(out.contains("Cancelled."), "{out}");
    }

    #[tokio::test]
    async fn move_dry_run_shows_the_mapping_key() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        mount_parents(
            &server,
            vec![parent("P-1", "P", &[]), parent("P-2", "P", &[])],
        )
        .await;
        mount_place(&server, "DEST-5", "DEST", 0).await;
        let client = mock_client(&server.uri());
        let mut cmd = move_cmd(BulkWriteArgs {
            dry_run: true,
            no_notify: true,
            ..BulkWriteArgs::default()
        });
        cmd.parent = Some("DEST-5".to_string());
        let (result, out) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        result.unwrap();
        assert!(
            out.starts_with("Would move 2 issues (P-1, P-2) to DEST as Story under DEST-5."),
            "{out}"
        );
        assert!(out.contains("\"DEST,10115,DEST-5\""), "{out}");
        assert!(out.contains("\"sendBulkNotification\": false"), "{out}");
    }

    #[tokio::test]
    async fn move_prompt_and_dry_run_name_the_subtasks_and_what_happens_to_them() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        // The site's names are shown on a line each, without control
        // characters.
        mount_parents(
            &server,
            vec![
                parent(
                    "P-1",
                    "P",
                    &[("P-3", "1", "Review"), ("P-4", "1", "Review")],
                ),
                parent("P-2", "P", &[]),
            ],
        )
        .await;
        let client = mock_client(&server.uri());
        let mut cmd = move_cmd(BulkWriteArgs::default());
        cmd.issue_type = "Subtask".to_string();
        cmd.parent = Some("P-9\u{1b}[2J\nforged".to_string());
        let mut input = std::io::Cursor::new(b"n\n".to_vec());
        let mut output = Vec::new();
        cmd.run_with_io(&client, FAST, &mut input, &mut output)
            .await
            .unwrap_err();
        cmd.parent = Some("P-9".to_string());
        mount_place(&server, "P-9", "P", 0).await;
        // The project is the issues' own, so they are only converted.
        cmd.project = "P".to_string();
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/P"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issueTypes": [{"id": "10113", "name": "Subtask", "subtask": true}],
            })))
            .mount(&server)
            .await;
        let note = "Sub-tasks P-3, P-4 move under P-9 as well, since a sub-task cannot have \
                    sub-tasks of its own.\n";
        let summary = "2 issues (P-1, P-2) and their 2 sub-tasks (P-3, P-4) to P as Subtask \
                       under P-9";
        let mut input = std::io::Cursor::new(b"n\n".to_vec());
        let mut output = Vec::new();
        cmd.run_with_io(&client, FAST, &mut input, &mut output)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            format!("{note}Move {summary}? [y/N] Cancelled.\n")
        );

        cmd.write.dry_run = true;
        cmd.write.force = true;
        let (result, out) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        result.unwrap();
        assert!(
            out.starts_with(&format!("Would move {summary}.\n{note}\nPOST /rest")),
            "{out}"
        );
        assert!(
            writes_sent(&server)
                .await
                .iter()
                .all(|r| r == "POST /rest/api/3/issue/bulkfetch"),
            "nothing is moved"
        );
    }

    #[tokio::test]
    async fn a_forced_move_does_not_read_the_subtasks() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        mount_task(&server, "move", "COMPLETE").await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = move_cmd(forced());
        let (result, out) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        result.unwrap();
        assert_eq!(
            out,
            "Submitted bulk move task 77. Check it with `jiraiya jira bulk status 77`.\n"
        );
    }

    #[tokio::test]
    async fn a_failed_subtask_read_stops_before_the_prompt() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        let client = mock_client(&server.uri());
        let cmd = move_cmd(BulkWriteArgs::default());
        let (result, out) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("sub-tasks"), "{err}");
        assert!(out.is_empty(), "{out}");
    }

    #[tokio::test]
    async fn a_forced_move_maps_the_subtasks_as_chosen() {
        // rust-works/jiraiya#658.
        let server = MockServer::start().await;
        mount_project(&server).await;
        mount_parents(
            &server,
            vec![
                parent("P-1", "P", &[("P-3", "1", "Review")]),
                parent("P-2", "P", &[]),
            ],
        )
        .await;
        crate::test_support::mount_create_screen(
            &server,
            "DEST",
            "Subtask",
            serde_json::json!({"labels": {
                "name": "Labels", "required": true,
                "schema": {"type": "array", "items": "string", "system": "labels"}
            }}),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/move"))
            .and(body_partial_json(serde_json::json!({"targetToSourcesMapping": {
                "DEST,10115": {"inferSubtaskTypeDefault": false, "issueIdsOrKeys": ["P-1", "P-2"]},
                "DEST,10113": {
                    "inferSubtaskTypeDefault": false,
                    "inferFieldDefaults": false,
                    "issueIdsOrKeys": ["P-3"],
                    "targetMandatoryFields": [{"fields": {
                        "labels": {"retain": true, "type": "raw", "value": ["a", "b"]}
                    }}],
                },
            }})))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "79"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let mut cmd = move_cmd(forced());
        cmd.subtask_type = Some("subtask".to_string());
        cmd.subtask_fields = vec!["Labels=a,b".to_string()];
        let (result, out) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        result.unwrap();
        assert!(out.starts_with("Submitted bulk move task 79."), "{out}");

        // A choice that cannot be applied moves nothing.
        cmd.subtask_type = Some("Story".to_string());
        let (result, _) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("is not a subtask type"), "{err}");

        cmd.subtask_fields = vec!["Labels".to_string()];
        let (result, _) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        let err = result.unwrap_err().to_string();
        assert_eq!(err, "expected --subtask-field \"NAME=VALUE\", got 'Labels'");
    }

    #[tokio::test]
    async fn a_move_maps_the_subtasks_statuses_to_a_subtask_type() {
        // rust-works/jiraiya#742: the sub-tasks of an issue converted in
        // another project, in a status the workflow there lacks.
        let server = MockServer::start().await;
        mount_project(&server).await;
        mount_parents(
            &server,
            vec![
                parent("P-1", "P", &[("P-3", "1", "Review")]),
                parent("P-2", "P", &[]),
            ],
        )
        .await;
        mount_mapping_reads(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/move"))
            .and(body_partial_json(
                serde_json::json!({"targetToSourcesMapping": {
                    "DEST,10113,DEST-5": {
                        "inferStatusDefaults": true,
                        "inferSubtaskTypeDefault": false,
                        "issueIdsOrKeys": ["P-1", "P-2"],
                    },
                    "DEST,10113": {
                        "inferStatusDefaults": false,
                        "issueIdsOrKeys": ["P-3"],
                        "targetStatus": [{"statuses": {"3": ["1"]}}],
                    },
                }}),
            ))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "80"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/DEST/statuses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "10113", "name": "Subtask", "subtask": true,
                 "statuses": [{"id": "3", "name": "In Progress"}]},
            ])))
            .with_priority(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let mut cmd = move_cmd(forced());
        cmd.issue_type = "Subtask".to_string();
        cmd.parent = Some("DEST-5".to_string());
        cmd.subtask_status_map = vec!["review=in progress".to_string()];
        let (result, out) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        result.unwrap();
        assert!(out.starts_with("Submitted bulk move task 80."), "{out}");

        cmd.subtask_status_map = vec!["review".to_string()];
        let (result, _) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        let err = result.unwrap_err().to_string();
        assert_eq!(
            err,
            "expected --subtask-status-map \"FROM=TO\", got 'review'"
        );
    }

    #[tokio::test]
    async fn a_dry_run_and_a_prompt_refuse_what_jira_would() {
        // rust-works/jiraiya#741: a sub-task beside a standard issue, and a
        // parent Jira refuses.
        let server = MockServer::start().await;
        mount_project(&server).await;
        mount_parents(
            &server,
            vec![
                serde_json::json!({"id": "1", "key": "P-1", "fields": {
                    "issuetype": {"subtask": false},
                }}),
                serde_json::json!({"id": "2", "key": "P-2", "fields": {
                    "issuetype": {"subtask": true}, "parent": {"key": "P-1"},
                }}),
            ],
        )
        .await;
        let client = mock_client(&server.uri());
        for write in [
            BulkWriteArgs::default(),
            BulkWriteArgs {
                dry_run: true,
                ..BulkWriteArgs::default()
            },
        ] {
            let cmd = move_cmd(write);
            let (result, out) =
                run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
            let err = result.unwrap_err().to_string();
            assert!(
                err.starts_with("Sub-task P-2 cannot move in one move with P-1:"),
                "{err}"
            );
            assert!(out.is_empty(), "{out}");
        }

        let server = MockServer::start().await;
        mount_project(&server).await;
        mount_parents(
            &server,
            vec![parent("P-1", "P", &[]), parent("P-2", "P", &[])],
        )
        .await;
        mount_place(&server, "P-2", "DEST", 1).await;
        let client = mock_client(&server.uri());
        let mut cmd = move_cmd(BulkWriteArgs {
            dry_run: true,
            ..BulkWriteArgs::default()
        });
        cmd.parent = Some("P-2".to_string());
        let (result, out) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "P-2 is one of the issues moved, and cannot be their parent"
        );
        assert!(out.is_empty(), "{out}");
    }

    #[tokio::test]
    async fn a_forced_move_leaves_the_parent_to_jira() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        mount_task(&server, "move", "COMPLETE").await;
        let client = mock_client(&server.uri());
        let mut cmd = move_cmd(forced());
        cmd.parent = Some("DEST-5".to_string());
        let (result, out) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        result.unwrap();
        assert!(out.starts_with("Submitted bulk move task 77."), "{out}");
        assert!(
            !server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .any(|r| r.url.path() == "/rest/api/3/issue/DEST-5"),
            "the parent is not read"
        );
    }

    #[test]
    fn move_parses_the_subtask_flags() {
        let cmd = MoveCommand::try_parse_from([
            "move",
            "P-1",
            "--project",
            "DEST",
            "--type",
            "Task",
            "--subtask-type",
            "Sub-task",
            "--subtask-field",
            "Team=Red",
            "--subtask-field",
            "Size=1",
            "--subtask-status-map",
            "In Review=Done",
        ])
        .unwrap();
        assert_eq!(cmd.subtask_status_map, ["In Review=Done"]);
        assert_eq!(cmd.subtask_type.as_deref(), Some("Sub-task"));
        assert_eq!(cmd.subtask_fields, ["Team=Red", "Size=1"]);
    }

    #[tokio::test]
    async fn move_to_a_subtask_type_needs_a_parent() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        let client = mock_client(&server.uri());
        let mut cmd = move_cmd(forced());
        cmd.issue_type = "Subtask".to_string();
        let (result, out) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("is a subtask type"), "{err}");
        assert!(out.is_empty(), "{out}");
    }

    #[tokio::test]
    async fn move_with_an_unknown_type_lists_the_choices() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        let client = mock_client(&server.uri());
        let mut cmd = move_cmd(forced());
        cmd.issue_type = "Bug".to_string();
        let (result, _) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("\"Story\" (id: 10115)"), "{err}");
    }

    #[tokio::test]
    async fn move_wait_succeeds_when_every_issue_moved() {
        let server = MockServer::start().await;
        mount_project(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/bulk/issues/move"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(serde_json::json!({"taskId": "78"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/queue/78"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "taskId": "78", "status": "COMPLETE", "progressPercent": 100,
                "totalIssueCount": 2, "processedAccessibleIssues": [1, 2],
                "failedAccessibleIssues": {}, "invalidOrInaccessibleIssueCount": 0,
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let cmd = move_cmd(BulkWriteArgs {
            wait: true,
            ..forced()
        });
        let (result, out) = run_out(async |r, w| cmd.run_with_io(&client, FAST, r, w).await).await;
        result.unwrap();
        assert!(
            out.ends_with("Bulk task 78: COMPLETE, 100% (2 of 2 issues processed).\n"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn execute_drives_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = MockServer::start().await;
        mount_project(&server).await;
        mount_task(&server, "move", "COMPLETE").await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        move_cmd(forced()).execute().await.unwrap();
    }
}
