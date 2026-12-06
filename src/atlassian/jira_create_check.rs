//! What a create dry run and a clone plan check of a new issue.
//!
//! Before anything is sent they check its type and parent
//! ([`crate::atlassian::jira_hierarchy`]), and the fields its create screen
//! requires (rust-works/jiraiya#673).
//!
//! A create of one issue leaves all of it to Jira, which refuses it without
//! making anything and names what is wrong.

use std::collections::BTreeMap;

use anyhow::{bail, Context, Result};
use serde_json::Value;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_hierarchy::{check_new_issue, find_issue_type, project_types};
use crate::atlassian::jira_types::{CreateScreen, JiraIssueType};

/// The fields a create screen may require that a create need not give: the
/// project and the type are always sent, and Jira fills in the reporter and the
/// assignee.
const LEFT_TO_JIRA: [&str; 4] = ["project", "issuetype", "reporter", "assignee"];

/// A new issue as it is to be created.
#[derive(Debug, Clone, Copy)]
pub struct NewIssue<'a> {
    /// The key of its project.
    pub project: &'a str,
    /// The name of its issue type, as given.
    pub issue_type: &'a str,
    /// The values sent as fields, keyed by field ID, in API shape.
    pub fields: &'a BTreeMap<String, Value>,
    /// Whether a summary is sent apart from `fields`.
    pub summary: bool,
    /// Whether a description that holds something is sent apart from `fields`.
    pub description: bool,
    /// Whether labels are sent apart from `fields`.
    pub labels: bool,
    /// The create screen, if it has been read already.
    pub screen: Option<&'a CreateScreen>,
}

impl NewIssue<'_> {
    /// Whether the create gives field `id` a value, or has no need to.
    fn fills(&self, id: &str) -> bool {
        LEFT_TO_JIRA.contains(&id)
            || match id {
                "summary" if self.summary => true,
                "description" if self.description => true,
                "labels" if self.labels => true,
                _ => self.fields.get(id).is_some_and(|value| !is_blank(value)),
            }
    }
}

/// Whether a field value, in API shape, leaves its field empty.
fn is_blank(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        Value::Array(items) => items.is_empty(),
        // An empty object, an ADF document with nothing in it, or a cleared
        // time tracking object whose estimates are empty/null.
        Value::Object(object) => {
            object.is_empty()
                || (object.get("type").and_then(Value::as_str) == Some("doc")
                    && object
                        .get("content")
                        .and_then(Value::as_array)
                        .is_some_and(Vec::is_empty))
                || object
                    .values()
                    .all(|v| v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()))
        }
        _ => false,
    }
}

/// What a create dry run checks of the issue itself.
///
/// Beyond what
/// [`plan_create_fields`](crate::atlassian::create::plan_create_fields)
/// resolves, it checks that the project has the issue type, that Jira takes
/// the `parent` among the fields ([`check_new_issue`]), and that no field the
/// create screen requires is left empty ([`required_left_empty`]).
///
/// Returns the type's name as the site spells it.
///
/// # Errors
///
/// As above, or when the issue types, the parent or the create screen cannot
/// be read.
pub async fn check_create(client: &AtlassianClient, issue: &NewIssue<'_>) -> Result<String> {
    let types = project_types(client, issue.project).await?;
    let parent = issue.fields.get("parent");
    check_new_issue(client, &types, issue.project, issue.issue_type, parent).await?;
    let found = find_issue_type(&types, issue.project, issue.issue_type)?;
    if let Some(refusal) = required_left_empty(client, found, issue).await? {
        bail!(
            "{refusal}. Give each with `--set-field NAME=VALUE` (MCP: `custom_fields`), or in the \
             document: a frontmatter key, `custom_fields:` or, for the description, the body"
        );
    }
    Ok(found.name.clone())
}

/// Says which required fields the create of `issue` would leave empty, if any.
///
/// They are those of the create screen of `issue_type`, the type of `issue`. A
/// field Jira gives a value of its own when none is sent, as it does the
/// priority, is not one, unless the create sends it empty.
///
/// # Errors
///
/// When the create screen has to be read and cannot be.
pub async fn required_left_empty(
    client: &AtlassianClient,
    issue_type: &JiraIssueType,
    issue: &NewIssue<'_>,
) -> Result<Option<String>> {
    let project = issue.project;
    let name = &issue_type.name;
    let read;
    let screen = if let Some(screen) = issue.screen {
        &screen.meta
    } else {
        read = client
            .get_createmeta_of(project, issue_type)
            .await
            .with_context(|| {
                format!(
                    "Failed to read the create screen of {project} {name}, to check the \
                     fields it requires"
                )
            })?;
        &read
    };
    let empty: Vec<String> = screen
        .fields
        .iter()
        .filter(|(id, field)| {
            let defaulted = field.has_default && !issue.fields.contains_key(*id);
            field.required && !defaulted && !issue.fills(id)
        })
        .map(|(id, field)| format!("\"{}\" ({id})", field.name))
        .collect();
    Ok((!empty.is_empty()).then(|| {
        format!(
            "Project {project} requires of a new {name} what this create leaves empty: {}",
            empty.join(", ")
        )
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::test_support::{mount_create_screen, mount_issue_types};
    use serde_json::json;
    use wiremock::MockServer;

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap()
    }

    /// A create screen that requires every kind of field this check tells
    /// apart, and offers one more.
    fn screen() -> Value {
        let required = |name: &str| json!({"name": name, "required": true});
        json!({
            "project": required("Project"),
            "issuetype": required("Issue Type"),
            "reporter": required("Reporter"),
            "assignee": required("Assignee"),
            "summary": required("Summary"),
            "description": required("Description"),
            "labels": required("Labels"),
            "components": required("Components"),
            "customfield_1": required("Team"),
            "priority": {"name": "Priority", "required": true, "hasDefaultValue": true},
            "duedate": {"name": "Due date", "required": false}
        })
    }

    /// Checks a `task` of project `PROJ`, whose type is `Task`, with `fields`
    /// and, when `apart`, a summary, description and labels of its own.
    async fn checked(fields: Value, apart: bool) -> Result<String> {
        let server = MockServer::start().await;
        mount_create_screen(&server, "PROJ", "Task", screen()).await;
        let fields: BTreeMap<String, Value> = serde_json::from_value(fields).unwrap();
        check_create(
            &client(&server),
            &NewIssue {
                project: "PROJ",
                issue_type: "task",
                fields: &fields,
                summary: apart,
                description: apart,
                labels: apart,
                screen: None,
            },
        )
        .await
    }

    #[tokio::test]
    async fn a_required_field_left_empty_is_named() {
        let err = checked(json!({}), false).await.unwrap_err().to_string();
        assert!(
            err.starts_with(
                "Project PROJ requires of a new Task what this create leaves empty: \
                 \"Components\" (components), \"Team\" (customfield_1), \"Description\" \
                 (description), \"Labels\" (labels), \"Summary\" (summary). Give each with \
                 `--set-field NAME=VALUE`"
            ),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_field_jira_has_a_value_for_is_named_when_sent_empty() {
        let fields = json!({
            "components": [{"id": "1"}], "customfield_1": "Red", "priority": null
        });
        let err = checked(fields, true).await.unwrap_err().to_string();
        assert!(
            err.contains("leaves empty: \"Priority\" (priority)."),
            "{err}"
        );
    }

    #[tokio::test]
    async fn blank_values_leave_a_required_field_empty() {
        let document = json!({"type": "doc", "version": 1, "content": []});
        for blank in [json!(null), json!("  "), json!([]), document] {
            let fields = json!({"components": [{"id": "1"}], "customfield_1": blank});
            let err = checked(fields, true).await.unwrap_err().to_string();
            assert!(
                err.contains("leaves empty: \"Team\" (customfield_1)."),
                "{blank}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn a_create_that_fills_the_required_fields_gets_the_types_spelling() {
        let fields = json!({"components": [{"id": "1"}], "customfield_1": {"value": "Red"}});
        assert_eq!(checked(fields, true).await.unwrap(), "Task");
        // Sent as fields instead.
        let fields = json!({
            "summary": "S", "description": {"type": "doc"}, "labels": ["a"],
            "components": [{"id": "1"}], "customfield_1": 0
        });
        assert_eq!(checked(fields, false).await.unwrap(), "Task");
    }

    #[tokio::test]
    async fn an_unread_create_screen_is_an_error() {
        let server = MockServer::start().await;
        mount_issue_types(&server, "PROJ").await;
        let types = project_types(&client(&server), "PROJ").await.unwrap();
        let other = MockServer::start().await;
        let fields = BTreeMap::new();

        let err = required_left_empty(
            &client(&other),
            &types[1],
            &NewIssue {
                project: "PROJ",
                issue_type: "Task",
                fields: &fields,
                summary: true,
                description: false,
                labels: false,
                screen: None,
            },
        )
        .await
        .unwrap_err();

        assert!(
            err.to_string()
                .starts_with("Failed to read the create screen of PROJ Task"),
            "{err}"
        );
    }

    #[test]
    fn is_blank_treats_empty_and_cleared_timetracking_objects_as_blank() {
        assert!(is_blank(&json!({})));
        assert!(is_blank(
            &json!({"originalEstimate": "", "remainingEstimate": ""})
        ));
        assert!(!is_blank(
            &json!({"originalEstimate": "2h", "remainingEstimate": ""})
        ));
        assert!(!is_blank(&json!({"value": "Europe"})));
    }
}
