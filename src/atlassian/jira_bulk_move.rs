//! Resolves the explicit mappings of a bulk move ([`MoveMappings`]): status
//! mappings by name or ID, and values for the destination's required fields.
//!
//! A status mapping (`jiraiya jira move --status-map FROM=TO`, the
//! `status_map` of the `jira_move` MCP tool) names a status the issues are in
//! and one of the destination workflow's. Jira wants IDs, and status names
//! repeat across team-managed projects, so `FROM` is matched against the
//! statuses the selected issues are in ([`AtlassianClient::issue_statuses`])
//! and `TO` against the destination project's statuses for the destination
//! issue type. Once a mapping is given Jira stops inferring statuses, so every
//! status the destination lacks must be mapped; one left out is refused before
//! the request. Jira keeps an issue in a status the destination has and
//! ignores a mapping of it, so such a mapping is refused too. Subtasks that
//! move with their parent take none of them: they are mapped apart
//! (`--subtask-status-map`, `subtask_status_map`), and what else a move does to
//! them is in [`crate::atlassian::jira_move_subtasks`].
//!
//! A field mapping (`--field NAME=VALUE`, `fields`) gives a value for a field
//! the destination requires. It is resolved against the destination's create
//! screen, its value named among the field's allowed values and sent as their
//! IDs (a move refuses an option or version given by name), and sent with
//! `retain: true`: issues that have a value keep it. Jira ignores a value for
//! a field the destination does not require, so one is refused.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::custom_fields::{list_elements, rich_text_scalar_to_api_value};
use crate::atlassian::jira_bulk::{describe_keys, BulkFieldOption, MoveMappings, ProjectIssueType};
use crate::atlassian::jira_bulk_edit::pick_option;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_team::{as_sent, is_team_id, TEAM_CUSTOM_TYPE};
use crate::atlassian::jira_types::{CreateMetaField, JiraStatus, TEXTAREA_CUSTOM_TYPE};

/// The status an issue is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueStatus {
    /// The issue key.
    pub key: String,
    /// The status ID.
    pub status_id: String,
    /// The status name.
    pub status_name: String,
}

/// An issue's `status` field, as sent.
#[derive(Debug, Deserialize)]
pub(crate) struct StatusRaw {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) name: String,
}

impl AtlassianClient {
    /// Reads the status each of `keys` (keys or IDs) is in, from the issues
    /// themselves (`AtlassianClient::read_current_issues`): a JQL search
    /// misses an issue just created, and could give the status one was in
    /// before a transition (rust-works/jiraiya#656).
    ///
    /// # Errors
    ///
    /// When a request fails, or an issue comes back without a status or not
    /// at all, since a status left out would escape the mapping checks.
    pub async fn issue_statuses(&self, keys: &[String]) -> Result<Vec<IssueStatus>> {
        self.require_jira_cloud("A Jira bulk operation", ServerDcGap::CloudOnly)?;
        let read = self
            .read_current_issues(keys, &["status".to_string()])
            .await
            .context("Failed to read the issues' statuses")?;
        let mut statuses = Vec::with_capacity(read.issues.len());
        let mut unread: Vec<String> = Vec::new();
        for mut issue in read.issues {
            match issue
                .fields
                .remove("status")
                .and_then(|v| serde_json::from_value::<StatusRaw>(v).ok())
            {
                Some(status) => statuses.push(IssueStatus {
                    key: issue.key,
                    status_id: status.id,
                    status_name: status.name,
                }),
                None => unread.push(issue.key),
            }
        }
        unread.extend(read.missing);
        if !unread.is_empty() {
            bail!(
                "Cannot read the status of {}: they do not exist or you cannot see them",
                describe_keys(&unread)
            );
        }
        Ok(statuses)
    }
}

/// Splits the `FROM=TO` arguments of `flag` (`--status-map`,
/// `--subtask-status-map`) into pairs, at the first `=`.
///
/// # Errors
///
/// When an argument has no `=`, or either side is empty.
pub fn parse_status_map_args(flag: &str, args: &[String]) -> Result<Vec<(String, String)>> {
    args.iter()
        .map(|arg| {
            let (from, to) = arg
                .split_once('=')
                .with_context(|| format!("expected {flag} \"FROM=TO\", got '{arg}'"))?;
            status_pair(from, to)
        })
        .collect()
}

/// A status mapping, trimmed.
///
/// # Errors
///
/// When either side is empty.
pub fn status_pair(from: &str, to: &str) -> Result<(String, String)> {
    let (from, to) = (from.trim(), to.trim());
    if from.is_empty() || to.is_empty() {
        bail!(
            "A status mapping needs a status on both sides (FROM=TO), got \"{from}\" to \"{to}\""
        );
    }
    Ok((from.to_string(), to.to_string()))
}

/// Resolves the mappings of a move of `keys` to `project` as `issue_type`.
/// Nothing is read for a kind of mapping that is not given.
///
/// # Errors
///
/// When a request fails, or as [`plan_status_mappings`] and
/// [`plan_field_mappings`].
pub async fn resolve_move_mappings(
    client: &AtlassianClient,
    keys: &[String],
    project: &str,
    issue_type: &ProjectIssueType,
    status_map: &[(String, String)],
    fields: &[(String, serde_norway::Value)],
) -> Result<MoveMappings> {
    let mut mappings = MoveMappings::default();
    if !status_map.is_empty() {
        let workflows = client.get_project_statuses(project).await?;
        let Some(workflow) = workflows
            .into_iter()
            .find(|w| w.issue_type_id == issue_type.id)
        else {
            bail!(
                "Project {project} lists no statuses for issue type \"{}\"",
                issue_type.name
            );
        };
        let current = client.issue_statuses(keys).await?;
        mappings.statuses = plan_status_mappings(
            status_map,
            &current,
            &workflow.statuses,
            project,
            &issue_type.name,
        )?;
    }
    if !fields.is_empty() {
        let meta = client
            .get_project_create_meta(project, &issue_type.name)
            .await?;
        mappings.fields = plan_field_mappings(fields, &meta.fields)?;
    }
    Ok(mappings)
}

/// One status, as the planning functions match it.
struct StatusChoice<'a> {
    id: &'a str,
    name: &'a str,
}

/// Picks the status `wanted` names among `choices`: by ID, exact name, or
/// name in any case.
fn pick_status<'a>(wanted: &str, choices: &[StatusChoice<'a>]) -> Option<Result<&'a str>> {
    if let Some(c) = choices.iter().find(|c| c.id == wanted) {
        return Some(Ok(c.id));
    }
    let exact: Vec<_> = choices.iter().filter(|c| c.name == wanted).collect();
    let matches = if exact.is_empty() {
        choices
            .iter()
            .filter(|c| c.name.eq_ignore_ascii_case(wanted))
            .collect()
    } else {
        exact
    };
    match matches.as_slice() {
        [] => None,
        [only] => Some(Ok(only.id)),
        several => Some(Err(anyhow::anyhow!(
            "More than one status is called \"{wanted}\" ({}); give its ID",
            several.iter().map(|c| c.id).collect::<Vec<_>>().join(", ")
        ))),
    }
}

/// Lists statuses for a message: `"To Do" (id: 1), "Done" (id: 3)`.
fn list_statuses(choices: &[StatusChoice<'_>]) -> String {
    choices
        .iter()
        .map(|c| format!("\"{}\" (id: {})", c.name, c.id))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Turns `FROM=TO` pairs into `targetStatus` (destination status ID to the
/// current status IDs that go to it).
///
/// # Errors
///
/// When a `FROM` is not a status any issue is in, a `TO` is not in the
/// destination workflow, a status is mapped twice, a status the destination
/// has is mapped to another one (Jira would ignore it), or a status the
/// issues are in and the destination lacks is left unmapped.
pub fn plan_status_mappings(
    pairs: &[(String, String)],
    current: &[IssueStatus],
    target: &[JiraStatus],
    project: &str,
    issue_type: &str,
) -> Result<BTreeMap<String, Vec<String>>> {
    let mut seen = BTreeSet::new();
    let sources: Vec<StatusChoice<'_>> = current
        .iter()
        .filter(|s| seen.insert(s.status_id.as_str()))
        .map(|s| StatusChoice {
            id: &s.status_id,
            name: &s.status_name,
        })
        .collect();
    let targets: Vec<StatusChoice<'_>> = target
        .iter()
        .map(|s| StatusChoice {
            id: &s.id,
            name: &s.name,
        })
        .collect();

    let mut planned: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut mapped: BTreeSet<&str> = BTreeSet::new();
    for (from, to) in pairs {
        let from_id = pick_status(from, &sources).unwrap_or_else(|| {
            bail!(
                "None of the issues is in status \"{from}\"; they are in {}",
                list_statuses(&sources)
            )
        })?;
        let to_id = pick_status(to, &targets).unwrap_or_else(|| {
            bail!(
                "The {issue_type} workflow of project {project} has no status \"{to}\"; it has {}",
                list_statuses(&targets)
            )
        })?;
        if !mapped.insert(from_id) {
            bail!("Status \"{from}\" is mapped more than once");
        }
        // Jira keeps an issue in a status the destination workflow has and
        // ignores a mapping of it (seen live).
        if from_id != to_id && targets.iter().any(|t| t.id == from_id) {
            bail!(
                "The {issue_type} workflow of project {project} has status \"{from}\" too, so \
                 Jira keeps the issues in it and ignores a mapping to \"{to}\"; transition them \
                 after the move"
            );
        }
        planned
            .entry(to_id.to_string())
            .or_default()
            .push(from_id.to_string());
    }

    let unmapped: Vec<String> = sources
        .iter()
        .filter(|s| !mapped.contains(s.id) && !targets.iter().any(|t| t.id == s.id))
        .map(|s| {
            let keys: Vec<String> = current
                .iter()
                .filter(|c| c.status_id == s.id)
                .map(|c| c.key.clone())
                .collect();
            format!("\"{}\" (id: {}; {})", s.name, s.id, describe_keys(&keys))
        })
        .collect();
    if !unmapped.is_empty() {
        bail!(
            "Once a status is mapped, Jira needs a mapping for every status the {issue_type} \
             workflow of project {project} lacks. Map these too: {}",
            unmapped.join(", ")
        );
    }
    Ok(planned)
}

/// Whether a create screen field holds rich text (ADF).
fn is_rich_text(field: &CreateMetaField) -> bool {
    field.custom.as_deref() == Some(TEXTAREA_CUSTOM_TYPE)
        || matches!(field.field_id.as_str(), "description" | "environment")
}

/// Turns `NAME=VALUE` pairs into `targetMandatoryFields` entries, resolving
/// each name against the destination's create screen.
///
/// A rich-text field's value is JFM, sent as `type: adf`; any other value is
/// sent as `type: raw` with a list of strings (a list field's value split as
/// `--set-field` splits it, any other one string), each the ID of the allowed
/// value it names when the field lists allowed values, otherwise as written.
///
/// # Errors
///
/// When a name matches no field on the screen, or more than one; a field is
/// not required there (Jira ignores its value) or is named twice; a value is
/// empty, does not read as its field's type, or names none of its allowed
/// values.
pub fn plan_field_mappings(
    fields: &[(String, serde_norway::Value)],
    screen: &[CreateMetaField],
) -> Result<BTreeMap<String, serde_json::Value>> {
    let mut planned = BTreeMap::new();
    for (name, value) in fields {
        let field = find_screen_field(name, screen)?;
        let id = field.field_id.as_str();
        if planned.contains_key(id) {
            bail!("Field \"{}\" ({id}) is named more than once", field.name);
        }
        if !field.required {
            bail!(
                "Field \"{}\" ({id}) is not required in the destination, and a move sets only \
                 required fields (Jira ignores the value); set it after the move with a bulk edit",
                field.name
            );
        }
        if value.is_null() || value.as_str().is_some_and(|v| v.trim().is_empty()) {
            bail!("Give a value for field \"{}\" ({id})", field.name);
        }
        // Jira takes a team's ID, in lower case, and a move looks no name up.
        let mut value = Cow::Borrowed(value);
        if field.custom.as_deref() == Some(TEAM_CUSTOM_TYPE) {
            let Some(team) = value.as_str().map(str::trim).filter(|v| is_team_id(v)) else {
                bail!(
                    "Field \"{}\" ({id}) takes a team's ID in a move, not its name",
                    field.name
                );
            };
            value = Cow::Owned(serde_norway::Value::String(as_sent(team)));
        }
        let value = value.as_ref();
        let entry = if is_rich_text(field) {
            serde_json::json!({
                "retain": true,
                "type": "adf",
                "value": rich_text_scalar_to_api_value(value, &field.name, id)?,
            })
        } else {
            let values = if field.schema_type == "array" {
                list_elements(value, &field.name)?
            } else {
                list_elements(
                    &serde_norway::Value::Sequence(vec![value.clone()]),
                    &field.name,
                )?
            };
            let values = values
                .iter()
                .map(|v| allowed_value_id(field, v))
                .collect::<Result<Vec<_>>>()?;
            serde_json::json!({"retain": true, "type": "raw", "value": values})
        };
        planned.insert(id.to_string(), entry);
    }
    Ok(planned)
}

/// The ID of the value `value` names among the field's allowed values (a
/// select option, version, component, priority, ...), matched by ID, exact
/// name, or name in any case: a move takes IDs, and refuses an option or
/// version given by name (seen live). A field that lists no allowed values,
/// a cascading select, or a numeric ID the field does not list (createmeta
/// can leave out archived versions) gets `value` as written.
///
/// # Errors
///
/// When no allowed value matches, or more than one has the name.
fn allowed_value_id(field: &CreateMetaField, value: &str) -> Result<String> {
    let value = value.trim();
    if field.allowed_values.iter().any(|v| !v.children.is_empty()) {
        return Ok(value.to_string());
    }
    let options: Vec<BulkFieldOption> = field
        .allowed_values
        .iter()
        .filter_map(|v| {
            let id = v.id.clone()?;
            let name = v.value.clone().unwrap_or_else(|| id.clone());
            Some(BulkFieldOption { id, name })
        })
        .collect();
    if options.is_empty() {
        return Ok(value.to_string());
    }
    // An ID the screen leaves out (an archived version, say) goes as written,
    // for Jira to judge.
    let listed = options.iter().any(|o| o.id == value || o.name == value);
    if !listed && !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(value.to_string());
    }
    pick_option(value, &options).with_context(|| {
        format!(
            "Cannot give field \"{}\" ({}) the value \"{value}\"",
            field.name, field.field_id
        )
    })
}

/// Finds the create screen field `name` names: by ID, exact name, or name in
/// any case.
fn find_screen_field<'a>(name: &str, screen: &'a [CreateMetaField]) -> Result<&'a CreateMetaField> {
    if let Some(field) = screen.iter().find(|f| f.field_id == name) {
        return Ok(field);
    }
    let exact: Vec<_> = screen.iter().filter(|f| f.name == name).collect();
    let matches = if exact.is_empty() {
        screen
            .iter()
            .filter(|f| f.name.eq_ignore_ascii_case(name))
            .collect()
    } else {
        exact
    };
    match matches.as_slice() {
        [only] => Ok(only),
        [] => bail!(
            "The destination's create screen has no field \"{name}\". Its fields: {}",
            screen
                .iter()
                .map(|f| format!(
                    "\"{}\" ({}{})",
                    f.name,
                    f.field_id,
                    if f.required { ", required" } else { "" }
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        several => bail!(
            "More than one field is called \"{name}\" ({}); name it by ID",
            several
                .iter()
                .map(|f| f.field_id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_types::CreateMetaAllowedValue;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "u@t.com", "tok").unwrap()
    }

    fn current() -> Vec<IssueStatus> {
        [
            ("P-1", "1", "Review"),
            ("P-2", "1", "Review"),
            ("P-3", "2", "Blocked"),
            ("P-4", "4", "Done"),
        ]
        .iter()
        .map(|(key, id, name)| IssueStatus {
            key: (*key).to_string(),
            status_id: (*id).to_string(),
            status_name: (*name).to_string(),
        })
        .collect()
    }

    fn target() -> Vec<JiraStatus> {
        [("3", "In Progress"), ("4", "Done")]
            .iter()
            .map(|(id, name)| JiraStatus {
                id: (*id).to_string(),
                name: (*name).to_string(),
                category: None,
            })
            .collect()
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(f, t)| ((*f).to_string(), (*t).to_string()))
            .collect()
    }

    fn plan(list: &[(&str, &str)]) -> Result<BTreeMap<String, Vec<String>>> {
        plan_status_mappings(&pairs(list), &current(), &target(), "DEST", "Story")
    }

    #[test]
    fn statuses_resolve_by_id_or_name_and_group_by_target() {
        let planned = plan(&[("review", "in progress"), ("2", "3")]).unwrap();
        assert_eq!(
            planned,
            BTreeMap::from([("3".to_string(), vec!["1".to_string(), "2".to_string()])])
        );
        // A status the destination has needs no mapping, but may map to
        // itself.
        let planned = plan(&[("Review", "4"), ("Blocked", "4"), ("Done", "done")]).unwrap();
        assert_eq!(planned["4"], ["1", "2", "4"]);
    }

    #[test]
    fn a_status_the_destination_has_cannot_go_elsewhere() {
        let e = plan(&[("Review", "4"), ("Blocked", "4"), ("Done", "In Progress")])
            .unwrap_err()
            .to_string();
        assert_eq!(
            e,
            "The Story workflow of project DEST has status \"Done\" too, so Jira keeps the \
             issues in it and ignores a mapping to \"In Progress\"; transition them after the move"
        );
    }

    #[test]
    fn status_mappings_are_checked() {
        let e = plan(&[("Open", "3")]).unwrap_err().to_string();
        assert!(
            e.contains("None of the issues is in status \"Open\"; they are in \"Review\" (id: 1)"),
            "{e}"
        );
        let e = plan(&[("Review", "Closed")]).unwrap_err().to_string();
        assert!(
            e.contains("The Story workflow of project DEST has no status \"Closed\"; it has \"In Progress\" (id: 3), \"Done\" (id: 4)"),
            "{e}"
        );
        let e = plan(&[("Review", "3"), ("1", "4"), ("Blocked", "3")])
            .unwrap_err()
            .to_string();
        assert!(e.contains("Status \"1\" is mapped more than once"), "{e}");
        let e = plan(&[("Review", "3")]).unwrap_err().to_string();
        assert!(
            e.ends_with("Map these too: \"Blocked\" (id: 2; P-3)"),
            "{e}"
        );
        let mut twins = target();
        twins.push(JiraStatus {
            id: "5".to_string(),
            name: "done".to_string(),
            category: None,
        });
        twins.push(JiraStatus {
            id: "6".to_string(),
            name: "DONE".to_string(),
            category: None,
        });
        let e = plan_status_mappings(
            &pairs(&[("Review", "Done ")]),
            &current(),
            &twins,
            "DEST",
            "Story",
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("has no status \"Done \""), "{e}");
        let e = plan_status_mappings(
            &pairs(&[("Review", "dOnE"), ("Blocked", "3")]),
            &current(),
            &twins,
            "DEST",
            "Story",
        )
        .unwrap_err()
        .to_string();
        assert!(
            e.contains("More than one status is called \"dOnE\" (4, 5, 6); give its ID"),
            "{e}"
        );
        // An exact name wins over the same name in another case.
        let planned = plan_status_mappings(
            &pairs(&[("Review", "done"), ("Blocked", "3")]),
            &current(),
            &twins,
            "DEST",
            "Story",
        )
        .unwrap();
        assert_eq!(planned["5"], ["1"]);
    }

    #[test]
    fn status_map_arguments_split_on_the_first_equals() {
        let parsed = parse_status_map_args(
            "--status-map",
            &[" In Review = Done ".to_string(), "a=b=c".to_string()],
        )
        .unwrap();
        assert_eq!(parsed, pairs(&[("In Review", "Done"), ("a", "b=c")]));
        for bad in ["Review", "=Done", "Review= "] {
            let e = parse_status_map_args("--status-map", &[bad.to_string()]).unwrap_err();
            assert!(e.to_string().contains("FROM=TO"), "{bad}: {e}");
        }
        assert_eq!(
            status_pair(" a ", "b").unwrap(),
            ("a".to_string(), "b".to_string())
        );
    }

    fn screen_field(id: &str, name: &str, kind: &str, custom: Option<&str>) -> CreateMetaField {
        CreateMetaField {
            field_id: id.to_string(),
            name: name.to_string(),
            required: id != "description",
            schema_type: kind.to_string(),
            items: None,
            custom: custom.map(str::to_string),
            allowed_values: vec![],
            default_value: None,
        }
    }

    fn screen() -> Vec<CreateMetaField> {
        vec![
            screen_field("fixVersions", "Fix versions", "array", None),
            screen_field("description", "Description", "string", None),
            screen_field(
                "customfield_1",
                "Notes",
                "string",
                Some(TEXTAREA_CUSTOM_TYPE),
            ),
            screen_field(
                "customfield_2",
                "Team",
                "option",
                Some("com.atlassian.jira.plugin.system.customfieldtypes:select"),
            ),
        ]
    }

    fn text(name: &str, value: &str) -> (String, serde_norway::Value) {
        (
            name.to_string(),
            serde_norway::Value::String(value.to_string()),
        )
    }

    #[test]
    fn fields_resolve_and_take_the_value_shape_of_their_type() {
        let planned = plan_field_mappings(
            &[
                text("fix versions", "10009, [x"),
                text("customfield_1", "Some *notes*"),
                text("Team", "Red, Blue"),
            ],
            &screen(),
        )
        .unwrap();
        assert_eq!(
            planned["fixVersions"],
            serde_json::json!({"retain": true, "type": "raw", "value": ["10009", "[x"]})
        );
        assert_eq!(planned["customfield_1"]["type"], "adf");
        assert_eq!(planned["customfield_1"]["value"]["type"], "doc");
        assert_eq!(
            planned["customfield_2"],
            serde_json::json!({"retain": true, "type": "raw", "value": ["Red, Blue"]})
        );
    }

    fn with_allowed(
        mut field: CreateMetaField,
        values: &[(Option<&str>, Option<&str>)],
    ) -> CreateMetaField {
        field.allowed_values = values
            .iter()
            .map(|(id, value)| CreateMetaAllowedValue {
                id: id.map(str::to_string),
                value: value.map(str::to_string),
                children: vec![],
            })
            .collect();
        field
    }

    #[test]
    fn an_unquoted_decimal_is_never_taken_for_an_allowed_value() {
        // Issue #575.
        let screen = vec![with_allowed(
            screen_field("fixVersions", "Fix versions", "array", None),
            &[(Some("21"), Some("2.1")), (Some("210"), Some("2.10"))],
        )];
        let e = plan_field_mappings(&[text("Fix versions", "[2.10]")], &screen).unwrap_err();
        assert!(
            format!("{e:#}")
                .contains("the number 2.1 for field 'Fix versions' must be written in quotes"),
            "{e:#}"
        );
        for value in ["2.10", "['2.10']"] {
            let planned = plan_field_mappings(&[text("Fix versions", value)], &screen).unwrap();
            assert_eq!(
                planned["fixVersions"]["value"],
                serde_json::json!(["210"]),
                "{value}"
            );
        }
    }

    #[test]
    fn values_name_allowed_values_and_are_sent_as_their_ids() {
        let screen = vec![
            with_allowed(
                screen_field("fixVersions", "Fix versions", "array", None),
                &[(Some("10004"), Some("1.0")), (Some("10005"), Some("2.0"))],
            ),
            with_allowed(
                screen_field(
                    "customfield_2",
                    "Team",
                    "option",
                    Some("com.atlassian.jira.plugin.system.customfieldtypes:select"),
                ),
                &[(Some("10100"), Some("Red")), (Some("10101"), Some("Blue"))],
            ),
            // A value with no name is matched by its ID; one with no ID is
            // not offered.
            with_allowed(
                screen_field("customfield_5", "Size", "option", None),
                &[(Some("7"), None), (None, Some("Huge"))],
            ),
            // With no ID to send, a value goes as written.
            with_allowed(
                screen_field("customfield_6", "Mood", "option", None),
                &[(None, Some("Calm"))],
            ),
        ];
        let planned = plan_field_mappings(
            &[
                text("Fix versions", "2.0, 10004, 99999"),
                text("Team", "blue"),
                text("Size", "7"),
                text("Mood", "anything"),
            ],
            &screen,
        )
        .unwrap();
        assert_eq!(
            planned["fixVersions"]["value"],
            serde_json::json!(["10005", "10004", "99999"])
        );
        assert_eq!(
            planned["customfield_2"]["value"],
            serde_json::json!(["10101"])
        );
        assert_eq!(planned["customfield_5"]["value"], serde_json::json!(["7"]));
        assert_eq!(
            planned["customfield_6"]["value"],
            serde_json::json!(["anything"])
        );

        let e = plan_field_mappings(&[text("Team", "Purple")], &screen).unwrap_err();
        assert_eq!(
            format!("{e:#}"),
            "Cannot give field \"Team\" (customfield_2) the value \"Purple\": \"Purple\" is not \
             one of its options: \"Red\" (id: 10100), \"Blue\" (id: 10101)"
        );
        let e = plan_field_mappings(&[text("Size", "Huge")], &screen).unwrap_err();
        assert!(
            format!("{e:#}").contains("not one of its options: \"7\" (id: 7)"),
            "{e:#}"
        );
    }

    #[test]
    fn a_cascading_select_value_goes_as_written() {
        let mut field = screen_field(
            "customfield_7",
            "Region",
            "option-with-child",
            Some("com.atlassian.jira.plugin.system.customfieldtypes:cascadingselect"),
        );
        field.allowed_values = vec![CreateMetaAllowedValue {
            id: Some("20000".to_string()),
            value: Some("APAC".to_string()),
            children: vec![CreateMetaAllowedValue {
                id: Some("20001".to_string()),
                value: Some("AU".to_string()),
                children: vec![],
            }],
        }];
        let planned = plan_field_mappings(&[text("Region", "APAC")], &[field]).unwrap();
        assert_eq!(
            planned["customfield_7"]["value"],
            serde_json::json!(["APAC"])
        );
    }

    #[test]
    fn a_field_the_destination_does_not_require_is_refused() {
        let e = plan_field_mappings(&[text("Description", "x")], &screen()).unwrap_err();
        assert_eq!(
            e.to_string(),
            "Field \"Description\" (description) is not required in the destination, and a move \
             sets only required fields (Jira ignores the value); set it after the move with a bulk \
             edit"
        );
    }

    #[test]
    fn field_mappings_are_checked() {
        let e = plan_field_mappings(&[text("Sprint", "1")], &screen()).unwrap_err();
        assert!(
            e.to_string().contains(
                "has no field \"Sprint\". Its fields: \"Fix versions\" (fixVersions, required), \
                 \"Description\" (description),"
            ),
            "{e}"
        );
        let e = plan_field_mappings(&[text("Team", "a"), text("customfield_2", "b")], &screen())
            .unwrap_err();
        assert!(e.to_string().contains("is named more than once"), "{e}");
        let e = plan_field_mappings(
            &[("Team".to_string(), serde_norway::Value::Null)],
            &screen(),
        )
        .unwrap_err();
        assert!(
            e.to_string().contains("Give a value for field \"Team\""),
            "{e}"
        );
        let e = plan_field_mappings(&[text("Team", "  ")], &screen()).unwrap_err();
        assert!(e.to_string().contains("Give a value for field"), "{e}");
        let mut twins = screen();
        twins.push(screen_field("customfield_3", "team", "string", None));
        twins.push(screen_field("customfield_4", "TEAM", "string", None));
        let planned = plan_field_mappings(&[text("team", "x")], &twins).unwrap();
        assert!(planned.contains_key("customfield_3"));
        let e = plan_field_mappings(&[text("tEaM", "x")], &twins).unwrap_err();
        assert!(
            e.to_string()
                .contains("More than one field is called \"tEaM\" (customfield_2, customfield_3, customfield_4)"),
            "{e}"
        );
    }

    /// An issue `issue/bulkfetch` or an issue read answers, in status
    /// `Review`.
    fn in_review(id: u32, key: &str) -> serde_json::Value {
        serde_json::json!({"id": id.to_string(), "key": key,
            "fields": {"status": {"id": "1", "name": "Review"}}})
    }

    /// A search of the index, which lags behind writes, must never be sent
    /// (rust-works/jiraiya#656).
    async fn refuse_searches(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn issue_statuses_read_the_issues_100_keys_a_request() {
        let server = MockServer::start().await;
        refuse_searches(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_json(serde_json::json!({
                "issueIdsOrKeys": ["10101"], "fields": ["status"],
            })))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"issues": [in_review(10_101, "P-101")]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let first: Vec<_> = (1..=100)
            .map(|n| in_review(10_000 + n, &format!("P-{n}")))
            .collect();
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"issues": first})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        // Keys in another case, and the 101st issue named by ID.
        let mut keys: Vec<String> = (1..=100).map(|n| format!("p-{n}")).collect();
        keys.push("10101".to_string());
        let statuses = client.issue_statuses(&keys).await.unwrap();
        assert_eq!(statuses.len(), 101);
        assert_eq!(statuses[100].key, "P-101");
    }

    #[tokio::test]
    async fn issue_statuses_read_a_key_the_bulk_read_leaves_out_on_its_own() {
        let server = MockServer::start().await;
        refuse_searches(&server).await;
        // OLD-1 moved to P-1, and comes back under that key; so does the
        // issue also asked for by its new key.
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"issues": [in_review(1, "P-1"), in_review(2, "P-2")]}),
            ))
            .mount(&server)
            .await;
        for (asked, id, key) in [("OLD-1", 1, "P-1"), ("OLD-3", 3, "P-3")] {
            Mock::given(method("GET"))
                .and(path(format!("/rest/api/3/issue/{asked}")))
                .and(query_param("fields", "status"))
                .respond_with(ResponseTemplate::new(200).set_body_json(in_review(id, key)))
                .expect(1)
                .mount(&server)
                .await;
        }
        let client = mock_client(&server.uri());
        let keys = ["OLD-1", "P-2", "OLD-3"].map(String::from);
        let statuses = client.issue_statuses(&keys).await.unwrap();
        let read: Vec<&str> = statuses.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(read, ["P-1", "P-2", "P-3"]);
    }

    #[tokio::test]
    async fn issue_statuses_refuse_issues_they_cannot_read() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issues": [in_review(1, "P-1"), {"id": "2", "key": "P-2", "fields": {}}],
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/P-3"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let keys = ["P-1", "P-2", "P-3"].map(String::from);
        let e = client.issue_statuses(&keys).await.unwrap_err();
        assert_eq!(
            e.to_string(),
            "Cannot read the status of P-2, P-3: they do not exist or you cannot see them"
        );
    }

    #[tokio::test]
    async fn issue_statuses_report_a_failed_read() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"issues": []})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/P-9"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errorMessages": ["Something else"],
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let e = client
            .issue_statuses(&["P-9".to_string()])
            .await
            .unwrap_err();
        let e = format!("{e:#}");
        assert!(e.contains("Failed to read issue P-9"), "{e}");
        assert!(e.contains("Something else"), "{e}");
    }

    fn story() -> ProjectIssueType {
        ProjectIssueType {
            id: "10115".to_string(),
            name: "Story".to_string(),
            subtask: false,
            hierarchy_level: None,
        }
    }

    #[tokio::test]
    async fn no_mappings_read_nothing() {
        let client = mock_client("http://127.0.0.1:1");
        let mappings = resolve_move_mappings(&client, &[], "DEST", &story(), &[], &[])
            .await
            .unwrap();
        assert_eq!(mappings, MoveMappings::default());
    }

    #[tokio::test]
    async fn a_type_without_a_workflow_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/DEST/statuses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "1", "name": "Bug", "subtask": false, "statuses": []},
            ])))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let e = resolve_move_mappings(
            &client,
            &["P-1".to_string()],
            "DEST",
            &story(),
            &pairs(&[("a", "b")]),
            &[],
        )
        .await
        .unwrap_err();
        assert!(
            e.to_string()
                .contains("Project DEST lists no statuses for issue type \"Story\""),
            "{e}"
        );
    }

    #[test]
    fn a_move_takes_a_teams_id_and_not_its_name() {
        // Issue rust-works/jiraiya#516.
        let team = [screen_field(
            "customfield_10500",
            "Team",
            "team",
            Some(TEAM_CUSTOM_TYPE),
        )];
        let id = "00000000-0000-4000-8000-00000000000a";
        let upper = id.to_uppercase();
        let planned = plan_field_mappings(&[text("Team", &upper)], &team).unwrap();
        assert_eq!(
            planned["customfield_10500"],
            serde_json::json!({"retain": true, "type": "raw", "value": [id]})
        );
        let e = plan_field_mappings(&[text("Team", "Platform")], &team).unwrap_err();
        assert!(e.to_string().contains("a team's ID in a move"), "{e}");
    }
}
