//! Builds a bulk edit's `editedFieldsInput` from field names and text values.
//!
//! So `jiraiya jira bulk edit --set-field Labels=a,b` (and the `set_fields`,
//! `add_fields` and `remove_fields` of the `jira_bulk_edit` MCP tool) need no
//! hand-written request.
//!
//! The fields come from `GET /rest/api/3/bulk/issues/fields`
//! ([`AtlassianClient::bulk_editable_fields`](crate::atlassian::client::AtlassianClient::bulk_editable_fields)),
//! which names each field's type: a system field's ID (`labels`, `priority`,
//! `duedate`, ...) or a custom field's plugin key. The type decides which
//! `editedFieldsInput` bucket the value goes in and how its text is read, with
//! the readers `--set-field` uses elsewhere
//! ([`crate::atlassian::custom_fields`]): a list field takes `a,b` or
//! `[a, b]`, a number field a number, a rich-text field JFM. Values Jira knows
//! by ID (priorities, issue types, select options, components, versions) are
//! matched against the options the field lists, by name or ID.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Context, Result};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::custom_fields::{
    account_id_of, list_elements, number_as_text, number_from_text, parse_set_field,
    rich_text_scalar_to_api_value, user_list_elements,
};
use crate::atlassian::jira_bulk::{BulkEditableField, BulkFieldOption};
use crate::atlassian::jira_team::TEAM_CUSTOM_TYPE;
use crate::atlassian::request_url::path_segment;

/// What a [`FieldEdit`] does to its field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldEditOp {
    /// Sets the field; replaces every value of a multi-value field. An empty
    /// value clears the field.
    Set,
    /// Adds values to a multi-value field (labels, components, versions).
    Add,
    /// Removes values from a multi-value field.
    Remove,
}

impl FieldEditOp {
    /// How the operation is named in messages.
    const fn verb(self) -> &'static str {
        match self {
            Self::Set => "set",
            Self::Add => "add to",
            Self::Remove => "remove from",
        }
    }
}

/// One field to change, by name or ID, with its value as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldEdit {
    /// The field's name (any case) or ID.
    pub name: String,
    /// The value: text, or null for an empty value.
    pub value: serde_norway::Value,
    /// What to do with it.
    pub op: FieldEditOp,
}

/// Parses `NAME=VALUE` arguments (`--set-field`, `--add-field`,
/// `--remove-field`) into edits, in that order.
///
/// # Errors
///
/// When an argument has no `=` or no name.
pub fn parse_field_edits(
    set: &[String],
    add: &[String],
    remove: &[String],
) -> Result<Vec<FieldEdit>> {
    let mut edits = Vec::new();
    for (args, op) in [
        (set, FieldEditOp::Set),
        (add, FieldEditOp::Add),
        (remove, FieldEditOp::Remove),
    ] {
        for arg in args {
            let (name, value) = parse_set_field(arg)?;
            edits.push(FieldEdit { name, value, op });
        }
    }
    Ok(edits)
}

/// Turns name-to-text maps (the MCP tool's `set_fields`, `add_fields` and
/// `remove_fields`) into edits. An empty text is an empty value, as on the
/// command line.
#[must_use]
pub fn field_edits_from_maps<'a>(
    maps: impl IntoIterator<Item = (FieldEditOp, &'a BTreeMap<String, String>)>,
) -> Vec<FieldEdit> {
    maps.into_iter()
        .flat_map(|(op, map)| {
            map.iter().map(move |(name, text)| FieldEdit {
                name: name.trim().to_string(),
                value: if text.is_empty() {
                    serde_norway::Value::Null
                } else {
                    serde_norway::Value::String(text.clone())
                },
                op,
            })
        })
        .collect()
}

/// Reads the fields `keys` can be bulk edited in and builds the
/// `editedFieldsInput` and `selectedActions` for `edits` against them (see
/// [`build_field_edits`]).
///
/// # Errors
///
/// When the request fails, or as [`build_field_edits`].
pub async fn resolve_field_edits(
    client: &AtlassianClient,
    keys: &[String],
    edits: &[FieldEdit],
) -> Result<(serde_json::Value, Vec<String>)> {
    let mut fields = client.bulk_editable_fields(keys, None).await?;
    add_project_options(client, keys, edits, &mut fields).await?;
    build_field_edits(edits, &fields)
}

/// The project list that holds a field's values, for the fields whose
/// values `GET /rest/api/3/bulk/issues/fields` does not list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectValues {
    Components,
    Versions,
}

impl ProjectValues {
    /// The list a field of `field_type` takes its values from, if any.
    fn of(field_type: &str) -> Option<Self> {
        match Shape::of(field_type)? {
            Shape::Multi(Multi::Components) => Some(Self::Components),
            Shape::Multi(Multi::Versions) | Shape::Single(Kind::Version) => Some(Self::Versions),
            _ => None,
        }
    }
}

/// Lists the project's components or versions as `options` on the fields
/// `edits` name by value, so they can be named.
///
/// Jira lists no options for components and versions (seen live), and bulk
/// edits them only on issues of one project (it marks the fields unavailable
/// otherwise, which [`find_field`] refuses), so the project of the first
/// issue is read, and its list, whenever such a field is given values. Names
/// made of digits are matched as names too, after IDs. A field Jira already
/// lists options for, or one being cleared, reads nothing.
///
/// # Errors
///
/// When a request fails, the project has none of what a field is given, or as
/// [`refuse_archived`].
async fn add_project_options(
    client: &AtlassianClient,
    keys: &[String],
    edits: &[FieldEdit],
    fields: &mut [BulkEditableField],
) -> Result<()> {
    let mut wanted: Vec<(String, ProjectValues)> = Vec::new();
    for edit in edits {
        // A name that matches no field is reported by `build_field_edits`.
        let Ok(field) = find_field(&edit.name, fields) else {
            continue;
        };
        let Some(list) = ProjectValues::of(&field.field_type) else {
            continue;
        };
        let values = match &edit.value {
            serde_norway::Value::Null => Vec::new(),
            value => list_elements(value, &field.name).unwrap_or_default(),
        };
        if field.options.is_empty() && !values.is_empty() {
            wanted.push((field.id.clone(), list));
        }
    }
    let Some(first) = keys.first().filter(|_| !wanted.is_empty()) else {
        return Ok(());
    };
    let project = issue_project(client, first).await?;
    let needs = |kind| wanted.iter().any(|(_, list)| *list == kind);
    let components: Vec<BulkFieldOption> = if needs(ProjectValues::Components) {
        client
            .get_project_components(&project)
            .await?
            .into_iter()
            .map(|c| BulkFieldOption {
                id: c.id,
                name: c.name,
            })
            .collect()
    } else {
        Vec::new()
    };
    let listed = if needs(ProjectValues::Versions) {
        client
            .get_project_versions(&project, None, None)
            .await?
            .versions
    } else {
        Vec::new()
    };
    let archived: BTreeSet<String> = listed
        .iter()
        .filter(|v| v.archived)
        .map(|v| v.id.clone())
        .collect();
    let versions: Vec<BulkFieldOption> = listed
        .into_iter()
        .map(|v| BulkFieldOption {
            id: v.id,
            name: v.name,
        })
        .collect();
    for (id, list) in &wanted {
        let (options, noun) = match list {
            ProjectValues::Components => (&components, "component"),
            ProjectValues::Versions => (&versions, "version"),
        };
        for field in fields.iter_mut().filter(|f| &f.id == id) {
            // Left without options, a number would be sent as an ID.
            if options.is_empty() {
                bail!(
                    "Cannot change field \"{}\" ({id}) in a bulk edit: project {project} has no \
                     {noun}s",
                    field.name
                );
            }
            field.options.clone_from(options);
        }
    }
    refuse_archived(edits, fields, &archived)
}

/// Refuses an `archived` version given for Fix versions or Affects versions.
/// Jira refuses the whole edit that sets or adds one (`Cannot assign issue to
/// versions ... as they have been archived`). One that removes it is refused
/// the same way when the issues do not hold it; of an issue that holds it, a
/// company-managed project completes the task and keeps the version (both seen
/// live).
///
/// # Errors
///
/// When an edit of either field names such a version.
fn refuse_archived(
    edits: &[FieldEdit],
    fields: &[BulkEditableField],
    archived: &BTreeSet<String>,
) -> Result<()> {
    for edit in edits {
        let Ok(field) = find_field(&edit.name, fields) else {
            continue;
        };
        if !matches!(field.field_type.as_str(), "fixVersions" | "versions") {
            continue;
        }
        // A value that names no version is reported by `build_field_edits`.
        let values = list_elements(&edit.value, &field.name).unwrap_or_default();
        let found = values
            .iter()
            .filter_map(|value| resolve_option(field, value).ok())
            .find(|id| archived.contains(id));
        if let Some(id) = found {
            bail!(
                "Cannot {} field \"{}\" ({}) in a bulk edit: the version with the ID {id} is \
                 archived, and Jira neither adds nor removes an archived version there. `jira \
                 version unarchive {id}` (MCP: `jira_version_unarchive`) restores it",
                edit.op.verb(),
                field.name,
                field.id
            );
        }
    }
    Ok(())
}

/// The key of the project `key` (an issue key or ID) is in.
///
/// # Errors
///
/// When the request fails or the issue names no project.
pub(crate) async fn issue_project(client: &AtlassianClient, key: &str) -> Result<String> {
    #[derive(serde::Deserialize)]
    struct IssueRaw {
        fields: FieldsRaw,
    }
    #[derive(serde::Deserialize)]
    struct FieldsRaw {
        project: ProjectRaw,
    }
    #[derive(serde::Deserialize)]
    struct ProjectRaw {
        key: String,
    }
    let url = client.jira_api_url(&format!(
        "issue/{}?fields=project",
        path_segment("issue key", key)?
    ));
    let response = client.get_json(&url).await?;
    let issue: IssueRaw = AtlassianClient::parse_json(
        AtlassianClient::ensure_success(response).await?,
        "Failed to parse JIRA issue response",
    )
    .await?;
    Ok(issue.fields.project.key)
}

/// How a field's value is sent, by the field's type: as a multi-value
/// field, which takes an operation, or as a single value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Multi(Multi),
    Single(Kind),
}

/// The fields that take `ADD`, `REMOVE`, `REPLACE` and `REMOVE_ALL`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Multi {
    Labels,
    Components,
    Versions,
}

/// The other fields a value can be given for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Version,
    Priority,
    IssueType,
    Status,
    SingleSelect,
    MultiSelect,
    Date,
    DateTime,
    Number,
    Text,
    Url,
    RichText,
    User,
    Users,
    Group,
    Groups,
    OriginalEstimate,
    TimeTracking,
    Color,
}

impl Shape {
    /// The shape of a field type as `GET /rest/api/3/bulk/issues/fields`
    /// names it, or `None` for a type a value cannot be given for.
    fn of(field_type: &str) -> Option<Self> {
        const CUSTOM: &str = "com.atlassian.jira.plugin.system.customfieldtypes:";
        let kind = match field_type {
            "labels" => Self::Multi(Multi::Labels),
            "components" => Self::Multi(Multi::Components),
            "versions" | "fixVersions" => Self::Multi(Multi::Versions),
            "priority" => Self::Single(Kind::Priority),
            "issuetype" => Self::Single(Kind::IssueType),
            "status" => Self::Single(Kind::Status),
            "duedate" => Self::Single(Kind::Date),
            "summary" => Self::Single(Kind::Text),
            "description" | "environment" => Self::Single(Kind::RichText),
            "assignee" | "reporter" => Self::Single(Kind::User),
            "timeoriginalestimate" => Self::Single(Kind::OriginalEstimate),
            "timetracking" => Self::Single(Kind::TimeTracking),
            "com.pyxis.greenhopper.jira:jsw-story-points" => Self::Single(Kind::Number),
            "com.pyxis.greenhopper.jira:jsw-issue-color" => Self::Single(Kind::Color),
            other => match other.strip_prefix(CUSTOM)? {
                "labels" => Self::Multi(Multi::Labels),
                "multiversion" => Self::Multi(Multi::Versions),
                "version" => Self::Single(Kind::Version),
                "select" | "radiobuttons" => Self::Single(Kind::SingleSelect),
                "multiselect" | "multicheckboxes" => Self::Single(Kind::MultiSelect),
                "datepicker" => Self::Single(Kind::Date),
                "datetime" => Self::Single(Kind::DateTime),
                "float" => Self::Single(Kind::Number),
                "textfield" => Self::Single(Kind::Text),
                "url" => Self::Single(Kind::Url),
                "textarea" => Self::Single(Kind::RichText),
                "userpicker" => Self::Single(Kind::User),
                "multiuserpicker" => Self::Single(Kind::Users),
                "grouppicker" => Self::Single(Kind::Group),
                "multigrouppicker" => Self::Single(Kind::Groups),
                _ => return None,
            },
        };
        Some(kind)
    }
}

/// Where an edit goes in `editedFieldsInput`.
enum Slot {
    /// An entry appended to a list bucket (`labelsFields`, ...).
    List(&'static str, serde_json::Value),
    /// A bucket holding one object (`priority`, `multiselectComponents`, ...).
    Single(&'static str, serde_json::Value),
}

/// Builds `editedFieldsInput` and `selectedActions` for `edits`, resolving
/// each name against `fields` (what `GET /rest/api/3/bulk/issues/fields`
/// lists for the selected issues).
///
/// # Errors
///
/// When there are no edits; a name matches no field, or more than one; a
/// field is named twice, cannot be bulk edited on these issues, or is of a
/// type no value can be given for; a value does not read as the field's type
/// or names no option the field offers; an add or remove names a field that
/// is not multi-value; or an empty value is given for a field that cannot be
/// cleared.
pub fn build_field_edits(
    edits: &[FieldEdit],
    fields: &[BulkEditableField],
) -> Result<(serde_json::Value, Vec<String>)> {
    if edits.is_empty() {
        bail!("Name at least one field to change");
    }
    let mut input = serde_json::Map::new();
    let mut lists: BTreeMap<&str, Vec<serde_json::Value>> = BTreeMap::new();
    let mut actions: Vec<String> = Vec::new();
    for edit in edits {
        let field = find_field(&edit.name, fields)?;
        if actions.contains(&field.id) {
            bail!(
                "Field \"{}\" ({}) is named more than once; change each field once",
                field.name,
                field.id
            );
        }
        let slot = edit_slot(edit, field).with_context(|| {
            format!(
                "Cannot {} field \"{}\" ({}) in a bulk edit",
                edit.op.verb(),
                field.name,
                field.id
            )
        })?;
        match slot {
            Slot::List(bucket, entry) => lists.entry(bucket).or_default().push(entry),
            Slot::Single(bucket, value) => {
                input.insert(bucket.to_string(), value);
            }
        }
        actions.push(field.id.clone());
    }
    for (bucket, entries) in lists {
        input.insert(bucket.to_string(), serde_json::Value::Array(entries));
    }
    Ok((serde_json::Value::Object(input), actions))
}

/// Finds the field `name` names: by exact ID, then exact name, then name in
/// any case.
fn find_field<'a>(name: &str, fields: &'a [BulkEditableField]) -> Result<&'a BulkEditableField> {
    let field = if let Some(field) = fields.iter().find(|f| f.id == name) {
        field
    } else {
        let exact: Vec<_> = fields.iter().filter(|f| f.name == name).collect();
        let matches = if exact.is_empty() {
            fields
                .iter()
                .filter(|f| f.name.eq_ignore_ascii_case(name))
                .collect()
        } else {
            exact
        };
        match matches.as_slice() {
            [only] => *only,
            [] => bail!(
                "No field called \"{name}\" can be bulk edited on these issues. The fields: {}",
                if fields.is_empty() {
                    "none".to_string()
                } else {
                    fields
                        .iter()
                        .map(|f| format!("\"{}\" ({})", f.name, f.id))
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            ),
            several => bail!(
                "More than one field is called \"{name}\" ({}); name it by ID",
                several
                    .iter()
                    .map(|f| f.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    };
    if let Some(why) = &field.unavailable {
        bail!(
            "Field \"{}\" ({}) cannot be bulk edited on these issues: {why}",
            field.name,
            field.id
        );
    }
    Ok(field)
}

/// The bucket and entry for one edit.
fn edit_slot(edit: &FieldEdit, field: &BulkEditableField) -> Result<Slot> {
    if field.field_type == TEAM_CUSTOM_TYPE {
        bail!(
            "Jira's bulk edit takes no Team field (`editedFieldsInput` has no entry for one); set \
             it issue by issue with `jira write --set-field` (MCP: `jira_edit`)"
        );
    }
    let Some(shape) = Shape::of(&field.field_type) else {
        bail!(
            "its type ({}) cannot be given a value here; write the edit as Jira's \
             `editedFieldsInput` instead (`--edits` on the command line, `edits` in the MCP tool)",
            field.field_type
        );
    };
    let id = field.id.as_str();
    let text = match &edit.value {
        serde_norway::Value::Null => None,
        value => Some(value),
    };
    let kind = match shape {
        Shape::Multi(multi) => return multi_value_slot(multi, edit.op, text, field),
        Shape::Single(kind) => kind,
    };
    if edit.op != FieldEditOp::Set {
        bail!("only labels, components and versions take values added or removed; set it instead");
    }
    let Some(value) = text else {
        return clear_slot(kind, id);
    };
    let as_text = || scalar_text(value, &field.name);
    let slot = match kind {
        Kind::Priority => Slot::Single(
            "priority",
            serde_json::json!({"priorityId": resolve_option(field, &as_text()?)?}),
        ),
        Kind::IssueType => Slot::Single(
            "issueType",
            serde_json::json!({"issueTypeId": resolve_option(field, &as_text()?)?}),
        ),
        Kind::Status => Slot::Single(
            "status",
            serde_json::json!({"statusId": resolve_option(field, &as_text()?)?}),
        ),
        Kind::Version => Slot::List(
            "singleVersionPickerFields",
            serde_json::json!({"fieldId": id, "version": {"versionId": resolve_option(field, &as_text()?)?}}),
        ),
        Kind::SingleSelect => Slot::List(
            "singleSelectFields",
            serde_json::json!({"fieldId": id, "option": {"optionId": numeric_id(&resolve_option(field, &as_text()?)?)?}}),
        ),
        Kind::MultiSelect => {
            let options = list_elements(value, &field.name)?
                .iter()
                .map(|v| {
                    Ok(serde_json::json!({"optionId": numeric_id(&resolve_option(field, v)?)?}))
                })
                .collect::<Result<Vec<_>>>()?;
            Slot::List(
                "multipleSelectFields",
                serde_json::json!({"fieldId": id, "options": options}),
            )
        }
        Kind::Date => Slot::List(
            "datePickerFields",
            serde_json::json!({"fieldId": id, "date": {"formattedDate": as_text()?}}),
        ),
        Kind::DateTime => Slot::List(
            "dateTimePickerFields",
            serde_json::json!({"fieldId": id, "dateTime": {"formattedDateTime": as_text()?}}),
        ),
        Kind::Number => {
            // A number field takes the number itself, a decimal too.
            let text = match value {
                serde_norway::Value::Number(number) => number.to_string(),
                _ => as_text()?,
            };
            let Some(number) = number_from_text(&text) else {
                bail!("it takes a number, not \"{text}\"");
            };
            Slot::List(
                "clearableNumberFields",
                serde_json::json!({"fieldId": id, "value": number}),
            )
        }
        Kind::Text => Slot::List(
            "singleLineTextFields",
            serde_json::json!({"fieldId": id, "text": as_text()?}),
        ),
        Kind::Url => Slot::List(
            "urlFields",
            serde_json::json!({"fieldId": id, "url": as_text()?}),
        ),
        Kind::RichText => Slot::List(
            "richTextFields",
            serde_json::json!({
                "fieldId": id,
                "richText": {"adfValue": rich_text_scalar_to_api_value(value, &field.name, id)?},
            }),
        ),
        // A user is given by account ID, as `jira write` takes it: never
        // looked up by name, and checked before anything is sent.
        Kind::User => Slot::List(
            "singleSelectClearableUserPickerFields",
            serde_json::json!({"fieldId": id, "user": {"accountId": account_id_of(value, &field.name)?}}),
        ),
        Kind::Users => {
            let users = user_list_elements(value)
                .iter()
                .map(|user| Ok(serde_json::json!({"accountId": account_id_of(user, &field.name)?})))
                .collect::<Result<Vec<_>>>()?;
            Slot::List(
                "multipleSelectClearableUserPickerFields",
                serde_json::json!({"fieldId": id, "users": users}),
            )
        }
        Kind::Group => Slot::List(
            "singleGroupPickerFields",
            serde_json::json!({"fieldId": id, "group": {"groupName": as_text()?}}),
        ),
        Kind::Groups => {
            let groups: Vec<_> = list_elements(value, &field.name)?
                .into_iter()
                .map(|group| serde_json::json!({"groupName": group}))
                .collect();
            Slot::List(
                "multipleGroupPickerFields",
                serde_json::json!({"fieldId": id, "groups": groups}),
            )
        }
        Kind::OriginalEstimate => Slot::Single(
            "originalEstimateField",
            serde_json::json!({"originalEstimateField": as_text()?}),
        ),
        Kind::TimeTracking => Slot::Single(
            "timeTrackingField",
            serde_json::json!({"timeRemaining": as_text()?}),
        ),
        Kind::Color => Slot::List(
            "colorFields",
            serde_json::json!({"fieldId": id, "color": {"name": as_text()?}}),
        ),
    };
    Ok(slot)
}

/// The entry for a labels, components or versions field. Setting replaces
/// the values; an empty set removes them all.
fn multi_value_slot(
    kind: Multi,
    op: FieldEditOp,
    value: Option<&serde_norway::Value>,
    field: &BulkEditableField,
) -> Result<Slot> {
    let values = match value {
        Some(v) => list_elements(v, &field.name)?,
        None => Vec::new(),
    };
    // Setting no values (an empty value, or `[]`) removes them all.
    let option = match (op, values.is_empty()) {
        (FieldEditOp::Set, true) => "REMOVE_ALL",
        (FieldEditOp::Set, false) => "REPLACE",
        (FieldEditOp::Add, false) => "ADD",
        (FieldEditOp::Remove, false) => "REMOVE",
        (FieldEditOp::Add | FieldEditOp::Remove, true) => bail!("name the values"),
    };
    let id = field.id.as_str();
    let slot = match kind {
        Multi::Labels => Slot::List(
            "labelsFields",
            serde_json::json!({
                "fieldId": id,
                "bulkEditMultiSelectFieldOption": option,
                "labels": values.iter().map(|name| serde_json::json!({"name": name})).collect::<Vec<_>>(),
            }),
        ),
        Multi::Components => {
            let components = values
                .iter()
                .map(|v| {
                    Ok(serde_json::json!({"componentId": numeric_id(&resolve_option(field, v)?)?}))
                })
                .collect::<Result<Vec<_>>>()?;
            Slot::Single(
                "multiselectComponents",
                serde_json::json!({
                    "fieldId": id,
                    "bulkEditMultiSelectFieldOption": option,
                    "components": components,
                }),
            )
        }
        Multi::Versions => {
            let versions = values
                .iter()
                .map(|v| Ok(serde_json::json!({"versionId": resolve_option(field, v)?})))
                .collect::<Result<Vec<_>>>()?;
            Slot::List(
                "multipleVersionPickerFields",
                serde_json::json!({
                    "fieldId": id,
                    "bulkEditMultiSelectFieldOption": option,
                    "versions": versions,
                }),
            )
        }
    };
    Ok(slot)
}

/// The entry that clears a field: the value left out, for the number and
/// user fields whose value the API makes optional; an empty date (Jira
/// answers a date left out with HTTP 500); no options for a multi-select. The
/// reporter cannot be cleared.
fn clear_slot(kind: Kind, id: &str) -> Result<Slot> {
    let slot = match kind {
        Kind::User if id == "reporter" => bail!("the reporter cannot be cleared; give a value"),
        Kind::MultiSelect => Slot::List(
            "multipleSelectFields",
            serde_json::json!({"fieldId": id, "options": []}),
        ),
        Kind::Number => Slot::List("clearableNumberFields", serde_json::json!({"fieldId": id})),
        Kind::Date => Slot::List(
            "datePickerFields",
            serde_json::json!({"fieldId": id, "date": {"formattedDate": ""}}),
        ),
        Kind::User => Slot::List(
            "singleSelectClearableUserPickerFields",
            serde_json::json!({"fieldId": id}),
        ),
        Kind::Users => Slot::List(
            "multipleSelectClearableUserPickerFields",
            serde_json::json!({"fieldId": id}),
        ),
        _ => bail!("it cannot be cleared; give a value"),
    };
    Ok(slot)
}

/// A value as one piece of text, for the field named `field`. A decimal is
/// refused; see [`number_as_text`].
fn scalar_text(value: &serde_norway::Value, field: &str) -> Result<String> {
    match value {
        serde_norway::Value::String(s) => Ok(s.trim().to_string()),
        serde_norway::Value::Number(n) => number_as_text(n, field),
        serde_norway::Value::Bool(b) => Ok(b.to_string()),
        _ => bail!("it takes a single value"),
    }
}

/// The ID of the option `value` names: an option's ID, its exact name, or
/// its name in any case ([`pick_option`]). A number is taken as an ID when
/// the field lists no options.
fn resolve_option(field: &BulkEditableField, value: &str) -> Result<String> {
    let value = value.trim();
    if field.options.is_empty() {
        if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
            return Ok(value.to_string());
        }
        bail!("Jira lists no options for it, so name \"{value}\" by its numeric ID");
    }
    pick_option(value, &field.options)
}

/// The ID of the option among `options` that `value` names: by ID, exact
/// name, or name in any case.
///
/// # Errors
///
/// When no option matches, or more than one has the name.
pub(crate) fn pick_option(value: &str, options: &[BulkFieldOption]) -> Result<String> {
    if let Some(option) = options.iter().find(|o| o.id == value) {
        return Ok(option.id.clone());
    }
    pick_option_by_name(value, options)
}

/// The ID of the option among `options` that is called `value`: by exact name,
/// or name in any case. `value` is never taken for an ID.
///
/// # Errors
///
/// When no option has the name, or more than one does.
pub(crate) fn pick_option_by_name(value: &str, options: &[BulkFieldOption]) -> Result<String> {
    let exact: Vec<_> = options.iter().filter(|o| o.name == value).collect();
    let matches = if exact.is_empty() {
        options
            .iter()
            .filter(|o| o.name.eq_ignore_ascii_case(value))
            .collect()
    } else {
        exact
    };
    match matches.as_slice() {
        [only] => Ok(only.id.clone()),
        [] => bail!(
            "\"{value}\" is not one of its options: {}",
            options
                .iter()
                .map(|o| format!("\"{}\" (id: {})", o.name, o.id))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        several => bail!(
            "more than one of its options is called \"{value}\" ({}); give the ID",
            several
                .iter()
                .map(|o| o.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// An option or component ID, which the API takes as a number.
fn numeric_id(id: &str) -> Result<serde_json::Value> {
    id.parse::<i64>()
        .map(serde_json::Value::from)
        .with_context(|| format!("option ID \"{id}\" is not a number"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const CUSTOM: &str = "com.atlassian.jira.plugin.system.customfieldtypes:";

    fn field(id: &str, name: &str, field_type: &str) -> BulkEditableField {
        BulkEditableField {
            id: id.to_string(),
            name: name.to_string(),
            field_type: field_type.to_string(),
            required: false,
            multi_select_options: vec![],
            unavailable: None,
            options: vec![],
        }
    }

    fn with_options(mut f: BulkEditableField, options: &[(&str, &str)]) -> BulkEditableField {
        f.options = options
            .iter()
            .map(|(id, name)| BulkFieldOption {
                id: (*id).to_string(),
                name: (*name).to_string(),
            })
            .collect();
        f
    }

    fn custom(id: &str, name: &str, kind: &str) -> BulkEditableField {
        field(id, name, &format!("{CUSTOM}{kind}"))
    }

    /// Every field type the builder knows, as a bulk fields listing.
    fn catalogue() -> Vec<BulkEditableField> {
        vec![
            field("labels", "Labels", "labels"),
            custom("customfield_1", "Tags", "labels"),
            with_options(
                field("components", "Components", "components"),
                &[("10", "Backend"), ("11", "Frontend")],
            ),
            field("fixVersions", "Fix versions", "fixVersions"),
            with_options(
                field("versions", "Affects versions", "versions"),
                &[("20", "1.0")],
            ),
            with_options(
                custom("customfield_2", "Target", "version"),
                &[("21", "2.0")],
            ),
            with_options(
                field("priority", "Priority", "priority"),
                &[("1", "Highest"), ("2", "High")],
            ),
            with_options(
                field("issuetype", "Issue Type", "issuetype"),
                &[("10114", "Task")],
            ),
            with_options(field("status", "Status", "status"), &[("3", "Done")]),
            with_options(
                custom("customfield_3", "Team size", "select"),
                &[("100", "Small"), ("101", "Large")],
            ),
            with_options(
                custom("customfield_4", "Flagged", "multicheckboxes"),
                &[("10000", "Impediment"), ("10001", "Blocked")],
            ),
            field("duedate", "Due date", "duedate"),
            custom("customfield_5", "Start date", "datepicker"),
            custom("customfield_6", "Deadline", "datetime"),
            field(
                "customfield_7",
                "Story point estimate",
                "com.pyxis.greenhopper.jira:jsw-story-points",
            ),
            custom("customfield_8", "Code name", "textfield"),
            custom("customfield_9", "Docs", "url"),
            field("environment", "Environment", "environment"),
            custom("customfield_10", "Notes", "textarea"),
            field("assignee", "Assignee", "assignee"),
            custom("customfield_11", "Reviewers", "multiuserpicker"),
            custom("customfield_12", "Owning group", "grouppicker"),
            custom("customfield_13", "Groups", "multigrouppicker"),
            field(
                "timeoriginalestimate",
                "Original estimate",
                "timeoriginalestimate",
            ),
            field("timetracking", "Time tracking", "timetracking"),
            field(
                "customfield_14",
                "Issue color",
                "com.pyxis.greenhopper.jira:jsw-issue-color",
            ),
            field(
                "customfield_15",
                "Rank",
                "com.pyxis.greenhopper.jira:gh-lexo-rank",
            ),
            custom("customfield_16", "Region", "cascadingselect"),
        ]
    }

    fn set(name: &str, value: &str) -> FieldEdit {
        FieldEdit {
            name: name.to_string(),
            value: if value.is_empty() {
                serde_norway::Value::Null
            } else {
                serde_norway::Value::String(value.to_string())
            },
            op: FieldEditOp::Set,
        }
    }

    fn op(name: &str, value: &str, op: FieldEditOp) -> FieldEdit {
        FieldEdit {
            op,
            ..set(name, value)
        }
    }

    fn build(edits: &[FieldEdit]) -> Result<(serde_json::Value, Vec<String>)> {
        build_field_edits(edits, &catalogue())
    }

    fn err(edits: &[FieldEdit]) -> String {
        format!("{:#}", build(edits).unwrap_err())
    }

    #[test]
    fn labels_set_add_remove_and_clear() {
        let (input, actions) = build(&[set("Labels", "a, b")]).unwrap();
        assert_eq!(
            input,
            serde_json::json!({"labelsFields": [{
                "fieldId": "labels", "bulkEditMultiSelectFieldOption": "REPLACE",
                "labels": [{"name": "a"}, {"name": "b"}],
            }]})
        );
        assert_eq!(actions, ["labels"]);

        let (input, actions) = build(&[
            op("labels", "[x]", FieldEditOp::Add),
            op("tags", "y,z", FieldEditOp::Remove),
        ])
        .unwrap();
        assert_eq!(
            input,
            serde_json::json!({"labelsFields": [
                {"fieldId": "labels", "bulkEditMultiSelectFieldOption": "ADD",
                 "labels": [{"name": "x"}]},
                {"fieldId": "customfield_1", "bulkEditMultiSelectFieldOption": "REMOVE",
                 "labels": [{"name": "y"}, {"name": "z"}]},
            ]})
        );
        assert_eq!(actions, ["labels", "customfield_1"]);

        let (input, _) = build(&[set("Labels", "")]).unwrap();
        assert_eq!(
            input,
            serde_json::json!({"labelsFields": [{
                "fieldId": "labels", "bulkEditMultiSelectFieldOption": "REMOVE_ALL", "labels": [],
            }]})
        );
    }

    #[test]
    fn multi_value_edits_need_values() {
        assert!(err(&[op("Labels", "", FieldEditOp::Add)]).contains("name the values"));
        assert!(err(&[op("Labels", " , ", FieldEditOp::Add)]).contains("name the values"));
        // An empty list clears, as an empty value does.
        let (input, _) = build(&[set("Labels", "[]")]).unwrap();
        assert_eq!(
            input["labelsFields"][0]["bulkEditMultiSelectFieldOption"],
            "REMOVE_ALL"
        );
        assert!(err(&[op("Labels", "", FieldEditOp::Remove)])
            .starts_with("Cannot remove from field \"Labels\" (labels) in a bulk edit"));
        let mapping = FieldEdit {
            name: "Labels".to_string(),
            value: serde_norway::from_str("{a: b}").unwrap(),
            op: FieldEditOp::Set,
        };
        assert!(err(&[mapping]).contains("comma-separated"));
    }

    #[test]
    fn an_unquoted_decimal_is_never_taken_for_a_version() {
        // Issue #575.
        let offered: &[(&str, &str)] = &[("21", "2.1"), ("210", "2.10")];
        let fields = vec![
            with_options(field("fixVersions", "Fix versions", "fixVersions"), offered),
            with_options(custom("customfield_2", "Target", "version"), offered),
            custom("customfield_8", "Code name", "textfield"),
            custom("customfield_17", "Points", "float"),
        ];
        let build =
            |edit: FieldEdit| build_field_edits(&[edit], &fields).map_err(|err| format!("{err:#}"));
        let number = |name: &str, yaml: &str| FieldEdit {
            name: name.to_string(),
            value: serde_norway::from_str(yaml).unwrap(),
            op: FieldEditOp::Set,
        };
        for (edit, name) in [
            // Text written as a list holds a number; a value built in code may.
            (set("Fix versions", "[2.10]"), "Fix versions"),
            (number("Target", "2.10"), "Target"),
            (number("Code name", "2.10"), "Code name"),
        ] {
            let err = build(edit).unwrap_err();
            assert!(
                err.contains(&format!(
                    "the number 2.1 for field '{name}' must be written in quotes"
                )),
                "{err}"
            );
        }
        for value in ["2.10", "['2.10']"] {
            let (input, _) = build(set("Fix versions", value)).unwrap();
            assert_eq!(
                input["multipleVersionPickerFields"][0]["versions"],
                serde_json::json!([{"versionId": "210"}]),
                "{value}"
            );
        }
        let (input, _) = build(set("Target", "2.10")).unwrap();
        assert_eq!(
            input["singleVersionPickerFields"][0]["version"],
            serde_json::json!({"versionId": "210"})
        );
        // A number field takes a decimal either way.
        for edit in [number("Points", "2.5"), set("Points", "2.5")] {
            let (input, _) = build(edit).unwrap();
            assert_eq!(input["clearableNumberFields"][0]["value"], 2.5);
        }
    }

    #[test]
    fn components_and_versions_resolve_names_to_ids() {
        let (input, actions) = build(&[
            op("Components", "backend, 11", FieldEditOp::Add),
            set("Fix versions", "30, 31"),
            op("Affects versions", "1.0", FieldEditOp::Remove),
            set("Target", "2.0"),
        ])
        .unwrap();
        assert_eq!(
            input,
            serde_json::json!({
                "multiselectComponents": {
                    "fieldId": "components", "bulkEditMultiSelectFieldOption": "ADD",
                    "components": [{"componentId": 10}, {"componentId": 11}],
                },
                "multipleVersionPickerFields": [
                    {"fieldId": "fixVersions", "bulkEditMultiSelectFieldOption": "REPLACE",
                     "versions": [{"versionId": "30"}, {"versionId": "31"}]},
                    {"fieldId": "versions", "bulkEditMultiSelectFieldOption": "REMOVE",
                     "versions": [{"versionId": "20"}]},
                ],
                "singleVersionPickerFields": [
                    {"fieldId": "customfield_2", "version": {"versionId": "21"}},
                ],
            })
        );
        assert_eq!(
            actions,
            ["components", "fixVersions", "versions", "customfield_2"]
        );
        assert!(err(&[set("Fix versions", "next")]).contains("by its numeric ID"));
        assert!(err(&[set("Components", "Mobile")]).contains(
            "\"Mobile\" is not one of its options: \"Backend\" (id: 10), \"Frontend\" (id: 11)"
        ));
    }

    #[test]
    fn priority_issue_type_and_status_resolve_by_name_or_id() {
        let (input, actions) = build(&[
            set("priority", "high"),
            set("Issue Type", "10114"),
            set("Status", "Done"),
        ])
        .unwrap();
        assert_eq!(
            input,
            serde_json::json!({
                "priority": {"priorityId": "2"},
                "issueType": {"issueTypeId": "10114"},
                "status": {"statusId": "3"},
            })
        );
        assert_eq!(actions, ["priority", "issuetype", "status"]);
        assert!(err(&[set("Priority", "Urgent")]).contains("not one of its options"));
        assert!(err(&[set("Priority", "")]).contains("cannot be cleared"));
    }

    #[test]
    fn options_with_duplicate_names_need_an_id() {
        let fields = [with_options(
            custom("customfield_3", "Size", "select"),
            &[("1", "S"), ("2", "s")],
        )];
        // An exact name wins over a case-insensitive one.
        let (input, _) = build_field_edits(&[set("Size", "s")], &fields).unwrap();
        assert_eq!(input["singleSelectFields"][0]["option"]["optionId"], 2);
        let fields = [with_options(
            custom("customfield_3", "Size", "select"),
            &[("1", "S"), ("2", "S")],
        )];
        let e = build_field_edits(&[set("Size", "s")], &fields).unwrap_err();
        assert!(format!("{e:#}").contains("more than one of its options is called \"s\" (1, 2)"));
    }

    #[test]
    fn select_fields_send_numeric_option_ids() {
        let (input, _) = build(&[
            set("Team size", "Large"),
            set("Flagged", "Impediment, blocked"),
        ])
        .unwrap();
        assert_eq!(
            input,
            serde_json::json!({
                "singleSelectFields": [{"fieldId": "customfield_3", "option": {"optionId": 101}}],
                "multipleSelectFields": [{"fieldId": "customfield_4",
                    "options": [{"optionId": 10000}, {"optionId": 10001}]}],
            })
        );
        let fields = [with_options(
            custom("customfield_3", "Size", "select"),
            &[("abc", "S")],
        )];
        let e = build_field_edits(&[set("Size", "S")], &fields).unwrap_err();
        assert!(format!("{e:#}").contains("option ID \"abc\" is not a number"));
        assert!(err(&[set("Flagged", "Nope")]).contains("not one of its options"));
    }

    #[test]
    fn dates_numbers_text_and_urls() {
        let (input, _) = build(&[
            set("Due date", "2026-12-31"),
            set("Start date", "2026-12-01"),
            set("Deadline", "2026-12-01T10:00:00.000+0000"),
            set("Story point estimate", "2.5"),
            set("Code name", "Fix: the bug"),
            set("Docs", "https://example.com/docs"),
        ])
        .unwrap();
        assert_eq!(
            input,
            serde_json::json!({
                "datePickerFields": [
                    {"fieldId": "duedate", "date": {"formattedDate": "2026-12-31"}},
                    {"fieldId": "customfield_5", "date": {"formattedDate": "2026-12-01"}},
                ],
                "dateTimePickerFields": [{"fieldId": "customfield_6",
                    "dateTime": {"formattedDateTime": "2026-12-01T10:00:00.000+0000"}}],
                "clearableNumberFields": [{"fieldId": "customfield_7", "value": 2.5}],
                "singleLineTextFields": [{"fieldId": "customfield_8", "text": "Fix: the bug"}],
                "urlFields": [{"fieldId": "customfield_9", "url": "https://example.com/docs"}],
            })
        );
        assert!(
            err(&[set("Story point estimate", "many")]).contains("it takes a number, not \"many\"")
        );
    }

    #[test]
    fn rich_text_takes_jfm_or_raw_adf() {
        let (input, actions) = build(&[
            set("Environment", "# Heading"),
            set("Notes", "{type: doc, version: 1, content: []}"),
        ])
        .unwrap();
        assert_eq!(
            input["richTextFields"][0]["richText"]["adfValue"]["content"][0]["type"],
            "heading"
        );
        assert_eq!(
            input["richTextFields"][1],
            serde_json::json!({"fieldId": "customfield_10",
                "richText": {"adfValue": {"type": "doc", "version": 1, "content": []}}})
        );
        assert_eq!(actions, ["environment", "customfield_10"]);
        assert!(err(&[set("Environment", "")]).contains("cannot be cleared"));
    }

    #[test]
    fn users_groups_estimates_and_colours() {
        let (input, _) = build(&[
            set("Assignee", "000000000000000000abc123"),
            set(
                "Reviewers",
                "0000000000000000000000a1, 0000000000000000000000b2",
            ),
            set("Owning group", "devs"),
            set("Groups", "[devs, ops]"),
            set("Original estimate", "2h"),
            set("Time tracking", "1h 30m"),
            set("Issue color", "purple"),
        ])
        .unwrap();
        assert_eq!(
            input,
            serde_json::json!({
                "singleSelectClearableUserPickerFields": [
                    {"fieldId": "assignee", "user": {"accountId": "000000000000000000abc123"}}],
                "multipleSelectClearableUserPickerFields": [{"fieldId": "customfield_11",
                    "users": [{"accountId": "0000000000000000000000a1"}, {"accountId": "0000000000000000000000b2"}]}],
                "singleGroupPickerFields": [
                    {"fieldId": "customfield_12", "group": {"groupName": "devs"}}],
                "multipleGroupPickerFields": [{"fieldId": "customfield_13",
                    "groups": [{"groupName": "devs"}, {"groupName": "ops"}]}],
                "originalEstimateField": {"originalEstimateField": "2h"},
                "timeTrackingField": {"timeRemaining": "1h 30m"},
                "colorFields": [{"fieldId": "customfield_14", "color": {"name": "purple"}}],
            })
        );
    }

    #[test]
    fn clearing_leaves_out_an_optional_value() {
        let (input, _) = build(&[
            set("Story point estimate", ""),
            set("Due date", ""),
            set("Assignee", ""),
            set("Reviewers", ""),
            set("Flagged", ""),
        ])
        .unwrap();
        assert_eq!(
            input,
            serde_json::json!({
                "clearableNumberFields": [{"fieldId": "customfield_7"}],
                "datePickerFields": [{"fieldId": "duedate", "date": {"formattedDate": ""}}],
                "singleSelectClearableUserPickerFields": [{"fieldId": "assignee"}],
                "multipleSelectClearableUserPickerFields": [{"fieldId": "customfield_11"}],
                "multipleSelectFields": [{"fieldId": "customfield_4", "options": []}],
            })
        );
        assert!(err(&[set("Code name", "")]).contains("cannot be cleared"));
        let fields = [field("reporter", "Reporter", "reporter")];
        let e = build_field_edits(&[set("Reporter", "")], &fields).unwrap_err();
        assert!(
            format!("{e:#}").contains("the reporter cannot be cleared"),
            "{e:#}"
        );
    }

    #[test]
    fn users_are_given_by_account_id_and_checked() {
        const ALICE: &str = "123456:00000000-0000-0000-0000-00000000000a";
        const BOB: &str = "0123456789abcdef01234567";
        // As `jira read` writes a user, and as Jira's own key.
        let (input, _) = build(&[
            set(
                "Assignee",
                &format!("{{name: Alice, account_id: '{ALICE}'}}"),
            ),
            set("Reviewers", &format!("[{{accountId: {BOB}}}, {ALICE}]")),
        ])
        .unwrap();
        assert_eq!(
            input["singleSelectClearableUserPickerFields"],
            serde_json::json!([{"fieldId": "assignee", "user": {"accountId": ALICE}}])
        );
        assert_eq!(
            input["multipleSelectClearableUserPickerFields"],
            serde_json::json!([{"fieldId": "customfield_11",
                "users": [{"accountId": BOB}, {"accountId": ALICE}]}])
        );
        // A display name, or text no account ID has, is refused with the field
        // named (issue #384).
        for (name, value, given) in [
            ("Assignee", "Alice Smith", "Alice Smith"),
            ("Assignee", "-1", "-1"),
            ("Reviewers", "R2-D2", "R2-D2"),
            ("Reviewers", &format!("{ALICE}, carol2"), "carol2"),
        ] {
            let err = err(&[set(name, value)]);
            let id = if name == "Assignee" {
                "assignee"
            } else {
                "customfield_11"
            };
            assert!(
                err.starts_with(&format!(
                    "Cannot set field \"{name}\" ({id}) in a bulk edit: user field '{name}': \
                     {given:?} is not an account ID: "
                )),
                "{err}"
            );
        }
        assert!(err(&[set("Assignee", "{name: Alice}")]).contains("the user has no `account_id`"));
    }

    #[test]
    fn add_and_remove_need_a_multi_value_field() {
        let e = err(&[op("Priority", "High", FieldEditOp::Add)]);
        assert!(
            e.starts_with("Cannot add to field \"Priority\" (priority) in a bulk edit"),
            "{e}"
        );
        assert!(e.contains("only labels, components and versions"), "{e}");
    }

    #[test]
    fn unsupported_unavailable_unknown_and_repeated_fields_are_refused() {
        let e = err(&[set("Rank", "x")]);
        assert!(
            e.contains(
                "its type (com.pyxis.greenhopper.jira:gh-lexo-rank) cannot be given a value"
            ),
            "{e}"
        );
        assert!(err(&[set("Region", "x")]).contains("`editedFieldsInput`"));

        let mut dev = field("customfield_20", "Development", "x");
        dev.unavailable = Some("NOTE: no bulk".to_string());
        let e = build_field_edits(&[set("Development", "x")], &[dev]).unwrap_err();
        assert!(e
            .to_string()
            .contains("cannot be bulk edited on these issues: NOTE: no bulk"));

        let e = err(&[set("Nope", "x")]);
        assert!(e.starts_with("No field called \"Nope\""), "{e}");
        assert!(e.contains("\"Labels\" (labels)"), "{e}");
        let e = build_field_edits(&[set("Nope", "x")], &[]).unwrap_err();
        assert!(e.to_string().ends_with("The fields: none"));

        let e = err(&[set("Labels", "a"), op("labels", "b", FieldEditOp::Add)]);
        assert!(e.contains("is named more than once"), "{e}");

        assert!(build(&[]).unwrap_err().to_string().contains("at least one"));
    }

    #[test]
    fn names_match_exactly_before_any_case() {
        let fields = [
            custom("customfield_1", "Team", "textfield"),
            custom("customfield_2", "team", "textfield"),
            custom("customfield_3", "Area", "textfield"),
            custom("customfield_4", "AREA", "textfield"),
        ];
        let (_, actions) = build_field_edits(&[set("team", "x")], &fields).unwrap();
        assert_eq!(actions, ["customfield_2"]);
        let e = build_field_edits(&[set("area", "x")], &fields).unwrap_err();
        assert!(e
            .to_string()
            .contains("More than one field is called \"area\" (customfield_3, customfield_4)"));
    }

    #[test]
    fn a_mapping_value_is_not_a_single_value() {
        let edit = FieldEdit {
            name: "Code name".to_string(),
            value: serde_norway::from_str("{a: b}").unwrap(),
            op: FieldEditOp::Set,
        };
        assert!(err(&[edit]).contains("it takes a single value"));
        let edit = FieldEdit {
            name: "Code name".to_string(),
            value: serde_norway::Value::Bool(true),
            op: FieldEditOp::Set,
        };
        assert_eq!(
            build(&[edit]).unwrap().0["singleLineTextFields"][0]["text"],
            "true"
        );
        let edit = FieldEdit {
            name: "Code name".to_string(),
            value: serde_norway::from_str("7").unwrap(),
            op: FieldEditOp::Set,
        };
        assert_eq!(
            build(&[edit]).unwrap().0["singleLineTextFields"][0]["text"],
            "7"
        );
    }

    #[test]
    fn parses_arguments_and_maps_into_edits() {
        let edits = parse_field_edits(
            &["Labels=a,b".to_string(), "Due date=".to_string()],
            &["Tags=x".to_string()],
            &["Components=y".to_string()],
        )
        .unwrap();
        assert_eq!(
            edits,
            [
                set("Labels", "a,b"),
                set("Due date", ""),
                op("Tags", "x", FieldEditOp::Add),
                op("Components", "y", FieldEditOp::Remove),
            ]
        );
        assert!(parse_field_edits(&["nope".to_string()], &[], &[]).is_err());

        let set_map = BTreeMap::from([
            (" Labels ".to_string(), "a".to_string()),
            ("Due date".to_string(), String::new()),
        ]);
        let add_map = BTreeMap::from([("Tags".to_string(), "x".to_string())]);
        let edits =
            field_edits_from_maps([(FieldEditOp::Set, &set_map), (FieldEditOp::Add, &add_map)]);
        assert_eq!(
            edits,
            [
                set("Labels", "a"),
                set("Due date", ""),
                op("Tags", "x", FieldEditOp::Add),
            ]
        );
    }

    /// Mounts `GET /rest/api/3/bulk/issues/fields` listing components, two
    /// version fields and labels without options, as Jira does, and a select
    /// field with its options.
    async fn mount_bulk_fields(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/bulk/issues/fields"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": [
                    {"id": "components", "name": "Components", "type": "components"},
                    {"id": "fixVersions", "name": "Fix versions", "type": "fixVersions"},
                    {"id": "customfield_2", "name": "Target", "type": format!("{CUSTOM}version")},
                    {"id": "labels", "name": "Labels", "type": "labels"},
                    {"id": "customfield_3", "name": "Team", "type": format!("{CUSTOM}select"),
                     "fieldOptions": [{"optionId": 30, "value": "Red"}]},
                ],
            })))
            .mount(server)
            .await;
    }

    /// Mounts the issue's project and the project's components and
    /// versions, each expected `reads` times.
    async fn mount_project_lists(server: &MockServer, reads: u64) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/P-1"))
            .and(query_param("fields", "project"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id": "1", "key": "P-1", "fields": {"project": {"key": "P"}}}),
            ))
            .expect(reads)
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/P/components"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "10", "name": "API"},
                {"id": "11", "name": "UI"},
            ])))
            .expect(reads)
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/P/versions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "20", "name": "1.0", "released": true, "archived": false},
                {"id": "21", "name": "2.0", "released": false, "archived": false},
            ])))
            .expect(reads)
            .mount(server)
            .await;
    }

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
    }

    fn issues() -> Vec<String> {
        vec!["P-1".to_string(), "P-2".to_string()]
    }

    #[tokio::test]
    async fn components_and_versions_are_named_from_the_project() {
        let server = MockServer::start().await;
        mount_bulk_fields(&server).await;
        // Read once each, although two version fields are named.
        mount_project_lists(&server, 1).await;
        let (input, actions) = resolve_field_edits(
            &client(&server),
            &issues(),
            &[
                set("Components", "api, 11"),
                op("Fix versions", "2.0", FieldEditOp::Add),
                set("Target", "1.0"),
                set("Team", "red"),
            ],
        )
        .await
        .unwrap();
        assert_eq!(
            input,
            serde_json::json!({
                "multiselectComponents": {
                    "fieldId": "components",
                    "bulkEditMultiSelectFieldOption": "REPLACE",
                    "components": [{"componentId": 10}, {"componentId": 11}],
                },
                "multipleVersionPickerFields": [{
                    "fieldId": "fixVersions",
                    "bulkEditMultiSelectFieldOption": "ADD",
                    "versions": [{"versionId": "21"}],
                }],
                "singleVersionPickerFields": [
                    {"fieldId": "customfield_2", "version": {"versionId": "20"}},
                ],
                "singleSelectFields": [
                    {"fieldId": "customfield_3", "option": {"optionId": 30}},
                ],
            })
        );
        assert_eq!(
            actions,
            [
                "components",
                "fixVersions",
                "customfield_2",
                "customfield_3"
            ]
        );

        // A name the project lacks is refused with the project's list; with
        // no version field named, the versions are not read.
        let server = MockServer::start().await;
        mount_bulk_fields(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/P-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"key": "P-1", "fields": {"project": {"key": "P"}}}),
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/P/components"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "10", "name": "API"},
                {"id": "11", "name": "UI"},
            ])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/P/versions"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let e = resolve_field_edits(&client(&server), &issues(), &[set("Components", "Docs")])
            .await
            .unwrap_err();
        assert!(
            format!("{e:#}")
                .contains("\"Docs\" is not one of its options: \"API\" (id: 10), \"UI\" (id: 11)"),
            "{e:#}"
        );
    }

    #[tokio::test]
    async fn clears_and_other_fields_read_no_project() {
        let server = MockServer::start().await;
        mount_bulk_fields(&server).await;
        mount_project_lists(&server, 0).await;
        let (input, _) = resolve_field_edits(
            &client(&server),
            &issues(),
            &[
                set("Components", "[]"),
                set("Fix versions", ""),
                set("Labels", "x"),
            ],
        )
        .await
        .unwrap();
        assert_eq!(
            input["multiselectComponents"]["bulkEditMultiSelectFieldOption"],
            "REMOVE_ALL"
        );
        assert_eq!(
            input["multipleVersionPickerFields"][0]["bulkEditMultiSelectFieldOption"],
            "REMOVE_ALL"
        );
        // A field name that matches nothing is left to the builder's error.
        let e = resolve_field_edits(&client(&server), &issues(), &[set("Nope", "x")])
            .await
            .unwrap_err();
        assert!(e.to_string().contains("No field called \"Nope\""), "{e}");
    }

    #[tokio::test]
    async fn ids_are_checked_and_digit_names_are_names() {
        let server = MockServer::start().await;
        mount_bulk_fields(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/P-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"key": "P-1", "fields": {"project": {"key": "P"}}}),
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/P/versions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "10031", "name": "42"},
                {"id": "10032", "name": "43"},
            ])))
            .mount(&server)
            .await;
        // A version called "42" is found by name; its ID works too.
        let (input, _) = resolve_field_edits(
            &client(&server),
            &issues(),
            &[set("Fix versions", "42, 10032")],
        )
        .await
        .unwrap();
        assert_eq!(
            input["multipleVersionPickerFields"][0]["versions"],
            serde_json::json!([{"versionId": "10031"}, {"versionId": "10032"}])
        );
        // An ID the project lacks is refused before the request.
        let e = resolve_field_edits(&client(&server), &issues(), &[set("Target", "7")])
            .await
            .unwrap_err();
        assert!(
            format!("{e:#}").contains("\"7\" is not one of its options"),
            "{e:#}"
        );
    }

    #[tokio::test]
    async fn a_failed_project_read_is_an_error() {
        let server = MockServer::start().await;
        mount_bulk_fields(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/P-1"))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_json(serde_json::json!({"errorMessages": ["Issue does not exist"]})),
            )
            .mount(&server)
            .await;
        let e = resolve_field_edits(&client(&server), &issues(), &[set("Target", "1.0")])
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("Issue does not exist"), "{e:#}");
    }

    #[test]
    fn project_values_cover_components_and_versions() {
        assert_eq!(
            ProjectValues::of("components"),
            Some(ProjectValues::Components)
        );
        for versions in ["versions", "fixVersions", &format!("{CUSTOM}multiversion")] {
            assert_eq!(ProjectValues::of(versions), Some(ProjectValues::Versions));
        }
        assert_eq!(
            ProjectValues::of(&format!("{CUSTOM}version")),
            Some(ProjectValues::Versions)
        );
        assert_eq!(ProjectValues::of("labels"), None);
        assert_eq!(ProjectValues::of("rank"), None);
    }

    #[test]
    fn every_known_type_has_a_kind() {
        for f in catalogue() {
            let known = Shape::of(&f.field_type).is_some();
            let unsupported = matches!(f.name.as_str(), "Rank" | "Region");
            assert_eq!(known, !unsupported, "{}", f.field_type);
        }
        assert_eq!(Shape::of("summary"), Some(Shape::Single(Kind::Text)));
        assert_eq!(
            Shape::of("description"),
            Some(Shape::Single(Kind::RichText))
        );
        assert_eq!(Shape::of("reporter"), Some(Shape::Single(Kind::User)));
        assert_eq!(
            Shape::of(&format!("{CUSTOM}radiobuttons")),
            Some(Shape::Single(Kind::SingleSelect))
        );
        assert_eq!(
            Shape::of(&format!("{CUSTOM}multiselect")),
            Some(Shape::Single(Kind::MultiSelect))
        );
        assert_eq!(
            Shape::of(&format!("{CUSTOM}float")),
            Some(Shape::Single(Kind::Number))
        );
        assert_eq!(
            Shape::of(&format!("{CUSTOM}userpicker")),
            Some(Shape::Single(Kind::User))
        );
        assert_eq!(
            Shape::of(&format!("{CUSTOM}multiversion")),
            Some(Shape::Multi(Multi::Versions))
        );
    }

    #[tokio::test]
    async fn a_project_with_no_versions_takes_no_version_id() {
        let server = MockServer::start().await;
        mount_bulk_fields(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/P-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id": "1", "key": "P-1", "fields": {"project": {"key": "P"}}}),
            ))
            .mount(&server)
            .await;
        for list in ["versions", "components"] {
            Mock::given(method("GET"))
                .and(path(format!("/rest/api/3/project/P/{list}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
                .mount(&server)
                .await;
        }

        for (field, noun) in [("Fix versions", "version"), ("Components", "component")] {
            let err = resolve_field_edits(&client(&server), &issues(), &[set(field, "99")])
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains(&format!("project P has no {noun}s")), "{err}");
        }
    }

    #[tokio::test]
    async fn an_archived_version_is_refused_for_fix_and_affects_versions() {
        // Issue #576: Jira refuses it in every operation. A version picker
        // was not seen to be refused, so it is left to Jira.
        let server = MockServer::start().await;
        mount_bulk_fields(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/P-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id": "1", "key": "P-1", "fields": {"project": {"key": "P"}}}),
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/P/versions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "19", "name": "0.9", "released": true, "archived": true},
                {"id": "20", "name": "1.0", "released": true, "archived": false},
            ])))
            .mount(&server)
            .await;
        let client = client(&server);

        for (value, operation, verb) in [
            ("0.9", FieldEditOp::Set, "set"),
            ("1.0, 19", FieldEditOp::Add, "add to"),
            ("19", FieldEditOp::Remove, "remove from"),
        ] {
            let edits = [op("Fix versions", value, operation)];
            let err = resolve_field_edits(&client, &issues(), &edits)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with(&format!(
                    "Cannot {verb} field \"Fix versions\" (fixVersions) in a bulk edit: the \
                     version with the ID 19 is archived"
                )),
                "{err}"
            );
            assert!(err.contains("jira version unarchive 19"), "{err}");
        }

        // A name that matches no field is left to the builder's error.
        let edits = [set("Nope", "x"), set("Fix versions", "1.0")];
        let err = resolve_field_edits(&client, &issues(), &edits)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("No field called \"Nope\""),
            "{err}"
        );

        for edit in [
            set("Fix versions", "1.0"),
            set("Fix versions", ""),
            set("Target", "0.9"),
        ] {
            resolve_field_edits(&client, &issues(), &[edit])
                .await
                .unwrap();
        }
    }

    #[test]
    fn a_team_field_cannot_be_bulk_edited() {
        // Issue rust-works/jiraiya#516: `editedFieldsInput` has no entry for one.
        let fields = [field("customfield_10500", "Team", TEAM_CUSTOM_TYPE)];
        let err = build_field_edits(&[set("Team", "Platform")], &fields).unwrap_err();
        let said = format!("{err:#}");
        assert!(said.contains("takes no Team field"), "{said}");
        assert!(said.contains("jira write --set-field"), "{said}");
    }
}
