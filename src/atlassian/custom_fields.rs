//! Resolves frontmatter custom field values and body sections to a JIRA
//! `fields` payload for write operations.
//!
//! Input:
//! - Frontmatter scalar map keyed by human name (from `custom_fields:` in JFM).
//! - Body sections parsed via `crate::atlassian::document::split_custom_sections`.
//! - [`EditMeta`] fetched for the target issue (or create target).
//!
//! Output: `{ field_id -> api_json }` ready to be merged into a PUT/POST.
//!
//! A name or a custom field ID can mean more than one field. The write, create
//! and read paths share the rules here that tell them apart.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{anyhow, bail, Context, Result};

use crate::atlassian::account_id::{is_account_id, not_an_account_id, ACCOUNT_ID_FORMS};
use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_validated::{
    check_value_schema, fill_value_local_ids, AdfValidationError, ValidatedAdfDocument,
};
use crate::atlassian::attachment_refs::AttachmentRefs;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::convert::markdown_to_adf;
use crate::atlassian::document::{
    extract_custom_field_scalar, is_adf_document, keep_scalars_as_written, CustomFieldSection,
};
use crate::atlassian::jira_bulk::BulkFieldOption;
use crate::atlassian::jira_bulk_edit::{pick_option, pick_option_by_name};
use crate::atlassian::jira_deployment::JiraUserId;
use crate::atlassian::jira_hierarchy::check_parent_text;
use crate::atlassian::jira_label::check_label;
use crate::atlassian::jira_marks::check_marks;
use crate::atlassian::jira_team::{is_team_field, team_value, TEAM_CUSTOM_TYPE};
use crate::atlassian::jira_types::{
    CreateMetaAllowedValue, EditMeta, EditMetaField, JiraField, JiraIssue,
};
use crate::atlassian::warnings;

#[cfg(test)]
use crate::atlassian::jira_types::TEXTAREA_CUSTOM_TYPE as CUSTOM_TEXTAREA;

/// Resolves a mixed set of frontmatter scalars and body sections into an
/// API-ready custom field map keyed by stable field ID.
///
/// - **Scalars** are dispatched by schema: option/radiobutton fields become
///   `{"value": "..."}`, text passes through, numbers are parsed, and dates
///   (`YYYY-MM-DD`) and datetimes are checked before anything is sent;
///   rich-text fields take JFM. Array fields take a YAML sequence or a
///   comma-separated string (elements trimmed, empties dropped); a label
///   cannot contain spaces. A user-valued custom field takes an account ID
///   (a list of them for a multi-user field), never a display name. A
///   version picker takes a version's name or ID, and a list of components or
///   versions one for each; they are looked up among those the screen offers
///   and sent as `{"id"}`. A Team field takes a team's ID, sent as a string; a
///   team's name is picked only from those a caller has listed on the field
///   (see `atlassian::jira_team`). A decimal given where text or a name is expected
///   is refused, since YAML and JSON read `2.10` as `2.1`.
/// - **Sections** must reference rich-text fields; their markdown is
///   converted to validated ADF. An `attachment:` image in one, or in a
///   rich-text scalar, is refused.
/// - A mapping given to any other field and sent as it is: an ADF document
///   in it that breaks the schema, or holds an `attachment:` image, is refused,
///   and a task or decision node without a `localId` is given `""`.
///
/// Field names are looked up in [`EditMeta`]; entries already formatted as
/// `customfield_<digits>` bypass the lookup. An unknown or ambiguous name
/// produces an error naming the available editable fields. Two entries or
/// sections that name one field, such as by its name and its ID, are refused.
pub fn resolve_custom_fields(
    scalars: &BTreeMap<String, serde_norway::Value>,
    sections: &[CustomFieldSection],
    editmeta: &EditMeta,
) -> Result<BTreeMap<String, serde_json::Value>> {
    resolve_custom_fields_for(scalars, sections, editmeta, JiraUserId::AccountId)
}

/// [`resolve_custom_fields`] for a site that names users as `users` says: a
/// user-valued custom field is sent `{"accountId": ...}` on Jira Cloud, and
/// `{"name": ...}` on Server and Data Center (see [`user_name_of`]).
pub(crate) fn resolve_custom_fields_for(
    scalars: &BTreeMap<String, serde_norway::Value>,
    sections: &[CustomFieldSection],
    editmeta: &EditMeta,
    users: JiraUserId,
) -> Result<BTreeMap<String, serde_json::Value>> {
    resolve_fields(scalars, sections, editmeta, Unembedded::Refused, users)
}

/// [`resolve_custom_fields`] for a write over an issue: a rich-text value may
/// hold an `attachment:` image, which the issue may hold already, and so may a
/// document given to any other field, which may also break the schema as the
/// issue's does.
///
/// The caller must check what it sends against what the issue holds
/// ([`check_field_values`](crate::atlassian::jira_write::check_field_values)),
/// once it has left out what is unchanged.
pub(crate) fn resolve_custom_fields_over(
    scalars: &BTreeMap<String, serde_norway::Value>,
    sections: &[CustomFieldSection],
    editmeta: &EditMeta,
) -> Result<BTreeMap<String, serde_json::Value>> {
    resolve_fields(
        scalars,
        sections,
        editmeta,
        Unembedded::LeftToCaller,
        // Editing an issue is Jira Cloud only.
        JiraUserId::AccountId,
    )
}

/// What converting a rich-text value does with an `attachment:` image, which
/// nothing embeds in a field.
#[derive(Debug, Clone, Copy)]
enum Unembedded {
    /// Refuses it, as for a new issue.
    Refused,
    /// Converts it as it is, for the caller to check.
    LeftToCaller,
}

impl Unembedded {
    /// `doc`, converted from `source`, validated.
    fn validated(
        self,
        doc: AdfDocument,
        source: Option<&str>,
    ) -> std::result::Result<ValidatedAdfDocument, AdfValidationError> {
        let held = match self {
            Self::Refused => AttachmentRefs::default(),
            Self::LeftToCaller => AttachmentRefs::of_doc(&doc),
        };
        ValidatedAdfDocument::try_new_over(doc, source, &held)
    }

    /// The `markdown` of a field, converted and validated.
    fn validated_markdown(self, markdown: &str) -> Result<ValidatedAdfDocument> {
        Ok(self.validated(markdown_to_adf(markdown)?, Some(markdown))?)
    }
}

/// What to say of a value for field `name` (`id`) that was not converted.
fn not_converted(err: &anyhow::Error, name: &str, id: &str) -> String {
    let unembedded_alone = err
        .downcast_ref::<AdfValidationError>()
        .is_some_and(|err| err.violations.is_empty());
    if unembedded_alone {
        format!("Custom field '{name}' ({id}) cannot be sent")
    } else {
        format!("Custom field '{name}' ({id}) failed ADF nesting validation")
    }
}

fn resolve_fields(
    scalars: &BTreeMap<String, serde_norway::Value>,
    sections: &[CustomFieldSection],
    editmeta: &EditMeta,
    unembedded: Unembedded,
    users: JiraUserId,
) -> Result<BTreeMap<String, serde_json::Value>> {
    let mut out: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    let mut claims = FieldClaims::default();

    for (key, value) in scalars {
        let (id, field) = lookup_field(editmeta, key)?;
        claims.claim(editmeta, &id, FieldSource::Entry(key))?;
        if field.is_adf_rich_text() {
            let payload = rich_text_value(value, &field.name, &id, unembedded)?;
            out.insert(id, payload);
            continue;
        }
        let mut payload = scalar_to_api_value(value, field, &id, users).with_context(|| {
            let kind = if id.starts_with("customfield_") {
                "custom field"
            } else {
                "field"
            };
            format!(
                "Failed to convert {kind} '{}' ({}) to API value",
                field.name, id
            )
        })?;
        // A field that is not rich text is sent a mapping as it is, which may
        // be a document: it is given the `localId`s Jira requires (issue
        // #939), and checked (issue #914). A write over an issue leaves the
        // check to the caller, as for an `attachment:` image.
        fill_value_local_ids(&mut payload);
        if matches!(unembedded, Unembedded::Refused) {
            check_new_value(&payload)
                .with_context(|| format!("Field '{}' ({id}) cannot be sent", field.name))?;
        }
        out.insert(id, payload);
    }

    for section in sections {
        let (id, field) = resolve_section_field(editmeta, section)?;
        claims.claim(editmeta, &id, FieldSource::Section(&section.name))?;
        if !field.is_adf_rich_text() {
            bail!(
                "Field '{}' ({}) is not a rich-text field; put scalar values in `custom_fields:` frontmatter instead of a body section",
                field.name, id
            );
        }
        let validated = unembedded
            .validated_markdown(&section.body)
            .map_err(|err| {
                let said = not_converted(&err, &field.name, &id);
                err.context(said)
            })?;
        let value = field_document(&validated, &field.name, &id)?;
        out.insert(id, value);
    }

    Ok(out)
}

/// Refuses a `value` for new content that holds an `attachment:` image or a
/// document that breaks the ADF schema.
fn check_new_value(value: &serde_json::Value) -> Result<()> {
    AttachmentRefs::of_value(value).check(&AttachmentRefs::default())?;
    check_value_schema(value, &[])
}

/// Where a value for a field was written, as [`FieldClaims`] names it.
#[derive(Debug, Clone, Copy)]
pub(crate) enum FieldSource<'a> {
    /// A `custom_fields:`, `--set-field` or field map entry, by its key.
    Entry(&'a str),
    /// A rich-text body section, by the name in its tag.
    Section(&'a str),
}

impl std::fmt::Display for FieldSource<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Entry(key) => write!(f, "`{key}`"),
            Self::Section(name) => write!(f, "the body section `{name}`"),
        }
    }
}

/// The fields that values have been given for, so that two naming one field,
/// such as `Story Points` and its `customfield_<id>`, are refused: only one of
/// them could be sent (issue #599).
#[derive(Debug, Default)]
pub(crate) struct FieldClaims(BTreeMap<String, String>);

impl FieldClaims {
    /// Records that `source` gives the field `id` of `screen`.
    ///
    /// # Errors
    ///
    /// When another source has given it, naming both.
    pub(crate) fn claim(
        &mut self,
        screen: &EditMeta,
        id: &str,
        source: FieldSource<'_>,
    ) -> Result<()> {
        let Some(first) = self.0.insert(id.to_string(), source.to_string()) else {
            return Ok(());
        };
        let name = screen.fields.get(id).map_or(id, |field| &field.name);
        bail!("{first} and {source} both set field '{name}' ({id}); give it only once")
    }
}

/// Looks up a field by id-or-name, preferring an exact id match
/// (`customfield_<id>` or a system id like `labels`/`parent`) before falling
/// back to a name lookup. An exact id therefore shadows an identically
/// spelled display name.
fn lookup_field<'a>(editmeta: &'a EditMeta, key: &str) -> Result<(String, &'a EditMetaField)> {
    if let Some(field) = editmeta.fields.get(key) {
        return Ok((key.to_string(), field));
    }

    let matches: Vec<_> = editmeta
        .fields
        .iter()
        .filter(|(_, f)| f.name == key)
        .collect();

    match matches.as_slice() {
        [] => Err(UnknownFieldError {
            key: key.to_string(),
            candidates: editmeta
                .fields
                .iter()
                .map(|(id, f)| (id.clone(), f.name.clone()))
                .collect(),
            screen: "this screen".to_string(),
        }
        .into()),
        [(id, field)] => Ok(((*id).clone(), field)),
        multi => {
            let ids: Vec<_> = multi.iter().map(|(id, _)| id.as_str()).collect();
            Err(anyhow!(
                "Ambiguous custom field '{key}' matches multiple IDs: {}",
                ids.join(", ")
            ))
        }
    }
}

/// A field name that the screen being written does not have, as
/// [`resolve_custom_fields`] reports it.
///
/// The resolver does not know which screen its [`EditMeta`] came from, so it
/// says "this screen"; callers name it with [`UnknownFieldError::on_screen`]
/// (or [`on_edit_screen`] / [`on_create_screen`]).
#[derive(Debug)]
pub struct UnknownFieldError {
    /// The name or ID the caller gave.
    pub key: String,
    /// `(id, name)` of every field the screen has.
    pub candidates: Vec<(String, String)>,
    /// The screen the candidates come from, e.g. `the edit screen`.
    pub screen: String,
}

/// Jira's system fields, each by its ID and English names. A screen without
/// one does not list it, so only this tells it from an unknown custom field.
const SYSTEM_FIELDS: &[(&str, &[&str])] = &[
    ("assignee", &["Assignee"]),
    ("attachment", &["Attachment"]),
    ("comment", &["Comment"]),
    ("components", &["Components", "Component/s"]),
    ("created", &["Created"]),
    ("creator", &["Creator"]),
    ("description", &["Description"]),
    ("duedate", &["Due date"]),
    ("environment", &["Environment"]),
    ("fixVersions", &["Fix versions", "Fix Version/s"]),
    ("issuelinks", &["Linked Issues"]),
    ("issuetype", &["Issue Type"]),
    ("labels", &["Labels"]),
    ("parent", &["Parent"]),
    ("priority", &["Priority"]),
    ("project", &["Project"]),
    ("reporter", &["Reporter"]),
    ("resolution", &["Resolution"]),
    ("security", &["Security Level"]),
    ("status", &["Status"]),
    ("summary", &["Summary"]),
    ("timetracking", &["Time tracking"]),
    ("updated", &["Updated"]),
    ("versions", &["Affects versions", "Affects Version/s"]),
    ("worklog", &["Log Work"]),
];

/// The ID of the system field `key` names, by its ID or an English name, in
/// any case.
fn system_field_id(key: &str) -> Option<&'static str> {
    SYSTEM_FIELDS
        .iter()
        .find(|(id, names)| {
            std::iter::once(id)
                .chain(*names)
                .any(|one| one.eq_ignore_ascii_case(key))
        })
        .map(|(id, _)| *id)
}

impl UnknownFieldError {
    /// The ID of the system field the key names, when the screen does not
    /// have it. A key that differs from one of the screen's fields only in
    /// case is not such a name.
    fn absent_system_field(&self) -> Option<&'static str> {
        let id = system_field_id(&self.key)?;
        let on_screen = self
            .candidates
            .iter()
            .any(|(candidate, name)| candidate == id || name.eq_ignore_ascii_case(&self.key));
        (!on_screen).then_some(id)
    }
}

impl std::fmt::Display for UnknownFieldError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            key,
            candidates,
            screen,
        } = self;
        let subject = match self.absent_system_field() {
            Some(id) => format!("The system field '{key}' (`{id}`) is not on {screen}."),
            None => format!("Unknown custom field '{key}'."),
        };
        if candidates.is_empty() {
            return write!(f, "{subject} There are no fields on {screen}.");
        }
        write!(f, "{subject} Fields on {screen}:")?;
        for (id, name) in candidates {
            write!(f, "\n  {id}  {name}")?;
        }
        Ok(())
    }
}

impl std::error::Error for UnknownFieldError {}

impl UnknownFieldError {
    /// Names the screen in an [`UnknownFieldError`]; any other error is
    /// returned unchanged.
    pub fn on_screen(err: anyhow::Error, screen: &str) -> anyhow::Error {
        match err.downcast::<Self>() {
            Ok(unknown) => Self {
                screen: screen.to_string(),
                ..unknown
            }
            .into(),
            Err(other) => other,
        }
    }
}

/// Names the edit screen in an [`UnknownFieldError`], for `map_err`.
pub fn on_edit_screen(err: anyhow::Error) -> anyhow::Error {
    UnknownFieldError::on_screen(err, "the edit screen")
}

/// Names the create screen in an [`UnknownFieldError`], for `map_err`.
pub fn on_create_screen(err: anyhow::Error) -> anyhow::Error {
    UnknownFieldError::on_screen(err, "the create screen")
}

/// Resolves `field_arg` (a field ID or display name) against an issue's edit
/// screen (`editmeta`), requiring a rich-text field other than `description`.
///
/// `omit_hint` names the flag or parameter to leave out when `field_arg`
/// resolves to `description` (e.g. `"--field"` or `"`field`"`).
///
/// # Errors
///
/// Fails when `field_arg` is blank, unknown or ambiguous on the edit screen,
/// names `description`, or is not a rich-text field.
pub fn resolve_rich_text_edit_field(
    editmeta: &EditMeta,
    field_arg: &str,
    omit_hint: &str,
) -> Result<(String, String)> {
    let key = field_arg.trim();
    if key.is_empty() {
        bail!("{omit_hint} cannot be empty");
    }
    let (id, field) = lookup_field(editmeta, key).map_err(on_edit_screen)?;
    if id == "description" {
        bail!(
            "'{}' (`description`) is the issue's description: omit {omit_hint} to edit a section \
             of the description",
            field.name
        );
    }
    if !field.is_adf_rich_text() {
        bail!(
            "Field '{}' ({id}) is not a rich-text field; section and find/replace edits apply \
             only to rich-text fields",
            field.name
        );
    }
    Ok((id, field.name.clone()))
}

/// A rich-text field resolved and read for a section read.
#[derive(Debug, Clone)]
pub struct ResolvedReadField {
    /// Canonical issue key returned by Jira.
    pub issue_key: String,
    /// Canonical field ID (e.g. `customfield_10088`, `environment`).
    pub field_id: String,
    /// Human-readable field name.
    pub field_name: String,
    /// Raw ADF JSON value on the issue (`None` when absent or `null`).
    pub value: Option<serde_json::Value>,
}

/// Checks that `field` (from `GET /rest/api/3/field`) is a rich-text field
/// other than `description`.
fn check_jira_field_is_rich_text(field: &JiraField, omit_hint: &str) -> Result<()> {
    if field.id == "description" {
        bail!(
            "'{}' (`description`) is the issue's description: omit {omit_hint} to read a section \
             of the description",
            field.name
        );
    }
    let is_rich_text =
        field.schema_type.as_deref() == Some("richtext") || field.id == "environment";
    if !is_rich_text {
        bail!(
            "Field '{}' ({}) is not a rich-text field; section reads apply only to rich-text \
             fields",
            field.name,
            field.id
        );
    }
    Ok(())
}

/// Resolves `field_arg` (a field ID or display name) and fetches its raw value
/// on `issue_key` for a section read.
///
/// Team-managed fields that share a display name across projects are
/// disambiguated against the issue's project.
///
/// # Errors
///
/// Fails when `field_arg` is blank, unknown, still ambiguous on the issue's
/// project, names `description`, or is not a rich-text field.
pub async fn resolve_rich_text_read_field(
    client: &AtlassianClient,
    issue_key: &str,
    field_arg: &str,
    omit_hint: &str,
) -> Result<ResolvedReadField> {
    let key = field_arg.trim();
    if key.is_empty() {
        bail!("{omit_hint} cannot be empty");
    }
    let fields = client
        .get_fields()
        .await
        .context("Failed to look up field names")?;
    let candidates: Vec<&JiraField> = if let Some(exact) = fields.iter().find(|f| f.id == key) {
        vec![exact]
    } else {
        let mut by_name: Vec<&JiraField> = fields.iter().filter(|f| f.name == key).collect();
        if by_name.is_empty() {
            let lower = key.to_lowercase();
            by_name = fields
                .iter()
                .filter(|f| f.name.to_lowercase() == lower)
                .collect();
        }
        by_name
    };
    match candidates.as_slice() {
        [] => bail!(
            "Unknown field `{key}`: it is neither a field ID nor a field name on this site \
             (see `jiraiya jira field list`, MCP: `jira_field_list`)"
        ),
        [field] => {
            check_jira_field_is_rich_text(field, omit_hint)?;
            let (canonical_key, value) = client.get_issue_field_value(issue_key, &field.id).await?;
            Ok(ResolvedReadField {
                issue_key: canonical_key,
                field_id: field.id.clone(),
                field_name: field.name.clone(),
                value,
            })
        }
        several => {
            let mut req_ids = Vec::with_capacity(1 + several.len());
            req_ids.push("project");
            req_ids.extend(several.iter().map(|f| f.id.as_str()));
            let (canonical_key, mut raw_fields) =
                client.get_issue_raw_fields(issue_key, &req_ids).await?;
            let project_id = raw_fields
                .get("project")
                .and_then(|p| p.get("id"))
                .and_then(serde_json::Value::as_str);
            let applicable: Vec<&JiraField> = several
                .iter()
                .copied()
                .filter(|f| f.project_id.is_none() || f.project_id.as_deref() == project_id)
                .collect();
            if let [field] = applicable.as_slice() {
                check_jira_field_is_rich_text(field, omit_hint)?;
                let value = raw_fields.remove(&field.id).filter(|v| !v.is_null());
                return Ok(ResolvedReadField {
                    issue_key: canonical_key,
                    field_id: field.id.clone(),
                    field_name: field.name.clone(),
                    value,
                });
            }
            let ids: Vec<_> = several.iter().map(|f| f.id.as_str()).collect();
            bail!(
                "Ambiguous field name `{key}` matches {}; pass the field ID instead",
                ids.join(", ")
            )
        }
    }
}

/// Resolves a body section's tag (which carries both name and id) against
/// editmeta, trusting the id when both are present.
pub(crate) fn resolve_section_field<'a>(
    editmeta: &'a EditMeta,
    section: &CustomFieldSection,
) -> Result<(String, &'a EditMetaField)> {
    if let Some(field) = editmeta.fields.get(&section.id) {
        return Ok((section.id.clone(), field));
    }
    lookup_field(editmeta, &section.name)
}

/// Whether `id` is a custom field's ID. Such an ID names a field of one site
/// only, while a system field, such as `duedate`, has the same ID on every
/// site.
fn is_custom_field_id(id: &str) -> bool {
    id.strip_prefix("customfield_")
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether a document gives a field only as `name`, an ID that means nothing
/// here: a custom field's ID in a document that is not `of_this_site` (issue
/// #729).
pub(crate) fn is_other_sites_id(name: &str, of_this_site: bool) -> bool {
    !of_this_site && is_custom_field_id(name)
}

/// `section` as it is to be resolved against `screen`. In a document that is
/// not `of_this_site`, the custom field ID of a tag is the other site's, so it
/// is dropped and the name alone finds the field, unless the screen's field of
/// that ID has the tag's name (issue #729).
pub(crate) fn local_section<'a>(
    screen: &EditMeta,
    section: &'a CustomFieldSection,
    of_this_site: bool,
) -> Cow<'a, CustomFieldSection> {
    if !is_other_sites_id(&section.id, of_this_site)
        || screen
            .fields
            .get(&section.id)
            .is_some_and(|field| field.name == section.name)
    {
        return Cow::Borrowed(section);
    }
    Cow::Owned(CustomFieldSection {
        id: String::new(),
        ..section.clone()
    })
}

/// Whether `tagged` is a field of the site that is another field than one of
/// `named`, those of a screen without it that share its name: both are fields
/// of the whole site, or both of one team-managed project.
///
/// A team-managed project's field and a field outside that project are not
/// told apart: as when an issue is copied into another team-managed project,
/// the one of the screen stands for the other.
pub(crate) fn is_namesake(fields: &[JiraField], tagged: &str, named: &[&str]) -> bool {
    let find = |id: &str| fields.iter().find(|field| field.id == id);
    find(tagged).is_some_and(|tagged| {
        named
            .iter()
            .any(|id| find(id).and_then(|f| f.project_id.as_ref()) == tagged.project_id.as_ref())
    })
}

/// Every field of the site, read into `site` the first time.
pub(crate) async fn site_fields<'a>(
    client: &AtlassianClient,
    site: &'a mut Option<Vec<JiraField>>,
) -> Result<&'a [JiraField]> {
    Ok(match site {
        Some(fields) => fields,
        None => site.insert(client.get_fields().await?),
    })
}

/// The custom fields that share their name with another field of `site` in the
/// same place (see [`is_namesake`]).
fn ids_with_namesakes(site: &[JiraField]) -> BTreeSet<String> {
    let mut named: BTreeMap<(&str, Option<&str>), Vec<&str>> = BTreeMap::new();
    for field in site {
        named
            .entry((&field.name, field.project_id.as_deref()))
            .or_default()
            .push(&field.id);
    }
    named
        .into_values()
        .filter(|ids| ids.len() > 1)
        .flatten()
        .filter(|id| is_custom_field_id(id))
        .map(str::to_string)
        .collect()
}

/// The custom fields that documents of `issues` are to key by ID, because the
/// site has another field of their name: keyed by name, a create from the
/// document could put the value into that other field (issue #729).
///
/// The site's field list is read only when an issue holds a value that goes
/// under `custom_fields:`; a rich-text section gives its ID anyway. A list
/// that cannot be read is warned of (see [`warnings`]), and the documents key
/// those fields by name.
pub(crate) async fn ids_to_key_by<'a>(
    client: &AtlassianClient,
    issues: impl IntoIterator<Item = &'a JiraIssue>,
) -> BTreeSet<String> {
    let keyed = issues
        .into_iter()
        .flat_map(|issue| &issue.custom_fields)
        .any(|field| {
            is_custom_field_id(&field.id)
                && !is_adf_document(&field.value)
                && extract_custom_field_scalar(&field.value).is_some()
        });
    if !keyed {
        return BTreeSet::new();
    }
    match client.get_fields().await {
        Ok(site) => ids_with_namesakes(&site),
        Err(err) => {
            warnings::report(format!(
                "the site's fields could not be read, so `custom_fields:` keys by name a field \
                 whose name another field of the site has too: {err:#}"
            ));
            BTreeSet::new()
        }
    }
}

/// Converts a frontmatter / `--set-field` scalar targeting a rich-text custom
/// field into the API JSON shape.
///
/// String values are treated as JFM markdown and converted to ADF (matching
/// the contract for `content`/description and for body sections). An empty
/// string or YAML null clears the field by emitting `null`. A mapping is
/// treated as a raw ADF document: it must carry `type: doc` and pass nesting
/// validation, and is then forwarded as-is (the escape hatch for structured
/// rich-text content that JFM cannot express). Other scalars (numbers,
/// bools, sequences) are rejected.
///
/// Null handling is load-bearing for the CLI: `--set-field "Name="` reads
/// the empty RHS as null (not a string), so a "clear the field" invocation
/// arrives here as `Value::Null`. A `--set-field` value is text, so a raw ADF
/// document arrives as text that reads as a `{type: doc, ...}` mapping.
///
/// `name` and `id` name the field in errors. The bulk edit
/// ([`crate::atlassian::jira_bulk_edit`]) reads its rich-text values here too.
pub(crate) fn rich_text_scalar_to_api_value(
    value: &serde_norway::Value,
    name: &str,
    id: &str,
) -> Result<serde_json::Value> {
    rich_text_value(value, name, id, Unembedded::Refused)
}

/// [`rich_text_scalar_to_api_value`], doing with an `attachment:` image what
/// `unembedded` says.
fn rich_text_value(
    value: &serde_norway::Value,
    name: &str,
    id: &str,
    unembedded: Unembedded,
) -> Result<serde_json::Value> {
    let s = match value {
        serde_norway::Value::String(s) => match flow_collection(s) {
            // `{type: doc, ...}` written as text is the raw ADF escape hatch;
            // any other text is Markdown.
            Some(mapping)
                if mapping.get("type").and_then(serde_norway::Value::as_str) == Some("doc") =>
            {
                return adf_mapping_to_api_value(&mapping, name, id, unembedded);
            }
            _ => s.clone(),
        },
        serde_norway::Value::Null => String::new(),
        serde_norway::Value::Mapping(_) => {
            return adf_mapping_to_api_value(value, name, id, unembedded)
        }
        _ => bail!(
            "Field '{name}' ({id}) is a rich-text field; supply JFM markdown as a string or use a `<!-- field: {name} ({id}) -->` body section"
        ),
    };
    string_to_rich_text_api_value(&s, name, id, unembedded)
}

/// Validates and forwards a raw ADF document supplied for a rich-text field.
fn adf_mapping_to_api_value(
    value: &serde_norway::Value,
    name: &str,
    id: &str,
    unembedded: Unembedded,
) -> Result<serde_json::Value> {
    let json = yaml_to_json(value)?;
    if json.get("type").and_then(serde_json::Value::as_str) != Some("doc") {
        bail!(
            "Field '{name}' ({id}) is a rich-text field; a mapping value must be a raw ADF document with `type: doc` (or supply JFM markdown as a string)"
        );
    }
    let doc: AdfDocument = serde_json::from_value(json).with_context(|| {
        format!("Custom field '{name}' ({id}) value is not a valid ADF document")
    })?;
    let validated = unembedded.validated(doc, None).map_err(|err| {
        let err = anyhow::Error::from(err);
        let said = not_converted(&err, name, id);
        err.context(said)
    })?;
    field_document(&validated, name, id)
}

/// Shared conversion: empty → `null`; otherwise JFM → validated ADF JSON.
fn string_to_rich_text_api_value(
    s: &str,
    field_name: &str,
    id: &str,
    unembedded: Unembedded,
) -> Result<serde_json::Value> {
    if s.is_empty() {
        return Ok(serde_json::Value::Null);
    }
    let validated = unembedded.validated_markdown(s).map_err(|err| {
        let said = not_converted(&err, field_name, id);
        err.context(said)
    })?;
    field_document(&validated, field_name, id)
}

/// The API value of a rich-text field holding `adf`, refused when Jira would
/// refuse one of its marks (see [`check_marks`]).
fn field_document(adf: &ValidatedAdfDocument, name: &str, id: &str) -> Result<serde_json::Value> {
    check_marks(adf).with_context(|| format!("Field '{name}' ({id}) cannot be sent"))?;
    serde_json::to_value(adf).context("Failed to serialize custom field ADF document")
}

/// Applies JFM → ADF conversion in-place to string values targeting rich-text
/// custom fields, per issue #866.
///
/// For each entry in `fields`:
/// - If the key is not present in `editmeta.fields`, leave the value
///   untouched (pass-through — the API will surface its own error).
/// - If the resolved field is not a rich-text textarea, leave the value
///   untouched.
/// - If the value is a JSON object, leave it untouched (assumed to be a raw
///   ADF document — backwards-compatible).
/// - If the value is a JSON string, treat it as JFM markdown and convert.
///   An empty string becomes `null`, which clears the field.
/// - Any other value type (number/bool/array/null) is left untouched.
///
/// An `attachment:` image is converted as it is: the caller must check what it
/// sends against what the issue holds.
///
/// Designed for the MCP `jira_write` `fields` escape hatch: lets callers pass
/// `"customfield_10088": "- bullet\n- bullet"` and get the right ADF on the
/// wire without hand-crafting the document.
pub fn convert_textarea_string_values(
    fields: &mut BTreeMap<String, serde_json::Value>,
    editmeta: &EditMeta,
) -> Result<()> {
    for (id, value) in fields.iter_mut() {
        let Some(field) = editmeta.fields.get(id) else {
            continue;
        };
        if !field.is_adf_rich_text() {
            continue;
        }
        let serde_json::Value::String(s) = value else {
            continue;
        };
        *value = string_to_rich_text_api_value(s, &field.name, id, Unembedded::LeftToCaller)?;
    }
    Ok(())
}

/// Whether a value for `field` can be expressed in a JFM document, that is,
/// whether [`resolve_custom_fields`] can build its API value.
///
/// A user-valued custom field can, by account ID (issue #374), as can time
/// tracking estimates, cascading selects, and the Sprint field (issue #763).
/// Comments, worklogs, attachments, issue links, the assignee and reporter,
/// and other structured fields have their own commands and cannot.
pub(crate) fn accepts_document_value(field: &EditMetaField) -> bool {
    if field.is_adf_rich_text()
        || user_field(field).is_some()
        || is_sprint_field(field)
        || is_team_field(field)
    {
        return true;
    }
    match field.schema.kind.as_str() {
        "option" | "option-with-child" | "issuelink" | "string" | "number" | "date"
        | "datetime" | "version" | "timetracking" => true,
        "array" => matches!(
            field.schema.items.as_deref(),
            None | Some("string" | "option" | "component" | "version")
        ),
        _ => false,
    }
}

/// Dispatches a scalar YAML value to the API shape expected for a given
/// field schema.
///
/// A text value (every `--set-field` value is one) is read by the field's
/// type: a number field parses it as a number, an array field reads `[a, b]`
/// as a list and anything else as comma-separated values, an issue-link field
/// reads `{...}` as a ready-made payload and anything else as a key, a date
/// field takes `YYYY-MM-DD`, a datetime field a date and time with an offset
/// (sent in JIRA's own form), and text and option fields take it as written.
/// A labels field rejects a label containing whitespace, as JIRA would. A
/// user-valued custom field takes account IDs, or user names where `users`
/// says so; see [`user_value`]. A version
/// picker takes a version's name or ID; see [`version_value`]. A components
/// or versions list takes one for each element; see [`named_list_value`]. A
/// Team field takes a team's ID or name; see [`team_value`].
///
/// A decimal is refused where a field takes text or a name; see
/// [`number_as_text`]. There a whole number stands for its digits, and a text
/// field, an option or a list of strings takes `true` and `false` as those
/// words. A number field takes either kind of number. A whole number or
/// boolean that reads as something other than what was written (`0x10`, `+5`,
/// `True`) arrives here as text; see [`keep_scalars_as_written`].
///
/// A value that [`clears`] the field (null, or text that is empty or only
/// whitespace) sends `null` for an option, issue-link, number, date, version
/// or user field, and `[]` for a list field. A text field gets the value as
/// written: null or `""` clears it, and whitespace is sent as text.
fn scalar_to_api_value(
    value: &serde_norway::Value,
    field: &EditMetaField,
    id: &str,
    users: JiraUserId,
) -> Result<serde_json::Value> {
    match user_field(field) {
        Some(UserField::Single) => return user_value(value, field, users),
        Some(UserField::Multi) => return user_list_value(value, field, users),
        None => {}
    }
    let kind = field.schema.kind.as_str();
    let custom = field.schema.custom.as_deref();
    match (kind, custom) {
        ("option", _) | ("string", Some("com.atlassian.jira.plugin.system.customfieldtypes:radiobuttons")) => {
            if clears(value) {
                return Ok(serde_json::Value::Null);
            }
            let s = yaml_as_string(value, &field.name).with_context(|| {
                format!("expected a string for option field '{}'", field.name)
            })?;
            validate_option_value(field, id, &s)?;
            Ok(serde_json::json!({ "value": s }))
        }
        ("option-with-child", _) => cascading_select_value(value, field, id),
        ("timetracking", _) => timetracking_value(value, field),
        ("array", Some(SPRINT_CUSTOM_TYPE)) => sprint_value(value, field),
        ("array", _) => {
            // Element shape depends on the array's item type: labels and
            // labels-like custom fields take bare strings, components and
            // versions are looked up and take `{"id"}`, options (the
            // historical default for an unstated item type) take `{"value"}`.
            // Other item types (attachments, sprints, users, links, ...) have
            // no shape a value here can be sent in, and are refused before the
            // request.
            let wrap: fn(String) -> serde_json::Value = match field.schema.items.as_deref() {
                Some("string") => serde_json::Value::String,
                Some("component") => {
                    return named_list_value(value, field, id, Named::Component)
                }
                Some("version") => return named_list_value(value, field, id, Named::Version),
                None | Some("option") => |s| serde_json::json!({ "value": s }),
                Some(other) => return Err(unsupported_array(field, other)),
            };
            // Null lists nothing, as empty text does: `[]` empties the field.
            let elements = if value.is_null() {
                Vec::new()
            } else {
                list_elements(value, &field.name)?
            };
            let labels = is_labels_field(field);
            let items: Vec<serde_json::Value> = elements
                .into_iter()
                .map(|s| {
                    if labels {
                        check_label(&s)?;
                    }
                    validate_option_value(field, id, &s)?;
                    Ok(wrap(s))
                })
                .collect::<Result<_>>()?;
            Ok(serde_json::Value::Array(items))
        }
        ("issuelink", _) => match value {
            _ if clears(value) => Ok(serde_json::Value::Null),
            serde_norway::Value::String(s) => {
                // A pre-shaped payload written as text.
                if let Some(serde_norway::Value::Mapping(mapping)) = flow_collection(s) {
                    issue_reference(&mapping, field)
                } else {
                    check_issue_text(field, s)?;
                    Ok(serde_json::json!({ "key": s }))
                }
            }
            serde_norway::Value::Mapping(mapping) => issue_reference(mapping, field),
            _ => Err(anyhow!(
                "expected an issue key string (e.g. 'PROJ-123') for issue-link field '{}'",
                field.name
            )),
        },
        ("number", _) => match value {
            _ if clears(value) => Ok(serde_json::Value::Null),
            serde_norway::Value::String(s) => number_from_text(s).ok_or_else(|| {
                anyhow!("expected a number for number field '{}', got '{s}'", field.name)
            }),
            _ => yaml_to_json(value),
        },
        ("date", _) => date_value(value, field),
        ("datetime", _) => datetime_value(value, field),
        ("version", _) => version_value(value, field, id),
        ("team", Some(TEAM_CUSTOM_TYPE)) => team_value(value, field, id),
        // JIRA refuses a number or a boolean for a text field (`Operation value
        // must be a string`), so each is sent as text.
        ("string", _) => match value {
            serde_norway::Value::Number(_) | serde_norway::Value::Bool(_) => {
                yaml_as_string(value, &field.name).map(serde_json::Value::String)
            }
            _ => yaml_to_json(value),
        },
        ("issuetype", _) => Err(anyhow!(
            "'{}' cannot be set as a field. For a new issue give the type with `--type` (MCP: \
             `issue_type`); for an existing one change `issue_type:` in a `jira read` document and \
             write it back, or use `jira move` (MCP: `jira_move`), which also converts between a \
             sub-task and a standard issue",
            field.name
        )),
        ("user", _) => Err(anyhow!(
            "Unsupported field type 'user' for '{}'; only user-valued custom fields can be set \
             this way. Set the assignee or reporter with `--assignee` or `--reporter` (MCP: \
             `jira_write`'s `assignee` or `reporter`), or in a document with \
             `assignee_account_id` or `reporter_account_id`",
            field.name
        )),
        (other, _) => Err(anyhow!(
            "Unsupported field type '{other}' for '{}'; custom field writes currently support option, cascading select, textfield, number, date, datetime, time tracking, issue-link, user (by account ID), version (by name or ID), team (by ID or name), sprint (by numeric ID), and arrays of options, strings/labels, components, versions, or users",
            field.name
        )),
    }
}

/// What a field offers by name and takes by ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Named {
    /// A project's component.
    Component,
    /// A project's version.
    Version,
}

impl Named {
    /// What `field` takes: a version picker one version, a list of components
    /// or versions one for each element.
    pub(crate) fn of(field: &EditMetaField) -> Option<Self> {
        match (field.schema.kind.as_str(), field.schema.items.as_deref()) {
            ("version", _) | ("array", Some("version")) => Some(Self::Version),
            ("array", Some("component")) => Some(Self::Component),
            _ => None,
        }
    }

    /// The word for one in an error.
    pub(crate) fn noun(self) -> &'static str {
        match self {
            Self::Component => "component",
            Self::Version => "version",
        }
    }
}

/// A version picker's value, `{"id": ...}`: the version [`named_value`]
/// finds. Null or empty text clears the field.
fn version_value(
    value: &serde_norway::Value,
    field: &EditMetaField,
    id: &str,
) -> Result<serde_json::Value> {
    if clears(value) {
        return Ok(serde_json::Value::Null);
    }
    // A mapping written as text, as `--set-field` gives it.
    let written = match value {
        serde_norway::Value::String(s) => {
            flow_collection(s).filter(serde_norway::Value::is_mapping)
        }
        _ => None,
    };
    let value = written.as_ref().unwrap_or(value);
    named_value(value, field, id, Named::Version)
}

/// The value of a list of components or versions (Components, Fix versions,
/// Affects versions, a multi-version picker): `[{"id": ...}, ...]`, one for
/// each element, found by [`named_value`]. The list is written as
/// [`list_items`] reads it. Null or empty text empties the field; an empty
/// element is refused.
fn named_list_value(
    value: &serde_norway::Value,
    field: &EditMetaField,
    id: &str,
    named: Named,
) -> Result<serde_json::Value> {
    // Null lists nothing, as empty text does.
    let items = if value.is_null() {
        Vec::new()
    } else {
        list_items(value, &field.name)?
    };
    items
        .iter()
        .map(|item| {
            if clears(item) {
                bail!(
                    "an empty element in the list for {} field '{}'",
                    named.noun(),
                    field.name
                );
            }
            named_value(item, field, id, named)
        })
        .collect::<Result<Vec<_>>>()
        .map(serde_json::Value::Array)
}

/// `{"id": ...}` for the component or version one value names among those the
/// screen lists ([`EditMetaField::allowed_options`]).
///
/// The value is text, a whole number, or a mapping with an `id` or a `name`
/// (a decimal is refused, see [`number_as_text`]). A
/// mapping with both is what a read gives (an older read: the whole object):
/// its `name` decides when the screen lists that name, so an edited name, or a
/// document read in another project, names the one meant; otherwise its `id`
/// does, as for one renamed since the read. A mapping with a `name` alone is
/// looked up by name only. A name the screen does not list is refused, naming
/// those it does, as is a name two of them share. Text, a number or an `id`
/// that is all digits and not listed is sent as an ID: the meta can leave out
/// archived versions. [`check_unlisted_ids`](super::jira_named_ids) refuses one
/// that is none of the project's.
fn named_value(
    value: &serde_norway::Value,
    field: &EditMetaField,
    id: &str,
    named: Named,
) -> Result<serde_json::Value> {
    use serde_norway::Value as Y;
    let noun = named.noun();
    let given = match value {
        Y::Mapping(mapping) => {
            let entry = |key: &str| mapping_text(mapping, key, &field.name);
            return match (entry("id")?, entry("name")?) {
                (Some(by_id), Some(name)) => {
                    match pick_option_by_name(&name, &field.allowed_options) {
                        Ok(found) => Ok(serde_json::json!({ "id": found })),
                        Err(_) => listed_id(&by_id, field, id, named),
                    }
                }
                (Some(by_id), None) => listed_id(&by_id, field, id, named),
                (None, Some(name)) => looked_up(&name, field, id, named, pick_option_by_name),
                (None, None) => bail!(
                    "expected a {noun}'s name or ID, or a mapping with an `id` or a `name`, \
                     for {noun} field '{}'",
                    field.name
                ),
            };
        }
        other => name_or_id_text(other, &field.name)?.ok_or_else(|| {
            anyhow!(
                "expected a {noun}'s name or ID for {noun} field '{}'",
                field.name
            )
        })?,
    };
    listed_id(&given, field, id, named)
}

/// `{"id": ...}` for the component or version `given` (a name or an ID) names
/// among those the screen lists; see [`named_value`].
fn listed_id(
    given: &str,
    field: &EditMetaField,
    id: &str,
    named: Named,
) -> Result<serde_json::Value> {
    let digits = given.bytes().all(|b| b.is_ascii_digit());
    let listed = field
        .allowed_options
        .iter()
        .any(|o| o.id == given || o.name == given);
    if digits && !listed {
        return Ok(serde_json::json!({ "id": given }));
    }
    looked_up(given, field, id, named, pick_option)
}

/// `{"id": ...}` for the component or version `pick` finds for `given` among
/// those the screen lists.
fn looked_up(
    given: &str,
    field: &EditMetaField,
    id: &str,
    named: Named,
    pick: fn(&str, &[BulkFieldOption]) -> Result<String>,
) -> Result<serde_json::Value> {
    let noun = named.noun();
    let options = &field.allowed_options;
    if options.is_empty() {
        bail!(
            "Field '{}' ({id}): the screen lists no {noun}s for it, so give the {noun}'s \
             numeric ID in place of \"{given}\"",
            field.name
        );
    }
    let found = pick(given, options)
        .with_context(|| format!("Field '{}' ({id}) takes one of its {noun}s", field.name))?;
    Ok(serde_json::json!({ "id": found }))
}

/// Which user-valued custom field `field` is, if it is one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UserField {
    /// One user, such as a user picker: `{"accountId": ...}`, or
    /// `{"name": ...}` on Server and Data Center.
    Single,
    /// A list of users, such as a multi-user picker: `[{"accountId": ...}]`.
    Multi,
}

/// The kind of user-valued custom field `field` is, or `None` when it is not
/// one. The system user fields (the assignee and reporter) are not: they have
/// their own options, which check and look up more.
fn user_field(field: &EditMetaField) -> Option<UserField> {
    field.schema.custom.as_ref()?;
    match (field.schema.kind.as_str(), field.schema.items.as_deref()) {
        ("user", _) => Some(UserField::Single),
        ("array", Some("user")) => Some(UserField::Multi),
        _ => None,
    }
}

/// A user-valued field given a value that names no account ID.
///
/// That is a display name, a mapping with a `name` and no `account_id`, or
/// text that is not shaped like an account ID. A user is never looked up by
/// name, so nothing is sent. A document write skips such a value with a
/// warning instead.
#[derive(Debug)]
pub struct UserWithoutAccountId {
    /// The field's name.
    pub field: String,
    /// The text given in place of an account ID, or `None` for a mapping
    /// with no `account_id`.
    pub given: Option<String>,
}

impl std::fmt::Display for UserWithoutAccountId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let field = &self.field;
        let why = match &self.given {
            Some(text) => format!(
                "{text:?} is not an account ID: {ACCOUNT_ID_FORMS}. A user is not looked up by \
                 display name"
            ),
            None => "the user has no `account_id`, and a user is not looked up by display name"
                .to_string(),
        };
        write!(
            f,
            "user field '{field}': {why}. Give the account ID, alone or as `{{name: ..., \
             account_id: ...}}`; `jira user search` (MCP: `jira_user_search`) finds it"
        )
    }
}

impl std::error::Error for UserWithoutAccountId {}

/// The warning a document write or create gives when it skips the
/// `custom_fields:` entry `name` for a [`UserWithoutAccountId`].
pub(crate) fn user_without_account_id_warning(name: &str) -> String {
    format!(
        "`{name}` names a user without an account ID, and a user is not looked up by display \
         name; give the account ID in `account_id`. The document's value was skipped"
    )
}

/// A user picker's value: `{"accountId": ...}` from an account ID (see
/// [`account_id_of`]), or `{"name": ...}` from a user name (see
/// [`user_name_of`]). Null or empty text clears the field.
fn user_value(
    value: &serde_norway::Value,
    field: &EditMetaField,
    users: JiraUserId,
) -> Result<serde_json::Value> {
    if clears(value) {
        return Ok(serde_json::Value::Null);
    }
    if users == JiraUserId::UserName {
        check_user_collection(value, &field.name)?;
    }
    user_reference(value, &field.name, users)
}

/// Refuses a user field's text that starts like a list or a mapping and does
/// not read as one, such as `[jdoe, "asmith]`: split at its commas or sent as
/// a name, it would name users nobody wrote. Only for user names, which have
/// no shape of their own to refuse such a part by.
fn check_user_collection(value: &serde_norway::Value, field: &str) -> Result<()> {
    let serde_norway::Value::String(text) = value else {
        return Ok(());
    };
    let text = text.trim();
    if text.starts_with(['[', '{']) && flow_collection(text).is_none() {
        bail!(
            "user field '{field}': {text:?} starts like a list or a mapping but does not read \
             as one; check its brackets and quotes (a user name that starts with a bracket is \
             given as `{{name: \"...\"}}`)"
        );
    }
    Ok(())
}

/// How one user value of user field `field` is sent.
fn user_reference(
    value: &serde_norway::Value,
    field: &str,
    users: JiraUserId,
) -> Result<serde_json::Value> {
    Ok(match users {
        JiraUserId::AccountId => {
            serde_json::json!({ "accountId": account_id_of(value, field)? })
        }
        JiraUserId::UserName => serde_json::json!({ "name": user_name_of(value, field)? }),
    })
}

/// A multi-user field's value, a list of users as [`user_value`] sends one:
/// from a YAML sequence, text written as one (`[a, b]`), comma-separated text,
/// or a single user. Null or empty text empties the field.
fn user_list_value(
    value: &serde_norway::Value,
    field: &EditMetaField,
    users: JiraUserId,
) -> Result<serde_json::Value> {
    if users == JiraUserId::UserName {
        check_user_collection(value, &field.name)?;
        // The parts of comma-separated text, but not the elements of a list,
        // where a quoted name may start with a bracket.
        if let serde_norway::Value::String(text) = value {
            if flow_collection(text).is_none() {
                for part in user_list_elements(value) {
                    check_user_collection(&part, &field.name)?;
                }
            }
        }
    }
    user_list_elements(value)
        .iter()
        .map(|user| user_reference(user, &field.name, users))
        .collect::<Result<Vec<_>>>()
        .map(serde_json::Value::Array)
}

/// The users a multi-user field's value lists: a YAML sequence, text written
/// as one (`[a, b]`) or comma-separated, or a single user. Null lists none.
pub(crate) fn user_list_elements(value: &serde_norway::Value) -> Vec<serde_norway::Value> {
    use serde_norway::Value as Y;
    match value {
        Y::Null => Vec::new(),
        Y::Sequence(users) => users.clone(),
        Y::String(s) => match flow_collection(s) {
            Some(Y::Sequence(users)) => users,
            Some(user @ Y::Mapping(_)) => vec![user],
            _ => s
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(|part| Y::String(part.to_string()))
                .collect(),
        },
        other => vec![other.clone()],
    }
}

/// The account ID one user value names: a mapping's `account_id` (as a read
/// writes it) or `accountId` (Jira's own key), or text shaped like an account
/// ID (see [`crate::atlassian::account_id`]). Text written as a flow mapping
/// (`{account_id: ...}`) is read as that mapping. A number is never one: no
/// account ID is all digits.
///
/// # Errors
///
/// [`UserWithoutAccountId`] when the value names no account ID, such as a
/// display name; another error when it is not a user value at all.
pub(crate) fn account_id_of(value: &serde_norway::Value, field: &str) -> Result<String> {
    use serde_norway::Value as Y;
    let without = |given: Option<String>| -> anyhow::Error {
        UserWithoutAccountId {
            field: field.to_string(),
            given,
        }
        .into()
    };
    let not_a_user = || {
        anyhow!("expected an account ID, or a mapping with `account_id`, for user field '{field}'")
    };
    // No account ID is a number, but one of digits only (or digits and an
    // `e`) written without quotes reads as one, and only a whole number
    // keeps the digits as written.
    let number = |n: &serde_norway::Number| {
        if n.is_u64() {
            Ok(n.to_string())
        } else {
            Err(anyhow!(
                "the account ID {n} for user field '{field}' must be written in quotes"
            ))
        }
    };
    let text = match value {
        Y::String(s) => match flow_collection(s) {
            Some(user @ Y::Mapping(_)) => return account_id_of(&user, field),
            Some(_) => return Err(not_a_user()),
            None => s.trim().to_string(),
        },
        Y::Number(n) => number(n)?,
        Y::Mapping(user) => match user.get("account_id").or_else(|| user.get("accountId")) {
            Some(Y::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
            Some(Y::Number(n)) => number(n)?,
            _ => return Err(without(None)),
        },
        _ => return Err(not_a_user()),
    };
    if is_account_id(&text) {
        Ok(text)
    } else {
        Err(without(Some(text)))
    }
}

/// The Server or Data Center user name one user value names: text, sent as
/// written but for surrounding spaces, or a mapping's `name` (as a user lookup
/// reports it). A mapping's `account_id` or `accountId` is read as a user name
/// too, as the other arguments that take an account ID on Jira Cloud are.
/// Text written as a flow mapping (`{name: ...}`) is read as that mapping.
///
/// Whether there is such a user is left to Jira: a user name has no shape to
/// check, and a user is not looked up by display name.
///
/// # Errors
///
/// When the value names no user name, or a mapping names two different ones,
/// such as a display name in `name` beside an account ID, or has a key with no
/// value, as `{name: Doe, John}` does.
fn user_name_of(value: &serde_norway::Value, field: &str) -> Result<String> {
    use serde_norway::Value as Y;
    let not_a_user =
        || anyhow!("expected a user name, or a mapping with `name`, for user field '{field}'");
    // As for an account ID: only a whole number keeps the digits as written.
    let text = |value: &Y| -> Result<Option<String>> {
        let name = match value {
            Y::Null => return Ok(None),
            Y::String(s) => s.trim().to_string(),
            Y::Number(n) if n.is_u64() => n.to_string(),
            Y::Number(n) => {
                bail!("the user name {n} for user field '{field}' must be written in quotes")
            }
            _ => return Err(not_a_user()),
        };
        Ok(Some(name).filter(|name| !name.is_empty()))
    };
    let named = match value {
        Y::String(s) => match flow_collection(s) {
            Some(user @ Y::Mapping(_)) => return user_name_of(&user, field),
            Some(_) => return Err(not_a_user()),
            None => text(value)?,
        },
        Y::Number(_) => text(value)?,
        Y::Mapping(user) => {
            // `{name: Doe, John}` reads as the name `Doe` and a key `John`
            // with no value. A record that jiraiya prints has no such key but
            // `email_address` (`watcher list`).
            let stray = user.iter().find(|(key, value)| {
                value.is_null()
                    && !matches!(
                        key.as_str(),
                        Some("name" | "account_id" | "accountId" | "email_address")
                    )
            });
            if let Some((key, _)) = stray {
                let key = key
                    .as_str()
                    .map_or_else(|| text(key), |key| Ok(Some(key.to_string())))?
                    .unwrap_or_default();
                bail!(
                    "user field '{field}': the mapping has a key {key:?} with no value. Quote a \
                     user name that holds a comma, as in `{{name: \"Doe, John\"}}`"
                );
            }
            let mut named: Option<String> = None;
            for key in ["name", "account_id", "accountId"] {
                let Some(given) = user.get(key).map(text).transpose()?.flatten() else {
                    continue;
                };
                match &named {
                    Some(first) if !JiraUserId::UserName.matches(first, &given) => bail!(
                        "user field '{field}': the value names two users, {first:?} and \
                         {given:?}; give one user name, alone or as `{{name: ...}}`"
                    ),
                    Some(_) => {}
                    None => named = Some(given),
                }
            }
            named
        }
        _ => return Err(not_a_user()),
    };
    named.ok_or_else(|| {
        anyhow!(
            "user field '{field}': no user name was given. Give the user name, alone or as \
             `{{name: ...}}`; `jira user search` (MCP: `jira_user_search`) finds it"
        )
    })
}

/// The payload for an issue-link field given as a mapping: `{key: ...}`, or
/// `{id: ...}` alone.
///
/// A mapping that has a `key` is sent as that key alone, whatever else it
/// holds: the whole issue object an older read wrote carries an `id` too,
/// which would still name the old issue after the key was edited (issue #142).
fn issue_reference(
    mapping: &serde_norway::Mapping,
    field: &EditMetaField,
) -> Result<serde_json::Value> {
    let text = |name: &str| mapping_text(mapping, name, &field.name);
    if let Some(key) = text("key")? {
        check_issue_text(field, &key)?;
        return Ok(serde_json::json!({ "key": key }));
    }
    match text("id")? {
        Some(id) if mapping.len() == 1 => Ok(serde_json::json!({ "id": id })),
        _ => Err(anyhow!(
            "expected an issue key (e.g. 'PROJ-123'), `{{key: PROJ-123}}` or `{{id: '10001'}}` \
             for issue-link field '{}'",
            field.name
        )),
    }
}

/// Refuses a URL for the parent. Jira takes an issue key there.
fn check_issue_text(field: &EditMetaField, text: &str) -> Result<()> {
    if field.schema.system.as_deref() == Some("parent") || field.name == "Parent" {
        check_parent_text(text)?;
    }
    Ok(())
}

/// Reads a list field's value: a YAML sequence element by element, text
/// written as a flow sequence (`[a, b]`) the same way, and any other text (or
/// a number or boolean) as comma-separated values, trimmed, with empties
/// dropped. So `a,b,c` and `[a, b, c]` are the same list, and `["a,b"]` is the
/// escape hatch for a comma inside one element.
///
/// `field_name` names the field in errors. The bulk edit and move
/// ([`crate::atlassian::jira_bulk_edit`], [`crate::atlassian::jira_bulk`])
/// read their list values here too.
///
/// # Errors
///
/// When an element is not a scalar or is a decimal ([`number_as_text`]), or the
/// value is a mapping or null.
pub(crate) fn list_elements(value: &serde_norway::Value, field_name: &str) -> Result<Vec<String>> {
    list_items(value, field_name)?
        .iter()
        .map(|item| {
            yaml_as_string(item, field_name).with_context(|| {
                format!("expected a string array element for field '{field_name}'")
            })
        })
        .collect()
}

/// The elements of a list field's value, split as [`list_elements`] describes
/// but kept as written, for a field whose elements may be mappings.
///
/// # Errors
///
/// When the value is a mapping, null, or a single decimal, which cannot be split
/// as text ([`number_as_text`]).
pub(crate) fn list_items(
    value: &serde_norway::Value,
    field_name: &str,
) -> Result<Vec<serde_norway::Value>> {
    let listed = match value {
        serde_norway::Value::String(s) => {
            flow_collection(s).filter(serde_norway::Value::is_sequence)
        }
        _ => None,
    };
    match listed.as_ref().unwrap_or(value) {
        serde_norway::Value::Sequence(seq) => Ok(seq.clone()),
        serde_norway::Value::String(_)
        | serde_norway::Value::Number(_)
        | serde_norway::Value::Bool(_) => Ok(yaml_as_string(value, field_name)?
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(|part| serde_norway::Value::String(part.to_string()))
            .collect()),
        _ => bail!(
            "expected a sequence (e.g. [a, b]) or comma-separated string (e.g. a,b) for array field '{field_name}'"
        ),
    }
}

/// The error for an array field whose items cannot be set from a value.
fn unsupported_array(field: &EditMetaField, items: &str) -> anyhow::Error {
    let instead = match items {
        "attachment" => "; use `jira attachment upload` (MCP: `jira_attachment_upload`)",
        "issuelinks" => "; use `jira link create` (MCP: `jira_link_create`)",
        _ => "",
    };
    anyhow!(
        "Unsupported field type 'array of {items}' for '{}'; array fields can be set when they \
         hold options, strings/labels, components, versions, or users (a custom field, by \
         account ID){instead}",
        field.name
    )
}

/// The schema `custom` type of Jira Software's Sprint field.
pub(crate) const SPRINT_CUSTOM_TYPE: &str = "com.pyxis.greenhopper.jira:gh-sprint";

/// Whether `field` is Jira Software's Sprint custom field.
pub(crate) fn is_sprint_field(field: &EditMetaField) -> bool {
    field.schema.custom.as_deref() == Some(SPRINT_CUSTOM_TYPE)
}

/// Read-only keys returned by Jira inside a `timetracking` object on read.
///
/// Ignored when present alongside writable estimates (`originalEstimate` /
/// `remainingEstimate`) so a read document or `jira clone` round-trips cleanly.
pub(crate) const TIMETRACKING_READ_ONLY_KEYS: &[&str] = &[
    "timeSpent",
    "time_spent",
    "originalEstimateSeconds",
    "remainingEstimateSeconds",
    "timeSpentSeconds",
];

/// A time tracking mapping that holds no writable estimates (`originalEstimate`
/// or `remainingEstimate`), such as `{}` or a read issue with only logged
/// `timeSpent`.
///
/// Explicit `--set-field` / MCP calls surface this as an error; document
/// creates and clones skip it because worklogs are never copied onto a new
/// issue.
#[derive(Debug)]
pub struct EmptyTimeTracking {
    /// The field's name.
    pub field: String,
}

impl std::fmt::Display for EmptyTimeTracking {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "time tracking field '{}' has no estimates to set; give `originalEstimate` and/or \
             `remainingEstimate` (e.g. `{{originalEstimate: 2h, remainingEstimate: 1h}}`)",
            self.field
        )
    }
}

impl std::error::Error for EmptyTimeTracking {}

/// One writable estimate entry in a `timetracking` mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EstimateValue {
    /// Set the estimate to the given duration string (e.g. `"2h"`).
    Set(String),
    /// Clear the estimate (`null` or `""`).
    Clear,
}

impl EstimateValue {
    /// The string Jira expects on the wire (`""` when clearing).
    fn as_wire_str(&self) -> &str {
        match self {
            Self::Set(s) => s.as_str(),
            Self::Clear => "",
        }
    }

    /// The estimate string when set, or `None` when cleared (for diffing).
    pub(crate) fn as_option(&self) -> Option<&str> {
        match self {
            Self::Set(s) => Some(s.as_str()),
            Self::Clear => None,
        }
    }
}

/// Parsed writable estimates from a time tracking mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TimeTrackingInput {
    /// `originalEstimate` change, or `None` when omitted.
    pub(crate) original_estimate: Option<EstimateValue>,
    /// `remainingEstimate` change, or `None` when omitted.
    pub(crate) remaining_estimate: Option<EstimateValue>,
}

/// Parses a `timetracking` YAML mapping into its writable estimates.
///
/// Accepts both Jira's camelCase keys (`originalEstimate`, `remainingEstimate`)
/// and snake_case aliases (`original_estimate`, `remaining_estimate`), ignoring
/// Jira's read-only keys ([`TIMETRACKING_READ_ONLY_KEYS`]) and rejecting any
/// other key or duplicate alias.
pub(crate) fn parse_timetracking_mapping(
    mapping: &serde_norway::Mapping,
    field: &str,
) -> Result<TimeTrackingInput> {
    for key in mapping.keys() {
        let Some(k) = key.as_str() else {
            bail!(
                "expected string keys (`originalEstimate`, `remainingEstimate`) for time tracking \
                 field '{field}'"
            );
        };
        if !matches!(
            k,
            "originalEstimate" | "original_estimate" | "remainingEstimate" | "remaining_estimate"
        ) && !TIMETRACKING_READ_ONLY_KEYS.contains(&k)
        {
            bail!(
                "unknown key '{k}' for time tracking field '{field}'; expected `originalEstimate` \
                 and/or `remainingEstimate`"
            );
        }
    }

    let original_estimate =
        estimate_entry(mapping, "originalEstimate", "original_estimate", field)?;
    let remaining_estimate =
        estimate_entry(mapping, "remainingEstimate", "remaining_estimate", field)?;
    Ok(TimeTrackingInput {
        original_estimate,
        remaining_estimate,
    })
}

/// Reads one estimate entry from `mapping`, accepting `camel` or `snake` (not
/// both).
fn estimate_entry(
    mapping: &serde_norway::Mapping,
    camel: &str,
    snake: &str,
    field: &str,
) -> Result<Option<EstimateValue>> {
    let raw = match (mapping.get(camel), mapping.get(snake)) {
        (Some(_), Some(_)) => {
            bail!("time tracking field '{field}': give `{camel}` or `{snake}`, not both")
        }
        (Some(v), None) => (camel, v),
        (None, Some(v)) => (snake, v),
        (None, None) => return Ok(None),
    };
    let (key, val) = raw;
    if clears(val) {
        return Ok(Some(EstimateValue::Clear));
    }
    match val {
        serde_norway::Value::String(s) => Ok(Some(EstimateValue::Set(s.trim().to_string()))),
        serde_norway::Value::Number(n) => {
            number_as_text(n, field).map(|s| Some(EstimateValue::Set(s)))
        }
        _ => bail!(
            "expected a duration string (e.g. '2h' or '1d 4h') for `{key}` in time tracking field \
             '{field}'"
        ),
    }
}

/// Converts a time tracking value to Jira's `{"originalEstimate": ...,
/// "remainingEstimate": ...}` payload.
///
/// `null` or empty text clears both estimates. A mapping (or flow mapping text
/// from `--set-field`) sets whichever of `originalEstimate` /
/// `remainingEstimate` (or snake_case aliases) it names, with `null` or `""`
/// clearing that individual estimate.
fn timetracking_value(
    value: &serde_norway::Value,
    field: &EditMetaField,
) -> Result<serde_json::Value> {
    if clears(value) {
        return Ok(serde_json::json!({
            "originalEstimate": "",
            "remainingEstimate": "",
        }));
    }
    let written = match value {
        serde_norway::Value::String(s) => {
            flow_collection(s).filter(serde_norway::Value::is_mapping)
        }
        _ => None,
    };
    let serde_norway::Value::Mapping(mapping) = written.as_ref().unwrap_or(value) else {
        bail!(
            "expected a mapping with `originalEstimate` and/or `remainingEstimate` (e.g. \
             `{{originalEstimate: 2h, remainingEstimate: 1h}}`) for time tracking field '{}'",
            field.name
        );
    };
    let parsed = parse_timetracking_mapping(mapping, &field.name)?;
    if parsed.original_estimate.is_none() && parsed.remaining_estimate.is_none() {
        return Err(EmptyTimeTracking {
            field: field.name.clone(),
        }
        .into());
    }
    let mut out = serde_json::Map::new();
    if let Some(orig) = parsed.original_estimate {
        out.insert(
            "originalEstimate".to_string(),
            serde_json::Value::String(orig.as_wire_str().to_string()),
        );
    }
    if let Some(rem) = parsed.remaining_estimate {
        out.insert(
            "remainingEstimate".to_string(),
            serde_json::Value::String(rem.as_wire_str().to_string()),
        );
    }
    Ok(serde_json::Value::Object(out))
}

/// How one level of a cascading select is named: by its option `value` or its
/// option `id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OptionSelector {
    /// Option display value (`{"value": "..."}`).
    Value(String),
    /// Option ID (`{"id": "..."}`).
    Id(String),
}

impl OptionSelector {
    fn to_json_pair(&self) -> (&'static str, serde_json::Value) {
        match self {
            Self::Value(v) => ("value", serde_json::Value::String(v.clone())),
            Self::Id(id) => ("id", serde_json::Value::String(id.clone())),
        }
    }
}

/// Parsed parent and optional child selection for a cascading select field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CascadingSelection {
    /// The top-level option.
    pub(crate) parent: OptionSelector,
    /// The nested child option, or `None` for parent-only selection.
    pub(crate) child: Option<OptionSelector>,
}

/// Parses a cascading select input value (plain parent string, flat `{value,
/// child}` mapping, nested Jira `{value, child: {value}}` mapping, or ID-based
/// `{id, child: {id}}` mapping).
pub(crate) fn parse_cascading_input(
    value: &serde_norway::Value,
    field: &str,
) -> Result<CascadingSelection> {
    let written = match value {
        serde_norway::Value::String(s) => {
            flow_collection(s).filter(serde_norway::Value::is_mapping)
        }
        _ => None,
    };
    match written.as_ref().unwrap_or(value) {
        serde_norway::Value::Mapping(mapping) => {
            check_cascading_keys(mapping, field, true)?;
            let parent = option_selector_from_mapping(mapping, field, "parent")?;
            let child = match mapping.get("child") {
                None => None,
                Some(child_val) if clears(child_val) => None,
                Some(serde_norway::Value::Mapping(child_map)) => {
                    check_cascading_keys(child_map, field, false)?;
                    Some(option_selector_from_mapping(child_map, field, "child")?)
                }
                Some(other) => {
                    let text = yaml_as_string(other, field).with_context(|| {
                        format!(
                            "expected a child option value or `{{value: ...}}` / `{{id: ...}}` \
                             for cascading select field '{field}'"
                        )
                    })?;
                    Some(OptionSelector::Value(text))
                }
            };
            Ok(CascadingSelection { parent, child })
        }
        other => {
            let parent = yaml_as_string(other, field).with_context(|| {
                format!(
                    "expected an option value or `{{value: ..., child: ...}}` mapping for \
                     cascading select field '{field}'"
                )
            })?;
            Ok(CascadingSelection {
                parent: OptionSelector::Value(parent),
                child: None,
            })
        }
    }
}

/// Refuses unknown keys inside a cascading select mapping (parent or child).
fn check_cascading_keys(
    mapping: &serde_norway::Mapping,
    field: &str,
    allow_child: bool,
) -> Result<()> {
    for key in mapping.keys() {
        let Some(k) = key.as_str() else {
            bail!("expected string keys in cascading select field '{field}'");
        };
        let allowed = match k {
            "value" | "id" | "self" | "disabled" => true,
            "child" => allow_child,
            _ => false,
        };
        if !allowed {
            let expected = if allow_child {
                "`value`, `id`, and optional `child`"
            } else {
                "`value` or `id`"
            };
            bail!("unknown key '{k}' in cascading select field '{field}'; expected {expected}");
        }
    }
    Ok(())
}

/// Extracts `value` (preferred when both `value` and `id` are present, as in a
/// raw Jira object) or `id` from a cascading select option mapping.
fn option_selector_from_mapping(
    mapping: &serde_norway::Mapping,
    field: &str,
    level: &str,
) -> Result<OptionSelector> {
    let val = match mapping.get("value") {
        None => None,
        Some(v) if clears(v) => None,
        Some(v) => Some(yaml_as_string(v, field).with_context(|| {
            format!(
                "expected a string `value` for {level} option in cascading select field '{field}'"
            )
        })?),
    };
    let id = mapping_text(mapping, "id", field)?;
    match (val, id) {
        (Some(v), _) => Ok(OptionSelector::Value(v)),
        (None, Some(i)) => Ok(OptionSelector::Id(i)),
        (None, None) => {
            bail!("expected `value` or `id` for {level} option in cascading select field '{field}'")
        }
    }
}

/// Converts a cascading select value into Jira's `{"value": ..., "child":
/// {"value": ...}}` (or `id`-based) payload, validating against
/// [`EditMetaField::cascading_options`] when the screen enumerates them.
fn cascading_select_value(
    value: &serde_norway::Value,
    field: &EditMetaField,
    id: &str,
) -> Result<serde_json::Value> {
    if clears(value) {
        return Ok(serde_json::Value::Null);
    }
    let selection = parse_cascading_input(value, &field.name)?;
    validate_cascading_selection(field, id, &selection)?;
    let mut out = serde_json::Map::new();
    let (pk, pv) = selection.parent.to_json_pair();
    out.insert(pk.to_string(), pv);
    if let Some(child) = selection.child {
        let mut child_obj = serde_json::Map::new();
        let (ck, cv) = child.to_json_pair();
        child_obj.insert(ck.to_string(), cv);
        out.insert("child".to_string(), serde_json::Value::Object(child_obj));
    }
    Ok(serde_json::Value::Object(out))
}

/// Validates a cascading select parent (and optional child) against the
/// screen's enumerated options when present.
fn validate_cascading_selection(
    field: &EditMetaField,
    id: &str,
    selection: &CascadingSelection,
) -> Result<()> {
    if field.cascading_options.is_empty() {
        return Ok(());
    }
    let parent = match &selection.parent {
        OptionSelector::Value(val) => field
            .cascading_options
            .iter()
            .find(|opt| opt.value.as_deref() == Some(val.as_str()))
            .ok_or_else(|| {
                anyhow!(
                    "Field '{}' ({id}): '{val}' is not an allowed option. Valid options: {}",
                    field.name,
                    format_option_values(&field.cascading_options)
                )
            })?,
        OptionSelector::Id(opt_id) => field
            .cascading_options
            .iter()
            .find(|opt| opt.id.as_deref() == Some(opt_id.as_str()))
            .ok_or_else(|| {
                anyhow!(
                    "Field '{}' ({id}): option ID '{opt_id}' is not an allowed option. Valid \
                     options: {}",
                    field.name,
                    format_option_ids(&field.cascading_options)
                )
            })?,
    };
    let Some(child) = &selection.child else {
        return Ok(());
    };
    let parent_label = parent
        .value
        .as_deref()
        .or(parent.id.as_deref())
        .unwrap_or("");
    if parent.children.is_empty() {
        bail!(
            "Field '{}' ({id}): parent option '{parent_label}' has no child options",
            field.name
        );
    }
    match child {
        OptionSelector::Value(val) => {
            if !parent
                .children
                .iter()
                .any(|c| c.value.as_deref() == Some(val.as_str()))
            {
                bail!(
                    "Field '{}' ({id}): '{val}' is not an allowed child option for \
                     '{parent_label}'. Valid child options: {}",
                    field.name,
                    format_option_values(&parent.children)
                );
            }
        }
        OptionSelector::Id(opt_id) => {
            if !parent
                .children
                .iter()
                .any(|c| c.id.as_deref() == Some(opt_id.as_str()))
            {
                bail!(
                    "Field '{}' ({id}): child option ID '{opt_id}' is not an allowed child option \
                     for '{parent_label}'. Valid child options: {}",
                    field.name,
                    format_option_ids(&parent.children)
                );
            }
        }
    }
    Ok(())
}

fn format_option_values(options: &[CreateMetaAllowedValue]) -> String {
    options
        .iter()
        .filter_map(|o| o.value.as_deref().or(o.id.as_deref()))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_option_ids(options: &[CreateMetaAllowedValue]) -> String {
    options
        .iter()
        .filter_map(|o| {
            let id = o.id.as_deref()?;
            Some(match o.value.as_deref() {
                Some(v) => format!("{v} ({id})"),
                None => id.to_string(),
            })
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// A sprint field value that only lists closed sprints (e.g. a completed
/// issue's sprint history from `jira read --all-fields`), which Jira refuses to
/// assign to an issue.
#[derive(Debug)]
pub struct ClosedSprintsOnly {
    /// The field's name.
    pub field: String,
}

impl std::fmt::Display for ClosedSprintsOnly {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "sprint field '{}' only lists closed sprints, which cannot be set on an issue; give \
             the numeric ID of an active or future sprint (use `jira sprint list` / MCP \
             `jira_sprint_list` to find it)",
            self.field
        )
    }
}

impl std::error::Error for ClosedSprintsOnly {}

/// The warning a document create or clone emits when skipping a sprint entry
/// that lists only closed sprints.
pub(crate) fn closed_sprints_only_warning(name: &str) -> String {
    format!("`{name}` only lists closed sprints, which a new issue cannot be put into; skipped")
}

/// Extracts the target numeric sprint ID from a sprint field value, or `None`
/// when clearing (`null`, empty text, or `[]`).
///
/// Accepts a positive integer or digit string, a sprint mapping `{id: <n>,
/// ...}`, or a read sprint list `[{id, state, ...}, ...]` (selecting the single
/// active or future sprint).
pub(crate) fn extract_sprint_id(value: &serde_norway::Value, field: &str) -> Result<Option<u64>> {
    if clears(value) {
        return Ok(None);
    }
    let written = match value {
        serde_norway::Value::String(s) => flow_collection(s),
        _ => None,
    };
    match written.as_ref().unwrap_or(value) {
        v @ (serde_norway::Value::Number(_) | serde_norway::Value::String(_)) => {
            parse_positive_sprint_id(v, field).map(Some)
        }
        serde_norway::Value::Mapping(mapping) => sprint_id_from_mapping(mapping, field).map(Some),
        serde_norway::Value::Sequence(items) => {
            if items.is_empty() {
                return Ok(None);
            }
            let has_state = items.iter().any(|item| {
                item.as_mapping()
                    .and_then(|m| m.get("state"))
                    .and_then(serde_norway::Value::as_str)
                    .is_some()
            });
            if !has_state {
                if items.len() == 1 {
                    return extract_sprint_id(&items[0], field);
                }
                bail!(
                    "sprint field '{field}' takes a single numeric sprint ID, not a list of {} \
                     sprints",
                    items.len()
                );
            }
            let mut open: Vec<&serde_norway::Value> = Vec::new();
            let mut closed_count = 0usize;
            for item in items {
                let state = item
                    .as_mapping()
                    .and_then(|m| m.get("state"))
                    .and_then(serde_norway::Value::as_str);
                if state.is_some_and(|s| s.eq_ignore_ascii_case("closed")) {
                    closed_count += 1;
                } else {
                    open.push(item);
                }
            }
            match open.as_slice() {
                [] if closed_count > 0 => Err(ClosedSprintsOnly {
                    field: field.to_string(),
                }
                .into()),
                [only] => extract_sprint_id(only, field),
                _ => bail!(
                    "sprint field '{field}' lists {} non-closed sprints; give a single numeric \
                     sprint ID (Jira sets one sprint at a time)",
                    open.len()
                ),
            }
        }
        other => Err(invalid_sprint_id_error(other, field)),
    }
}

fn sprint_id_from_mapping(mapping: &serde_norway::Mapping, field: &str) -> Result<u64> {
    if mapping
        .get("state")
        .and_then(serde_norway::Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("closed"))
    {
        return Err(ClosedSprintsOnly {
            field: field.to_string(),
        }
        .into());
    }
    let Some(id_val) = mapping.get("id") else {
        bail!(
            "expected a numeric sprint ID or a mapping with `id` for sprint field '{field}'; use \
             `jira sprint list` (MCP: `jira_sprint_list`) to find the sprint ID"
        );
    };
    parse_positive_sprint_id(id_val, field)
}

fn parse_positive_sprint_id(value: &serde_norway::Value, field: &str) -> Result<u64> {
    match value {
        serde_norway::Value::Number(n) => {
            if let Some(id) = n.as_u64().filter(|&id| id > 0) {
                return Ok(id);
            }
            Err(invalid_sprint_id_error(value, field))
        }
        serde_norway::Value::String(s) => {
            let trimmed = s.trim();
            if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
                if let Some(id) = trimmed.parse::<u64>().ok().filter(|&id| id > 0) {
                    return Ok(id);
                }
            }
            Err(invalid_sprint_id_error(value, field))
        }
        _ => Err(invalid_sprint_id_error(value, field)),
    }
}

fn invalid_sprint_id_error(value: &serde_norway::Value, field: &str) -> anyhow::Error {
    let got = match value {
        serde_norway::Value::String(s) => format!("'{s}'"),
        serde_norway::Value::Number(n) => n.to_string(),
        serde_norway::Value::Bool(b) => b.to_string(),
        _ => "a structured value".to_string(),
    };
    anyhow!(
        "expected a positive numeric sprint ID (e.g. 42) for sprint field '{field}', got {got}; \
         use `jira sprint list` (MCP: `jira_sprint_list`) to find the sprint ID"
    )
}

/// Converts a Sprint field value into Jira's expected integer sprint ID (or
/// `null` to clear).
fn sprint_value(value: &serde_norway::Value, field: &EditMetaField) -> Result<serde_json::Value> {
    Ok(match extract_sprint_id(value, &field.name)? {
        Some(id) => serde_json::json!(id),
        None => serde_json::Value::Null,
    })
}

/// Parses a number written as text: an integer when it is one, otherwise a
/// finite decimal.
pub(crate) fn number_from_text(text: &str) -> Option<serde_json::Value> {
    let text = text.trim();
    if let Ok(n) = text.parse::<i64>() {
        return Some(n.into());
    }
    text.parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
        .and_then(serde_json::Number::from_f64)
        .map(serde_json::Value::Number)
}

/// The schema `custom` type of a labels custom field.
const LABELS_CUSTOM_TYPE: &str = "com.atlassian.jira.plugin.system.customfieldtypes:labels";

/// Whether `field` holds JIRA labels: the system `labels` field or a labels
/// custom field. Their values cannot contain spaces.
fn is_labels_field(field: &EditMetaField) -> bool {
    field.schema.system.as_deref() == Some("labels")
        || field.schema.custom.as_deref() == Some(LABELS_CUSTOM_TYPE)
}

/// The text of a date or datetime value, or `None` for a value that clears
/// the field (null or empty text).
fn date_text<'a>(
    value: &'a serde_norway::Value,
    field: &EditMetaField,
    expected: &str,
) -> Result<Option<&'a str>> {
    match value {
        _ if clears(value) => Ok(None),
        serde_norway::Value::String(s) => Ok(Some(s.trim())),
        _ => Err(anyhow!(
            "expected {expected} for {} field '{}', got {}",
            field.schema.kind,
            field.name,
            match value {
                serde_norway::Value::Number(number) => number.to_string(),
                other => yaml_as_string(other, &field.name)
                    .unwrap_or_else(|_| "a structured value".to_string()),
            }
        )),
    }
}

/// A date field's value: a calendar date written `YYYY-MM-DD`, the only form
/// JIRA documents (it answers anything else with HTTP 400 `The … must be of
/// the format "yyyy-MM-dd"`). Null or empty text clears the field.
fn date_value(value: &serde_norway::Value, field: &EditMetaField) -> Result<serde_json::Value> {
    const EXPECTED: &str = "a date written YYYY-MM-DD (e.g. 2026-12-24)";
    let Some(text) = date_text(value, field, EXPECTED)? else {
        return Ok(serde_json::Value::Null);
    };
    let shaped = text.len() == 10
        && text.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            _ => b.is_ascii_digit(),
        });
    if shaped && text.parse::<jiff::civil::Date>().is_ok() {
        return Ok(serde_json::Value::String(text.to_string()));
    }
    bail!(
        "expected {EXPECTED} for date field '{}', got '{text}'",
        field.name
    )
}

/// A datetime field's value: an ISO 8601 date and time with a UTC offset
/// (`2026-12-24T10:00:00+11:00`, `2026-12-24T10:00Z`), sent in the form JIRA
/// documents, `2026-12-24T10:00:00.000+1100`, with the same offset. Null or
/// empty text clears the field.
fn datetime_value(value: &serde_norway::Value, field: &EditMetaField) -> Result<serde_json::Value> {
    use jiff::fmt::temporal::{Pieces, PiecesOffset};

    const EXPECTED: &str =
        "a date and time with a UTC offset (e.g. 2026-12-24T10:00:00+11:00 or 2026-12-24T10:00Z)";
    let Some(text) = date_text(value, field, EXPECTED)? else {
        return Ok(serde_json::Value::Null);
    };
    let reject = || {
        anyhow!(
            "expected {EXPECTED} for datetime field '{}', got '{text}'",
            field.name
        )
    };
    let pieces = Pieces::parse(text).map_err(|_| reject())?;
    let time = pieces.time().ok_or_else(reject)?;
    let seconds = match pieces.offset() {
        Some(PiecesOffset::Zulu) => 0,
        Some(PiecesOffset::Numeric(offset)) => offset.offset().seconds(),
        _ => return Err(reject()),
    };
    // JIRA's form carries hours and minutes only.
    if seconds % 60 != 0 {
        return Err(reject());
    }
    let sign = if seconds < 0 { '-' } else { '+' };
    let minutes = seconds.unsigned_abs() / 60;
    Ok(serde_json::Value::String(format!(
        "{}T{:02}:{:02}:{:02}.{:03}{sign}{:02}{:02}",
        pieces.date(),
        time.hour(),
        time.minute(),
        time.second(),
        time.millisecond(),
        minutes / 60,
        minutes % 60
    )))
}

/// Validates a supplied option string against a field's enumerated
/// `allowedValues`, when the meta reports them.
///
/// Matching is exact and case-sensitive — JIRA's own contract for option
/// `value`s. Fuzzy matching is deliberately avoided: silently coercing a
/// value the caller did not type is worse than a clear error.
///
/// When the field does not enumerate values — free text, numbers, user
/// pickers, cascading selects — `allowed_values` is empty, so the check is
/// skipped and the API performs final validation (surfaced verbatim as an
/// HTTP error). This turns the common "typo'd select value → opaque HTTP 400"
/// failure into an actionable, field-named error before the request.
fn validate_option_value(field: &EditMetaField, id: &str, value: &str) -> Result<()> {
    if field.allowed_values.is_empty() || field.allowed_values.iter().any(|v| v == value) {
        return Ok(());
    }
    bail!(
        "Field '{}' ({}): '{}' is not an allowed option. Valid options: {}",
        field.name,
        id,
        value,
        field.allowed_values.join(", ")
    )
}

/// Whether `value` asks to clear a field: null, or text that is empty or only
/// whitespace. `--set-field "NAME="` reads as null, and an MCP field map
/// gives `null` or `""`.
pub(crate) fn clears(value: &serde_norway::Value) -> bool {
    match value {
        serde_norway::Value::Null => true,
        serde_norway::Value::String(s) => s.trim().is_empty(),
        _ => false,
    }
}

/// A scalar as text, for the field named `field`. A decimal is refused; see
/// [`number_as_text`].
pub(crate) fn yaml_as_string(value: &serde_norway::Value, field: &str) -> Result<String> {
    match value {
        serde_norway::Value::String(s) => Ok(s.clone()),
        serde_norway::Value::Bool(b) => Ok(b.to_string()),
        serde_norway::Value::Number(n) => number_as_text(n, field),
        _ => Err(anyhow!("expected a scalar string value")),
    }
}

/// The text a number stands for where the field named `field` takes text or a
/// name: the digits of a whole number.
///
/// YAML and JSON read a decimal as its value, so an unquoted `2.10` arrives
/// here as `2.1`, which can name another component, version or option (issue
/// #575). [`account_id_of`] is stricter still.
///
/// # Errors
///
/// For any other number (a decimal, an exponent, `.inf` or `.nan`), asking for
/// quotes.
pub(crate) fn number_as_text(number: &serde_norway::Number, field: &str) -> Result<String> {
    if number.is_f64() {
        bail!(
            "the number {number} for field '{field}' must be written in quotes: an unquoted \
             decimal is read as a number, which can change how it was written (2.10 is read as \
             2.1)"
        );
    }
    Ok(number.to_string())
}

/// The name or ID that `value` writes for the field named `field`: trimmed
/// text, or a whole number's digits. `None` for a value that is neither text
/// nor a number.
///
/// # Errors
///
/// For a decimal; see [`number_as_text`].
pub(crate) fn name_or_id_text(value: &serde_norway::Value, field: &str) -> Result<Option<String>> {
    match value {
        serde_norway::Value::String(s) => Ok(Some(s.trim().to_string())),
        serde_norway::Value::Number(n) => number_as_text(n, field).map(Some),
        _ => Ok(None),
    }
}

/// The [`name_or_id_text`] of `mapping`'s entry `key`; `None` also when there
/// is no such entry, or it is empty.
///
/// # Errors
///
/// For a decimal (see [`number_as_text`]) or a boolean, asking for quotes:
/// passed over, it would leave the mapping's other entry to name another item.
pub(crate) fn mapping_text(
    mapping: &serde_norway::Mapping,
    key: &str,
    field: &str,
) -> Result<Option<String>> {
    let Some(value) = mapping.get(key) else {
        return Ok(None);
    };
    if let serde_norway::Value::Bool(read_as) = value {
        bail!(
            "the value {read_as} for field '{field}' must be written in quotes: unquoted, it is \
             read as true or false, not as text"
        );
    }
    Ok(name_or_id_text(value, field)?.filter(|text| !text.is_empty()))
}

fn yaml_to_json(value: &serde_norway::Value) -> Result<serde_json::Value> {
    let s = serde_norway::to_string(value).context("Failed to convert YAML to JSON")?;
    serde_json::to_value(serde_norway::from_str::<serde_json::Value>(&s)?)
        .context("Failed to convert YAML value to JSON")
}

/// Parses a `--set-field NAME=VALUE` argument into a `(name, value)` pair.
///
/// The value is kept as the text written: it is not parsed as YAML, since
/// YAML reads much ordinary text as something else (`# Heading` is a comment
/// and so null, `Fix: the bug` a mapping, `- item` a list), which would send
/// the wrong value or clear the field. An empty value is null, which clears
/// the field. The field's type decides how the text is read; see
/// [`resolve_custom_fields`].
pub fn parse_set_field(input: &str) -> Result<(String, serde_norway::Value)> {
    parse_field_arg("--set-field", input)
}

/// Parses the `NAME=VALUE` argument of `flag`, as [`parse_set_field`] does,
/// naming `flag` where it refuses one.
///
/// # Errors
///
/// When there is no `=`, or no name before it.
pub fn parse_field_arg(flag: &str, input: &str) -> Result<(String, serde_norway::Value)> {
    let (name, value) = input
        .split_once('=')
        .ok_or_else(|| anyhow!("expected {flag} \"NAME=VALUE\", got '{input}'"))?;
    let name = name.trim().to_string();
    if name.is_empty() {
        bail!("{flag} requires a non-empty name before '='");
    }
    let value = if value.is_empty() {
        serde_norway::Value::Null
    } else {
        serde_norway::Value::String(value.to_string())
    };
    Ok((name, value))
}

/// Reads text written as a YAML flow collection (`[a, b]` or `{k: v}`) as that
/// collection, so a text value can still carry a list or a mapping where the
/// field takes one. `None` when the text is not delimited that way or does not
/// parse to the collection it looks like. Its whole numbers and booleans are
/// kept as written; see [`keep_scalars_as_written`].
pub(crate) fn flow_collection(text: &str) -> Option<serde_norway::Value> {
    let trimmed = text.trim();
    let (open, close) = (trimmed.chars().next()?, trimmed.chars().next_back()?);
    if !matches!((open, close), ('[', ']') | ('{', '}')) {
        return None;
    }
    let mut value = serde_norway::from_str::<serde_norway::Value>(trimmed)
        .ok()
        .filter(|value| match open {
            '[' => value.is_sequence(),
            _ => value.is_mapping(),
        })?;
    keep_scalars_as_written(&mut value, trimmed);
    Some(value)
}

/// Translates an `accountId`-style assignee/reporter input to the JSON
/// shape JIRA expects.
///
/// The empty string clears the user (Atlassian's supported `null` payload);
/// any other value is wrapped as `{"accountId": "<value>"}`. The literal
/// `-1` is preserved as `{"accountId": "-1"}`, which JIRA interprets as
/// automatic assignment.
pub fn user_field_value(raw: &str) -> serde_json::Value {
    if raw.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::json!({ "accountId": raw })
    }
}

/// Merges typed `assignee`/`reporter` parameters into a resolved JIRA fields
/// map.
///
/// Rejects collisions where the same field id has already been set
/// (typically via the `fields` escape hatch on the MCP side or `--set-field`
/// on the CLI side). `other_source_label` is interpolated into the error
/// message to identify the colliding source — for example
/// `the same key inside fields` or ``--set-field`` of the same name``.
pub fn apply_user_field_overrides(
    fields: &mut BTreeMap<String, serde_json::Value>,
    assignee: Option<&str>,
    reporter: Option<&str>,
    other_source_label: &str,
) -> Result<()> {
    if let Some(value) = assignee {
        if fields.contains_key("assignee") {
            bail!("`assignee` collides with {other_source_label}; supply only one");
        }
        fields.insert("assignee".to_string(), checked_user("assignee", value)?);
    }
    if let Some(value) = reporter {
        if fields.contains_key("reporter") {
            bail!("`reporter` collides with {other_source_label}; supply only one");
        }
        fields.insert("reporter".to_string(), checked_user("reporter", value)?);
    }
    Ok(())
}

/// Refuses typed `assignee` and `reporter` values that
/// [`apply_user_field_overrides`] would refuse, for a caller that checks its
/// input before it builds any fields, such as a dry run.
///
/// # Errors
///
/// When either is not an account ID (other than `""`, or `-1` for the
/// assignee).
pub fn check_user_overrides(assignee: Option<&str>, reporter: Option<&str>) -> Result<()> {
    if let Some(value) = assignee {
        checked_user("assignee", value)?;
    }
    if let Some(value) = reporter {
        checked_user("reporter", value)?;
    }
    Ok(())
}

/// The payload for a typed `assignee` or `reporter` value (see
/// [`user_field_value`]), refusing one that is not an account ID: only the
/// empty string, and `-1` for the assignee, are taken as they are.
fn checked_user(field: &str, value: &str) -> Result<serde_json::Value> {
    let automatic = field == "assignee" && value == "-1";
    if !value.is_empty() && !automatic && !is_account_id(value) {
        bail!(
            "{}. `jira user search` (MCP: `jira_user_search`) finds the account ID",
            not_an_account_id(&format!("`{field}`"), value)
        );
    }
    Ok(user_field_value(value))
}

/// Keys `--set-field` values by the field name or ID each was given for.
///
/// # Errors
///
/// When a name is given more than once: only one of its values could be sent
/// (issue #628). Two spellings of one field, such as its name and its ID, are
/// told apart only against a screen; see [`resolve_custom_fields`].
pub fn collect_set_fields(
    set_fields: Vec<(String, serde_norway::Value)>,
) -> Result<BTreeMap<String, serde_norway::Value>> {
    collect_field_args("--set-field", set_fields)
}

/// Keys the values of `flag` as [`collect_set_fields`] does, naming `flag`
/// where it refuses one.
fn collect_field_args(
    flag: &str,
    fields: Vec<(String, serde_norway::Value)>,
) -> Result<BTreeMap<String, serde_norway::Value>> {
    let mut collected = BTreeMap::new();
    for (name, value) in fields {
        if collected.contains_key(&name) {
            bail!("{flag} gives `{name}` more than once; give each field only once");
        }
        collected.insert(name, value);
    }
    Ok(collected)
}

/// Reads every `--set-field NAME=VALUE` argument of a command.
///
/// # Errors
///
/// As [`parse_set_field`] and [`collect_set_fields`].
pub fn parse_set_fields(inputs: &[String]) -> Result<BTreeMap<String, serde_norway::Value>> {
    parse_field_args("--set-field", inputs)
}

/// Reads every `NAME=VALUE` argument of `flag`, as [`parse_set_fields`] does,
/// naming `flag` where it refuses one.
///
/// # Errors
///
/// As [`parse_field_arg`], and when a name is given more than once.
pub fn parse_field_args(
    flag: &str,
    inputs: &[String],
) -> Result<BTreeMap<String, serde_norway::Value>> {
    let parsed = inputs
        .iter()
        .map(|input| parse_field_arg(flag, input))
        .collect::<Result<Vec<_>>>()?;
    collect_field_args(flag, parsed)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_types::{EditMetaField, EditMetaSchema};

    #[test]
    fn fields_have_namesakes_only_in_one_place() {
        let field = |id: &str, name: &str, project: Option<&str>| JiraField {
            id: id.to_string(),
            name: name.to_string(),
            custom: true,
            schema_type: None,
            schema_custom: None,
            project_id: project.map(str::to_string),
        };
        let site = [
            field("customfield_1", "Notes", None),
            field("customfield_2", "Notes", None),
            field("customfield_3", "Notes", Some("10001")),
            field("customfield_4", "Plan", Some("10001")),
            field("customfield_5", "Plan", Some("10001")),
            field("customfield_6", "Plan", Some("10002")),
            // A system field is not keyed another way, though a custom field
            // of its name is.
            field("duedate", "Due date", None),
            field("customfield_7", "Due date", None),
            field("customfield_8", "Alone", None),
        ];
        assert_eq!(
            ids_with_namesakes(&site).into_iter().collect::<Vec<_>>(),
            [
                "customfield_1",
                "customfield_2",
                "customfield_4",
                "customfield_5",
                "customfield_7"
            ]
        );
    }

    #[test]
    fn a_custom_field_id_is_its_prefix_and_digits() {
        assert!(is_custom_field_id("customfield_10088"));
        for other in ["customfield_", "customfield_1a", "duedate", "Notes", ""] {
            assert!(!is_custom_field_id(other), "{other}");
        }
    }

    fn meta(entries: &[(&str, &str, &str, Option<&str>)]) -> EditMeta {
        let mut fields = BTreeMap::new();
        for (id, name, kind, custom) in entries {
            fields.insert(
                (*id).to_string(),
                EditMetaField {
                    name: (*name).to_string(),
                    schema: EditMetaSchema {
                        kind: (*kind).to_string(),
                        custom: custom.map(str::to_string),
                        ..EditMetaSchema::default()
                    },
                    allowed_values: Vec::new(),
                    allowed_options: Vec::new(),
                    cascading_options: Vec::new(),
                    required: false,
                    has_default: false,
                },
            );
        }
        EditMeta { fields }
    }

    /// Builds a single-field [`EditMeta`] from a full [`EditMetaSchema`], for
    /// tests exercising `items`/`system` dispatch.
    fn meta_with_schema(id: &str, name: &str, schema: EditMetaSchema) -> EditMeta {
        let mut fields = BTreeMap::new();
        fields.insert(
            id.to_string(),
            EditMetaField {
                name: name.to_string(),
                schema,
                allowed_values: Vec::new(),
                allowed_options: Vec::new(),
                cascading_options: Vec::new(),
                required: false,
                has_default: false,
            },
        );
        EditMeta { fields }
    }

    /// Builds a single-field [`EditMeta`] for an option-like field that
    /// enumerates `allowedValues`.
    fn meta_with_allowed(id: &str, name: &str, kind: &str, allowed: &[&str]) -> EditMeta {
        let mut fields = BTreeMap::new();
        fields.insert(
            id.to_string(),
            EditMetaField {
                name: name.to_string(),
                schema: EditMetaSchema {
                    kind: kind.to_string(),
                    ..EditMetaSchema::default()
                },
                allowed_values: allowed.iter().map(|v| (*v).to_string()).collect(),
                allowed_options: Vec::new(),
                cascading_options: Vec::new(),
                required: false,
                has_default: false,
            },
        );
        EditMeta { fields }
    }

    // ── the issue type and the parent (issues #654 and #657) ──

    #[test]
    fn an_issue_type_given_as_a_field_says_how_to_set_it() {
        let meta = meta(&[("issuetype", "Issue Type", "issuetype", None)]);
        let scalars = BTreeMap::from([("Issue Type".to_string(), "Task".into())]);
        let err = format!(
            "{:#}",
            resolve_custom_fields(&scalars, &[], &meta).unwrap_err()
        );
        assert!(
            err.starts_with("Failed to convert field 'Issue Type' (issuetype) to API value"),
            "{err}"
        );
        assert!(err.contains("jira move"), "{err}");
    }

    #[test]
    fn a_parent_url_is_refused_in_each_shape() {
        let meta = meta_with_schema(
            "parent",
            "Parent",
            EditMetaSchema {
                kind: "issuelink".to_string(),
                system: Some("parent".to_string()),
                ..EditMetaSchema::default()
            },
        );
        let url = "https://example.atlassian.net/browse/PROJ-1";
        for value in [url.to_string(), format!("{{key: \"{url}\"}}")] {
            let scalars = BTreeMap::from([("parent".to_string(), value.as_str().into())]);
            let err = format!(
                "{:#}",
                resolve_custom_fields(&scalars, &[], &meta).unwrap_err()
            );
            assert!(
                err.contains("`parent` takes an issue key, not a URL"),
                "{value}: {err}"
            );
        }
    }

    // ── accepts_document_value ────────────────────────────────

    /// Every type the check accepts must be one the resolver can build.
    #[test]
    fn accepts_document_value_matches_the_resolver() {
        for (kind, items, custom, accepted) in [
            ("option", None, None, true),
            ("option-with-child", None, None, true),
            ("string", None, None, true),
            ("number", None, None, true),
            ("date", None, None, true),
            ("datetime", None, None, true),
            ("issuelink", None, None, true),
            ("version", None, None, true),
            ("timetracking", None, None, true),
            ("array", None, None, true),
            ("array", Some("string"), None, true),
            ("array", Some("component"), None, true),
            ("array", Some("json"), Some(SPRINT_CUSTOM_TYPE), true),
            ("array", Some("attachment"), None, false),
            ("array", Some("json"), None, false),
            ("comments-page", None, None, false),
            ("user", None, None, false),
            ("any", None, None, false),
        ] {
            let schema = EditMetaSchema {
                kind: kind.to_string(),
                items: items.map(str::to_string),
                custom: custom.map(str::to_string),
                ..EditMetaSchema::default()
            };
            let editmeta = meta_with_schema("f", "F", schema);
            let field = &editmeta.fields["f"];
            assert_eq!(
                accepts_document_value(field),
                accepted,
                "{kind} {items:?} {custom:?}"
            );
            if accepted {
                let value = match kind {
                    "number" => serde_norway::Value::Number(1.into()),
                    "date" => serde_norway::Value::String("2026-12-24".to_string()),
                    "datetime" => serde_norway::Value::String("2026-12-24T10:00Z".to_string()),
                    "version" => serde_norway::Value::String("10000".to_string()),
                    "timetracking" => {
                        serde_norway::Value::String("{originalEstimate: 2h}".to_string())
                    }
                    _ if custom == Some(SPRINT_CUSTOM_TYPE) => {
                        serde_norway::Value::Number(42.into())
                    }
                    // This screen lists no components, so only an ID names one.
                    _ if items == Some("component") => {
                        serde_norway::Value::String("10000".to_string())
                    }
                    _ => serde_norway::Value::String("PROJ-1".to_string()),
                };
                scalar_to_api_value(&value, field, "f", JiraUserId::AccountId).unwrap();
            }
        }
    }

    // ── user_field_value ──────────────────────────────────────

    #[test]
    fn user_field_value_empty_string_is_null() {
        assert_eq!(user_field_value(""), serde_json::Value::Null);
    }

    #[test]
    fn user_field_value_account_id_wrapped() {
        assert_eq!(
            user_field_value("abc123"),
            serde_json::json!({"accountId": "abc123"})
        );
    }

    #[test]
    fn user_field_value_dash_one_preserves_auto_assign() {
        assert_eq!(
            user_field_value("-1"),
            serde_json::json!({"accountId": "-1"})
        );
    }

    // ── apply_user_field_overrides ────────────────────────────

    #[test]
    fn apply_user_field_overrides_inserts_assignee_and_reporter() {
        let mut fields = BTreeMap::new();
        apply_user_field_overrides(
            &mut fields,
            Some("0000000000000000000000a1"),
            Some("0000000000000000000000e1"),
            "ignored",
        )
        .unwrap();
        assert_eq!(
            fields.get("assignee"),
            Some(&serde_json::json!({"accountId": "0000000000000000000000a1"}))
        );
        assert_eq!(
            fields.get("reporter"),
            Some(&serde_json::json!({"accountId": "0000000000000000000000e1"}))
        );
    }

    #[test]
    fn apply_user_field_overrides_refuses_what_is_not_an_account_id() {
        // The empty string clears either; `-1` is the assignee's automatic
        // assignment, and nothing else is taken as it is (issue #384).
        let mut fields = BTreeMap::new();
        apply_user_field_overrides(&mut fields, Some("-1"), Some(""), "ignored").unwrap();
        assert_eq!(fields["assignee"], serde_json::json!({"accountId": "-1"}));
        assert_eq!(fields["reporter"], serde_json::Value::Null);
        for (assignee, reporter, field, given) in [
            (Some("Alice Smith"), None, "assignee", "Alice Smith"),
            (Some("carol2"), None, "assignee", "carol2"),
            (None, Some("-1"), "reporter", "-1"),
            (None, Some("R2-D2"), "reporter", "R2-D2"),
        ] {
            let mut fields = BTreeMap::new();
            let err = apply_user_field_overrides(&mut fields, assignee, reporter, "ignored")
                .unwrap_err()
                .to_string();
            assert_eq!(
                err,
                format!(
                    "`{field}` {given:?} is not an account ID: {ACCOUNT_ID_FORMS}. `jira user \
                     search` (MCP: `jira_user_search`) finds the account ID"
                )
            );
            assert!(fields.is_empty(), "{field}");
        }
    }

    #[test]
    fn apply_user_field_overrides_skips_none() {
        let mut fields = BTreeMap::new();
        apply_user_field_overrides(&mut fields, None, None, "ignored").unwrap();
        assert!(fields.is_empty());
    }

    #[test]
    fn apply_user_field_overrides_empty_string_clears() {
        let mut fields = BTreeMap::new();
        apply_user_field_overrides(&mut fields, Some(""), None, "ignored").unwrap();
        assert_eq!(fields.get("assignee"), Some(&serde_json::Value::Null));
    }

    #[test]
    fn apply_user_field_overrides_assignee_collision_errors() {
        let mut fields = BTreeMap::new();
        fields.insert(
            "assignee".to_string(),
            serde_json::json!({"accountId": "existing"}),
        );
        let err = apply_user_field_overrides(&mut fields, Some("new"), None, "the test source")
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("assignee"));
        assert!(msg.contains("the test source"));
    }

    #[test]
    fn apply_user_field_overrides_reporter_collision_errors() {
        let mut fields = BTreeMap::new();
        fields.insert(
            "reporter".to_string(),
            serde_json::json!({"accountId": "existing"}),
        );
        let err = apply_user_field_overrides(&mut fields, None, Some("new"), "the test source")
            .unwrap_err();
        assert!(err.to_string().contains("reporter"));
    }

    #[test]
    fn scalar_option_field_wraps_in_value_object() {
        let editmeta = meta(&[(
            "customfield_10001",
            "Planned / Unplanned Work",
            "option",
            Some("com.atlassian.jira.plugin.system.customfieldtypes:select"),
        )]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Planned / Unplanned Work".to_string(),
            serde_norway::Value::String("Unplanned".to_string()),
        );
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(
            out.get("customfield_10001").unwrap(),
            &serde_json::json!({ "value": "Unplanned" })
        );
    }

    #[test]
    fn scalar_radiobutton_wraps_in_value_object() {
        let editmeta = meta(&[(
            "customfield_10002",
            "Risk",
            "string",
            Some("com.atlassian.jira.plugin.system.customfieldtypes:radiobuttons"),
        )]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Risk".to_string(),
            serde_norway::Value::String("High".to_string()),
        );
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(
            out.get("customfield_10002").unwrap(),
            &serde_json::json!({ "value": "High" })
        );
    }

    #[test]
    fn scalar_number_field_passes_through() {
        let editmeta = meta(&[(
            "customfield_10003",
            "Story points",
            "number",
            Some("com.atlassian.jira.plugin.system.customfieldtypes:float"),
        )]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Story points".to_string(),
            serde_norway::Value::Number(8.into()),
        );
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(out.get("customfield_10003").unwrap(), &serde_json::json!(8));
    }

    #[test]
    fn scalar_array_option_field_wraps_each_item() {
        let editmeta = meta(&[("customfield_10004", "Components", "array", None)]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Components".to_string(),
            serde_norway::Value::Sequence(vec![
                serde_norway::Value::String("backend".to_string()),
                serde_norway::Value::String("auth".to_string()),
            ]),
        );
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(
            out.get("customfield_10004").unwrap(),
            &serde_json::json!([{"value": "backend"}, {"value": "auth"}])
        );
    }

    #[test]
    fn scalar_string_array_field_emits_plain_strings() {
        // Issue #1157: labels (system field, items: string) must go on the
        // wire as bare strings, not option objects.
        let editmeta = meta_with_schema(
            "labels",
            "Labels",
            EditMetaSchema {
                kind: "array".to_string(),
                items: Some("string".to_string()),
                system: Some("labels".to_string()),
                ..EditMetaSchema::default()
            },
        );
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Labels".to_string(),
            serde_norway::Value::Sequence(vec![
                serde_norway::Value::String("lock-state-v2".to_string()),
                serde_norway::Value::String("phase-1".to_string()),
            ]),
        );
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(
            out.get("labels").unwrap(),
            &serde_json::json!(["lock-state-v2", "phase-1"])
        );
    }

    #[test]
    fn scalar_custom_labels_field_emits_plain_strings() {
        let editmeta = meta_with_schema(
            "customfield_10050",
            "Team Tags",
            EditMetaSchema {
                kind: "array".to_string(),
                custom: Some(
                    "com.atlassian.jira.plugin.system.customfieldtypes:labels".to_string(),
                ),
                items: Some("string".to_string()),
                ..EditMetaSchema::default()
            },
        );
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Team Tags".to_string(),
            serde_norway::Value::Sequence(vec![serde_norway::Value::String("infra".to_string())]),
        );
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(
            out.get("customfield_10050").unwrap(),
            &serde_json::json!(["infra"])
        );
    }

    #[test]
    fn scalar_component_array_field_sends_the_ids_of_the_named_components() {
        let editmeta = components_meta(&[("20", "backend"), ("21", "auth")]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Components".to_string(),
            serde_norway::Value::Sequence(vec![
                serde_norway::Value::String("backend".to_string()),
                serde_norway::Value::String("auth".to_string()),
            ]),
        );
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(
            out.get("components").unwrap(),
            &serde_json::json!([{"id": "20"}, {"id": "21"}])
        );
    }

    /// A screen with the `Components` field offering `components` as
    /// `(id, name)`.
    fn components_meta(components: &[(&str, &str)]) -> EditMeta {
        let meta = meta_with_schema(
            "components",
            "Components",
            EditMetaSchema {
                kind: "array".to_string(),
                items: Some("component".to_string()),
                system: Some("components".to_string()),
                ..EditMetaSchema::default()
            },
        );
        offering(meta, "components", components)
    }

    /// `meta` with field `id` offering `options` as `(id, name)`.
    fn offering(mut meta: EditMeta, id: &str, options: &[(&str, &str)]) -> EditMeta {
        let field = meta.fields.get_mut(id).unwrap();
        field.allowed_values = options
            .iter()
            .map(|(_, name)| (*name).to_string())
            .collect();
        field.allowed_options = options
            .iter()
            .map(|(id, name)| BulkFieldOption {
                id: (*id).to_string(),
                name: (*name).to_string(),
            })
            .collect();
        meta
    }

    fn labels_meta() -> EditMeta {
        meta_with_schema(
            "labels",
            "Labels",
            EditMetaSchema {
                kind: "array".to_string(),
                items: Some("string".to_string()),
                system: Some("labels".to_string()),
                ..EditMetaSchema::default()
            },
        )
    }

    #[test]
    fn comma_separated_string_array_field_splits_elements() {
        // Issue #1172: `Labels=a,b,c` splits into the same payload as
        // `Labels=[a, b, c]`.
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Labels".to_string(),
            serde_norway::Value::String("a,b,c".to_string()),
        );
        let out = resolve_custom_fields(&scalars, &[], &labels_meta()).unwrap();
        assert_eq!(
            out.get("labels").unwrap(),
            &serde_json::json!(["a", "b", "c"])
        );
    }

    #[test]
    fn comma_separated_option_array_field_wraps_each_value() {
        let editmeta = meta(&[("customfield_10004", "Components", "array", None)]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Components".to_string(),
            serde_norway::Value::String("backend,auth".to_string()),
        );
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(
            out.get("customfield_10004").unwrap(),
            &serde_json::json!([{"value": "backend"}, {"value": "auth"}])
        );
    }

    #[test]
    fn comma_separated_component_array_field_sends_ids() {
        let editmeta = components_meta(&[("20", "backend"), ("21", "auth")]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Components".to_string(),
            serde_norway::Value::String("backend,auth".to_string()),
        );
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(
            out.get("components").unwrap(),
            &serde_json::json!([{"id": "20"}, {"id": "21"}])
        );
    }

    #[test]
    fn comma_split_trims_whitespace_and_drops_empty_elements() {
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Labels".to_string(),
            serde_norway::Value::String(" a , , b ,".to_string()),
        );
        let out = resolve_custom_fields(&scalars, &[], &labels_meta()).unwrap();
        assert_eq!(out.get("labels").unwrap(), &serde_json::json!(["a", "b"]));
    }

    #[test]
    fn comma_split_elements_validate_against_allowed_values() {
        let editmeta = meta_with_allowed("customfield_10004", "Components", "array", &["x", "y"]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Components".to_string(),
            serde_norway::Value::String("x,z".to_string()),
        );
        let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
        assert!(format!("{err:#}").contains("not an allowed option"));
    }

    #[test]
    fn array_field_number_scalar_becomes_single_element() {
        let mut scalars = BTreeMap::new();
        scalars.insert("Labels".to_string(), serde_norway::Value::from(5));
        let out = resolve_custom_fields(&scalars, &[], &labels_meta()).unwrap();
        assert_eq!(out.get("labels").unwrap(), &serde_json::json!(["5"]));
    }

    #[test]
    fn array_field_empty_string_sends_empty_array() {
        // `Labels=""` (and all-comma inputs) drop every empty element and
        // replace the field with an empty array — i.e. clear it.
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Labels".to_string(),
            serde_norway::Value::String(String::new()),
        );
        let out = resolve_custom_fields(&scalars, &[], &labels_meta()).unwrap();
        assert_eq!(out.get("labels").unwrap(), &serde_json::json!([]));
    }

    #[test]
    fn sequence_element_containing_comma_is_not_split() {
        // `Labels=["a,b"]` is the escape hatch for a literal comma inside
        // one element; sequence elements must never be split.
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Labels".to_string(),
            serde_norway::Value::Sequence(vec![serde_norway::Value::String("a,b".to_string())]),
        );
        let out = resolve_custom_fields(&scalars, &[], &labels_meta()).unwrap();
        assert_eq!(out.get("labels").unwrap(), &serde_json::json!(["a,b"]));
    }

    #[test]
    fn scalar_issuelink_field_wraps_key() {
        // Issue #1157: Parent (schema type issuelink) accepts an issue key
        // string and becomes `{"key": ...}` on the wire.
        let editmeta = meta(&[("parent", "Parent", "issuelink", None)]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Parent".to_string(),
            serde_norway::Value::String("PROJ-123".to_string()),
        );
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(
            out.get("parent").unwrap(),
            &serde_json::json!({"key": "PROJ-123"})
        );
    }

    #[test]
    fn scalar_issuelink_field_passes_through_mapping() {
        let editmeta = meta(&[("parent", "Parent", "issuelink", None)]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Parent".to_string(),
            serde_norway::from_str("id: '10042'").unwrap(),
        );
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(
            out.get("parent").unwrap(),
            &serde_json::json!({"id": "10042"})
        );
    }

    #[test]
    fn scalar_issuelink_field_sends_the_key_of_a_whole_issue_object() {
        // Issue #142: an older read wrote the whole issue object. Its `id`
        // still names the old parent after the key is edited, so only the key
        // is sent.
        let editmeta = meta(&[("parent", "Parent", "issuelink", None)]);
        let object = "fields: {summary: Old epic}\nid: '10043'\nkey: PROJ-38\n\
                      self: https://example.atlassian.net/rest/api/3/issue/10043\n";
        for value in [
            serde_norway::from_str(object).unwrap(),
            serde_norway::Value::String("{id: '10043', key: PROJ-38}".to_string()),
        ] {
            let scalars = BTreeMap::from([("Parent".to_string(), value)]);
            let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
            assert_eq!(out["parent"], serde_json::json!({"key": "PROJ-38"}));
        }
    }

    #[test]
    fn scalar_issuelink_field_rejects_a_mapping_without_key_or_lone_id() {
        let editmeta = meta(&[("parent", "Parent", "issuelink", None)]);
        for yaml in [
            "summary: Epic",
            "id: '10043'\nself: https://example.atlassian.net/x",
        ] {
            let scalars =
                BTreeMap::from([("Parent".to_string(), serde_norway::from_str(yaml).unwrap())]);
            let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
            assert!(
                format!("{err:#}").contains("expected an issue key"),
                "{err:#}"
            );
        }
    }

    #[test]
    fn scalar_issuelink_field_takes_a_numeric_id() {
        let editmeta = meta(&[("parent", "Parent", "issuelink", None)]);
        let scalars = BTreeMap::from([(
            "Parent".to_string(),
            serde_norway::from_str("id: 10042").unwrap(),
        )]);
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(out["parent"], serde_json::json!({"id": "10042"}));
    }

    #[test]
    fn scalar_issuelink_field_rejects_non_string() {
        let editmeta = meta(&[("parent", "Parent", "issuelink", None)]);
        let mut scalars = BTreeMap::new();
        scalars.insert("Parent".to_string(), serde_norway::Value::Number(7.into()));
        let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
        assert!(format!("{err:#}").contains("expected an issue key string"));
    }

    #[test]
    fn system_field_id_resolves_without_customfield_prefix() {
        // Issue #1157: `labels` (a system field id) must resolve by id even
        // though it does not start with `customfield_`.
        let editmeta = meta_with_schema(
            "labels",
            "Labels",
            EditMetaSchema {
                kind: "array".to_string(),
                items: Some("string".to_string()),
                system: Some("labels".to_string()),
                ..EditMetaSchema::default()
            },
        );
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "labels".to_string(),
            serde_norway::Value::Sequence(vec![serde_norway::Value::String("a".to_string())]),
        );
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(out.get("labels").unwrap(), &serde_json::json!(["a"]));
    }

    #[test]
    fn scalar_string_to_system_description_converts_jfm_to_adf() {
        let editmeta = meta_with_schema(
            "description",
            "Description",
            EditMetaSchema {
                kind: "string".to_string(),
                system: Some("description".to_string()),
                ..EditMetaSchema::default()
            },
        );
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Description".to_string(),
            serde_norway::Value::String("A paragraph.".to_string()),
        );
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        let value = out.get("description").unwrap();
        assert_eq!(value["type"], "doc");
        assert_eq!(value["version"], 1);
    }

    #[test]
    fn rich_text_field_accepts_explicit_adf_mapping() {
        // Issue #1157: a raw ADF document (mapping with `type: doc`) is
        // validated and forwarded as-is, bypassing JFM conversion.
        let editmeta = meta(&[(
            "customfield_10088",
            "Acceptance Criteria",
            "string",
            Some(CUSTOM_TEXTAREA),
        )]);
        let adf_yaml: serde_norway::Value = serde_norway::from_str(
            r"
type: doc
version: 1
content:
  - type: paragraph
    content:
      - type: text
        text: hand-built
",
        )
        .unwrap();
        let mut scalars = BTreeMap::new();
        scalars.insert("Acceptance Criteria".to_string(), adf_yaml);
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        let value = out.get("customfield_10088").unwrap();
        assert_eq!(value["type"], "doc");
        assert_eq!(value["content"][0]["content"][0]["text"], "hand-built");
    }

    #[test]
    fn rich_text_field_rejects_mapping_without_doc_type() {
        let editmeta = meta(&[(
            "customfield_10088",
            "Acceptance Criteria",
            "string",
            Some(CUSTOM_TEXTAREA),
        )]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Acceptance Criteria".to_string(),
            serde_norway::from_str("some: mapping").unwrap(),
        );
        let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
        assert!(format!("{err:#}").contains("must be a raw ADF document with `type: doc`"));
    }

    #[test]
    fn rich_text_field_rejects_malformed_adf_document() {
        // `type: doc` but not deserializable as an ADF document (content
        // must be a sequence of nodes).
        let editmeta = meta(&[(
            "customfield_10088",
            "Acceptance Criteria",
            "string",
            Some(CUSTOM_TEXTAREA),
        )]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Acceptance Criteria".to_string(),
            serde_norway::from_str("{type: doc, version: 1, content: nope}").unwrap(),
        );
        let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
        assert!(
            format!("{err:#}").contains("is not a valid ADF document"),
            "got: {err:#}"
        );
    }

    #[test]
    fn rich_text_field_rejects_adf_mapping_with_invalid_nesting() {
        let editmeta = meta(&[(
            "customfield_10088",
            "Acceptance Criteria",
            "string",
            Some(CUSTOM_TEXTAREA),
        )]);
        let adf_yaml: serde_norway::Value = serde_norway::from_str(
            r"
type: doc
version: 1
content:
  - type: panel
    attrs:
      panelType: info
    content:
      - type: expand
        attrs:
          title: x
        content:
          - type: paragraph
            content:
              - type: text
                text: body
",
        )
        .unwrap();
        let mut scalars = BTreeMap::new();
        scalars.insert("Acceptance Criteria".to_string(), adf_yaml);
        let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("ADF nesting validation"), "got: {msg}");
    }

    #[test]
    fn scalar_string_to_rich_text_field_converts_jfm_to_adf() {
        // Issue #866: a string scalar targeting a textarea custom field is
        // treated as JFM markdown and converted to ADF.
        let editmeta = meta(&[(
            "customfield_10088",
            "Acceptance Criteria",
            "string",
            Some(CUSTOM_TEXTAREA),
        )]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Acceptance Criteria".to_string(),
            serde_norway::Value::String("- one\n- two".to_string()),
        );
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        let value = out.get("customfield_10088").unwrap();
        assert_eq!(value["type"], "doc");
        assert_eq!(value["version"], 1);
        assert!(value["content"].is_array());
    }

    #[test]
    fn scalar_empty_string_to_rich_text_field_clears() {
        let editmeta = meta(&[(
            "customfield_10088",
            "Acceptance Criteria",
            "string",
            Some(CUSTOM_TEXTAREA),
        )]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Acceptance Criteria".to_string(),
            serde_norway::Value::String(String::new()),
        );
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(
            out.get("customfield_10088").unwrap(),
            &serde_json::Value::Null
        );
    }

    #[test]
    fn scalar_yaml_null_to_rich_text_field_clears() {
        // Distinct from the empty-string case: the CLI's `--set-field Name=`
        // parses the empty RHS as YAML null (not a string), so this arm
        // covers the production code path callers actually traverse to
        // clear a rich-text field from the command line.
        let editmeta = meta(&[(
            "customfield_10088",
            "Acceptance Criteria",
            "string",
            Some(CUSTOM_TEXTAREA),
        )]);
        let mut scalars = BTreeMap::new();
        scalars.insert("Acceptance Criteria".to_string(), serde_norway::Value::Null);
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(
            out.get("customfield_10088").unwrap(),
            &serde_json::Value::Null
        );
    }

    #[test]
    fn scalar_non_string_to_rich_text_field_errors() {
        // Non-string scalars (numbers, bools, mappings, sequences) targeting
        // a rich-text field still need a body section / JFM string.
        let editmeta = meta(&[(
            "customfield_10088",
            "Acceptance Criteria",
            "string",
            Some(CUSTOM_TEXTAREA),
        )]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Acceptance Criteria".to_string(),
            serde_norway::Value::Number(42.into()),
        );
        let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("rich-text field"), "got: {msg}");
        assert!(msg.contains("JFM markdown"), "got: {msg}");
    }

    #[test]
    fn scalar_string_with_invalid_adf_nesting_to_rich_text_field_errors() {
        let editmeta = meta(&[(
            "customfield_10088",
            "Acceptance Criteria",
            "string",
            Some(CUSTOM_TEXTAREA),
        )]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Acceptance Criteria".to_string(),
            serde_norway::Value::String(
                ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::".to_string(),
            ),
        );
        let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("Acceptance Criteria"));
        assert!(msg.contains("ADF nesting validation"));
        assert!(msg.contains("`expand` cannot be a child of `panel`"));
    }

    #[test]
    fn a_rich_text_value_with_a_mark_jira_refuses_is_refused() {
        let editmeta = meta(&[(
            "customfield_10088",
            "Acceptance Criteria",
            "string",
            Some(CUSTOM_TEXTAREA),
        )]);
        let wide = "***\n{breakout=wide}\n";
        let raw = "{type: doc, version: 1, content: [{type: rule, marks: \
                   [{type: breakout, attrs: {mode: wide}}]}]}";
        let section = [CustomFieldSection {
            name: "Acceptance Criteria".to_string(),
            id: "customfield_10088".to_string(),
            body: wide.to_string(),
        }];
        let scalar = |value: &str| {
            BTreeMap::from([(
                "Acceptance Criteria".to_string(),
                serde_norway::Value::String(value.to_string()),
            )])
        };
        let mut passed_through = BTreeMap::from([(
            "customfield_10088".to_string(),
            serde_json::Value::String(wide.to_string()),
        )]);
        for err in [
            resolve_custom_fields(&scalar(wide), &[], &editmeta).unwrap_err(),
            resolve_custom_fields(&scalar(raw), &[], &editmeta).unwrap_err(),
            resolve_custom_fields(&BTreeMap::new(), &section, &editmeta).unwrap_err(),
            convert_textarea_string_values(&mut passed_through, &editmeta).unwrap_err(),
        ] {
            let message = format!("{err:#}");
            assert!(
                message.starts_with(
                    "Field 'Acceptance Criteria' (customfield_10088) cannot be sent: Jira refuses"
                ),
                "{message}"
            );
        }
    }

    #[test]
    fn rich_text_section_becomes_adf_payload() {
        let editmeta = meta(&[(
            "customfield_10088",
            "Acceptance Criteria",
            "string",
            Some(CUSTOM_TEXTAREA),
        )]);
        let sections = [CustomFieldSection {
            name: "Acceptance Criteria".to_string(),
            id: "customfield_10088".to_string(),
            body: "- Item one\n- Item two".to_string(),
        }];
        let out = resolve_custom_fields(&BTreeMap::new(), &sections, &editmeta).unwrap();
        let value = out.get("customfield_10088").unwrap();
        assert_eq!(value["type"], "doc");
        assert_eq!(value["version"], 1);
        assert!(value["content"].is_array());
    }

    #[test]
    fn rich_text_section_with_invalid_adf_nesting_errors() {
        // Issue #714: a section whose body produces ADF that violates
        // Confluence's nesting constraints (here panel→expand) must be
        // rejected with the validation context, not silently included in the
        // payload.
        let editmeta = meta(&[(
            "customfield_10088",
            "Acceptance Criteria",
            "string",
            Some(CUSTOM_TEXTAREA),
        )]);
        let sections = [CustomFieldSection {
            name: "Acceptance Criteria".to_string(),
            id: "customfield_10088".to_string(),
            body: ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::".to_string(),
        }];
        let err = resolve_custom_fields(&BTreeMap::new(), &sections, &editmeta).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("Acceptance Criteria"));
        assert!(msg.contains("ADF nesting validation"));
        assert!(msg.contains("`expand` cannot be a child of `panel`"));
    }

    #[test]
    fn section_pointing_at_non_rich_text_field_errors() {
        let editmeta = meta(&[("customfield_10001", "Priority Flag", "option", None)]);
        let sections = [CustomFieldSection {
            name: "Priority Flag".to_string(),
            id: "customfield_10001".to_string(),
            body: "Some text".to_string(),
        }];
        let err = resolve_custom_fields(&BTreeMap::new(), &sections, &editmeta).unwrap_err();
        assert!(err.to_string().contains("not a rich-text field"));
    }

    #[test]
    fn unknown_field_name_errors_with_suggestions() {
        let editmeta = meta(&[
            ("customfield_1", "Alpha", "string", None),
            ("customfield_2", "Beta", "string", None),
        ]);
        let mut scalars = BTreeMap::new();
        scalars.insert("Gamma".to_string(), serde_norway::Value::from("x"));
        let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Unknown custom field 'Gamma'"));
        assert!(msg.contains("Alpha"));
        assert!(msg.contains("Beta"));
    }

    #[test]
    fn unknown_field_names_the_screen_its_caller_gives() {
        let editmeta = meta(&[("customfield_1", "Alpha", "string", None)]);
        let scalars = BTreeMap::from([("Gamma".to_string(), serde_norway::Value::from("x"))]);
        let unknown = || resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
        let list = "\n  customfield_1  Alpha";
        assert_eq!(
            unknown().to_string(),
            format!("Unknown custom field 'Gamma'. Fields on this screen:{list}")
        );
        assert_eq!(
            on_edit_screen(unknown()).to_string(),
            format!("Unknown custom field 'Gamma'. Fields on the edit screen:{list}")
        );
        assert_eq!(
            on_create_screen(unknown()).to_string(),
            format!("Unknown custom field 'Gamma'. Fields on the create screen:{list}")
        );
    }

    #[test]
    fn unknown_field_on_an_empty_screen_says_there_are_none() {
        let scalars = BTreeMap::from([("Gamma".to_string(), serde_norway::Value::from("x"))]);
        let err = resolve_custom_fields(&scalars, &[], &EditMeta::default()).unwrap_err();
        assert_eq!(
            on_edit_screen(err).to_string(),
            "Unknown custom field 'Gamma'. There are no fields on the edit screen."
        );
    }

    #[test]
    fn a_system_field_the_screen_lacks_is_not_called_unknown() {
        let editmeta = meta(&[("customfield_1", "Alpha", "string", None)]);
        for (key, id) in [
            ("Fix versions", "fixVersions"),
            ("fix version/s", "fixVersions"),
            ("fixVersions", "fixVersions"),
            ("Affects versions", "versions"),
            ("Due date", "duedate"),
        ] {
            let scalars = BTreeMap::from([(key.to_string(), serde_norway::Value::from("x"))]);
            let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
            assert_eq!(
                on_edit_screen(err).to_string(),
                format!(
                    "The system field '{key}' (`{id}`) is not on the edit screen. Fields on \
                     the edit screen:\n  customfield_1  Alpha"
                )
            );
        }
        let scalars = BTreeMap::from([("Priority".to_string(), serde_norway::Value::from("x"))]);
        let err = resolve_custom_fields(&scalars, &[], &EditMeta::default()).unwrap_err();
        assert_eq!(
            on_create_screen(err).to_string(),
            "The system field 'Priority' (`priority`) is not on the create screen. There are no \
             fields on the create screen."
        );
    }

    /// A screen that has the field under that name in another case is a
    /// matter of spelling, not of the screen.
    #[test]
    fn a_system_field_name_in_the_wrong_case_is_still_unknown() {
        let editmeta = meta(&[("fixVersions", "Fix versions", "array", None)]);
        for key in ["fix versions", "FIXVERSIONS"] {
            let scalars = BTreeMap::from([(key.to_string(), serde_norway::Value::from("x"))]);
            let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
            let message = err.to_string();
            assert!(
                message.starts_with(&format!("Unknown custom field '{key}'.")),
                "{message}"
            );
        }
    }

    #[test]
    fn naming_the_screen_leaves_other_errors_alone() {
        let err = on_create_screen(anyhow!("something else"));
        assert_eq!(err.to_string(), "something else");
    }

    #[test]
    fn field_id_bypasses_name_lookup() {
        let editmeta = meta(&[(
            "customfield_10001",
            "Planned / Unplanned Work",
            "option",
            None,
        )]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "customfield_10001".to_string(),
            serde_norway::Value::String("Unplanned".to_string()),
        );
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(
            out.get("customfield_10001").unwrap(),
            &serde_json::json!({ "value": "Unplanned" })
        );
    }

    #[test]
    fn ambiguous_field_name_errors_listing_ids() {
        let editmeta = meta(&[
            ("customfield_1", "Duplicate", "string", None),
            ("customfield_2", "Duplicate", "string", None),
        ]);
        let mut scalars = BTreeMap::new();
        scalars.insert("Duplicate".to_string(), serde_norway::Value::from("x"));
        let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Ambiguous"));
        assert!(msg.contains("customfield_1"));
        assert!(msg.contains("customfield_2"));
    }

    #[test]
    fn array_field_scalar_without_comma_becomes_single_element() {
        let editmeta = meta(&[("customfield_10004", "Components", "array", None)]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Components".to_string(),
            serde_norway::Value::String("solo".to_string()),
        );
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(
            out.get("customfield_10004").unwrap(),
            &serde_json::json!([{"value": "solo"}])
        );
    }

    #[test]
    fn array_field_rejects_mapping_value() {
        let editmeta = meta(&[("customfield_10004", "Components", "array", None)]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Components".to_string(),
            serde_norway::Value::Mapping(serde_norway::Mapping::new()),
        );
        let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("expected a sequence"));
        assert!(msg.contains("comma-separated"));
    }

    #[test]
    fn array_element_must_be_scalar_string() {
        let editmeta = meta(&[("customfield_10004", "Components", "array", None)]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Components".to_string(),
            serde_norway::Value::Sequence(vec![serde_norway::Value::Sequence(vec![
                serde_norway::Value::String("nested".to_string()),
            ])]),
        );
        let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
        assert!(format!("{err:#}").contains("expected a scalar string value"));
    }

    #[test]
    fn unsupported_schema_type_errors_with_field_name() {
        let editmeta = meta(&[("customfield_20000", "Reporter", "user", None)]);
        let mut scalars = BTreeMap::new();
        scalars.insert("Reporter".to_string(), serde_norway::Value::from("alice"));
        let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("Unsupported field type 'user'"));
        assert!(msg.contains("Reporter"));
        assert!(msg.contains("`--reporter`"), "{msg}");
        assert!(
            msg.contains("`jira_write`'s `assignee` or `reporter`"),
            "{msg}"
        );
        assert!(msg.contains("`reporter_account_id`"), "{msg}");
    }

    #[test]
    fn another_unsupported_type_lists_what_can_be_set() {
        let editmeta = meta(&[("customfield_20001", "Team", "team", None)]);
        let scalars = BTreeMap::from([("Team".to_string(), serde_norway::Value::from("Alpha"))]);
        let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("Unsupported field type 'team' for 'Team'"),
            "{msg}"
        );
        assert!(msg.contains("user (by account ID)"), "{msg}");
        assert!(msg.contains("cascading select"), "{msg}");
        assert!(msg.contains("time tracking"), "{msg}");
        assert!(msg.contains("sprint (by numeric ID)"), "{msg}");
    }

    #[test]
    fn option_field_accepts_bool_and_number_scalars() {
        let editmeta = meta(&[
            (
                "customfield_bool",
                "Toggle",
                "option",
                Some("com.atlassian.jira.plugin.system.customfieldtypes:select"),
            ),
            (
                "customfield_num",
                "Number choice",
                "option",
                Some("com.atlassian.jira.plugin.system.customfieldtypes:select"),
            ),
        ]);
        let mut scalars = BTreeMap::new();
        scalars.insert("Toggle".to_string(), serde_norway::Value::Bool(true));
        scalars.insert(
            "Number choice".to_string(),
            serde_norway::Value::Number(3.into()),
        );
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(
            out.get("customfield_bool").unwrap(),
            &serde_json::json!({"value": "true"})
        );
        assert_eq!(
            out.get("customfield_num").unwrap(),
            &serde_json::json!({"value": "3"})
        );
    }

    #[test]
    fn option_value_matching_allowed_values_passes() {
        let editmeta = meta_with_allowed(
            "customfield_10089",
            "Work Attribution",
            "option",
            &["Planned", "Unplanned"],
        );
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Work Attribution".to_string(),
            serde_norway::Value::String("Planned".to_string()),
        );
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(
            out.get("customfield_10089").unwrap(),
            &serde_json::json!({ "value": "Planned" })
        );
    }

    #[test]
    fn option_value_not_in_allowed_values_errors_with_field_and_options() {
        let editmeta = meta_with_allowed(
            "customfield_10089",
            "Work Attribution",
            "option",
            &["Planned", "Unplanned"],
        );
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Work Attribution".to_string(),
            serde_norway::Value::String("Plnned".to_string()),
        );
        let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("Work Attribution"), "got: {msg}");
        assert!(msg.contains("customfield_10089"), "got: {msg}");
        assert!(
            msg.contains("'Plnned' is not an allowed option"),
            "got: {msg}"
        );
        assert!(msg.contains("Planned, Unplanned"), "got: {msg}");
    }

    #[test]
    fn option_value_matching_is_case_sensitive() {
        // "planned" != "Planned" — JIRA's option contract is case-sensitive,
        // and fuzzy coercion is deliberately avoided.
        let editmeta = meta_with_allowed(
            "customfield_10089",
            "Work Attribution",
            "option",
            &["Planned"],
        );
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Work Attribution".to_string(),
            serde_norway::Value::String("planned".to_string()),
        );
        let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
        assert!(format!("{err:#}").contains("not an allowed option"));
    }

    #[test]
    fn option_field_without_allowed_values_passes_any_value_through() {
        // No enumerated allowedValues: skip local validation, let the API decide.
        let editmeta = meta(&[("customfield_10089", "Work Attribution", "option", None)]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Work Attribution".to_string(),
            serde_norway::Value::String("Anything".to_string()),
        );
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(
            out.get("customfield_10089").unwrap(),
            &serde_json::json!({ "value": "Anything" })
        );
    }

    #[test]
    fn array_option_element_not_in_allowed_values_errors() {
        let editmeta =
            meta_with_allowed("customfield_10004", "Teams", "array", &["backend", "auth"]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "Teams".to_string(),
            serde_norway::Value::Sequence(vec![
                serde_norway::Value::String("backend".to_string()),
                serde_norway::Value::String("frontend".to_string()),
            ]),
        );
        let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("'frontend' is not an allowed option"),
            "got: {msg}"
        );
        assert!(msg.contains("backend, auth"), "got: {msg}");
    }

    #[test]
    fn option_field_rejects_non_scalar_value() {
        let editmeta = meta(&[("customfield_opt", "Opt", "option", None)]);
        let mut mapping = serde_norway::Mapping::new();
        mapping.insert(
            serde_norway::Value::from("k"),
            serde_norway::Value::from("v"),
        );
        let mut scalars = BTreeMap::new();
        scalars.insert("Opt".to_string(), serde_norway::Value::Mapping(mapping));
        let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
        assert!(format!("{err:#}").contains("expected a scalar string value"));
    }

    #[test]
    fn section_with_stale_id_falls_back_to_name_lookup() {
        // editmeta has the field under a new id; the section tag carries an
        // older id. Resolver should fall back to name lookup and find it.
        let editmeta = meta(&[(
            "customfield_NEW",
            "Acceptance Criteria",
            "string",
            Some(CUSTOM_TEXTAREA),
        )]);
        let sections = [CustomFieldSection {
            name: "Acceptance Criteria".to_string(),
            id: "customfield_OLD".to_string(),
            body: "body".to_string(),
        }];
        let out = resolve_custom_fields(&BTreeMap::new(), &sections, &editmeta).unwrap();
        assert!(out.contains_key("customfield_NEW"));
        assert!(!out.contains_key("customfield_OLD"));
    }

    #[test]
    fn field_id_that_does_not_exist_falls_through_to_name_lookup() {
        // A `customfield_<digits>` key that isn't in editmeta should still
        // try a name lookup before erroring.
        let editmeta = meta(&[("customfield_ACTUAL", "My Field", "string", None)]);
        let mut scalars = BTreeMap::new();
        scalars.insert(
            "customfield_999".to_string(),
            serde_norway::Value::from("x"),
        );
        let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
        assert!(err.to_string().contains("Unknown custom field"));
    }

    // ── parse_set_field / parse_set_fields ──────────────────────────

    #[test]
    fn parse_set_field_bare_string_value() {
        let (name, value) = parse_set_field("Status=Open").unwrap();
        assert_eq!(name, "Status");
        assert_eq!(value, serde_norway::Value::String("Open".to_string()));
    }

    #[test]
    fn parse_set_field_keeps_the_value_as_text() {
        // Issue #88: YAML read these as a comment (null, which cleared the
        // field), a mapping, a list, a number and a bool.
        for text in [
            "# Heading",
            "Fix: the bug",
            "- item",
            "8",
            "true",
            "[WIP] title",
            "&anchor",
        ] {
            let (_name, value) = parse_set_field(&format!("Field={text}")).unwrap();
            assert_eq!(
                value,
                serde_norway::Value::String(text.to_string()),
                "{text}"
            );
        }
    }

    #[test]
    fn parse_set_field_empty_value_is_null() {
        let (_name, value) = parse_set_field("Field=").unwrap();
        assert_eq!(value, serde_norway::Value::Null);
    }

    /// Resolves one `--set-field` argument against `editmeta`.
    fn resolve_set_field(arg: &str, editmeta: &EditMeta) -> Result<serde_json::Value> {
        let (name, value) = parse_set_field(arg).unwrap();
        let scalars = BTreeMap::from([(name, value)]);
        let mut out = resolve_custom_fields(&scalars, &[], editmeta)?;
        Ok(out.pop_first().unwrap().1)
    }

    #[test]
    fn set_field_markdown_heading_sets_the_description() {
        let editmeta = meta_with_schema(
            "description",
            "Description",
            EditMetaSchema {
                kind: "string".to_string(),
                custom: None,
                items: None,
                system: Some("description".to_string()),
            },
        );
        let value = resolve_set_field("Description=# Heading", &editmeta).unwrap();
        assert_eq!(value["type"], "doc");
        assert_eq!(value["content"][0]["type"], "heading");
        assert_eq!(value["content"][0]["content"][0]["text"], "Heading");
    }

    #[test]
    fn set_field_text_with_a_colon_is_sent_as_text() {
        let editmeta = meta(&[("summary", "Summary", "string", None)]);
        let value = resolve_set_field("Summary=Fix: the bug", &editmeta).unwrap();
        assert_eq!(value, serde_json::json!("Fix: the bug"));
        let value = resolve_set_field("Summary=[WIP] 2026", &editmeta).unwrap();
        assert_eq!(value, serde_json::json!("[WIP] 2026"));
    }

    #[test]
    fn set_field_number_field_parses_the_text() {
        let editmeta = meta(&[("customfield_1", "Points", "number", None)]);
        assert_eq!(
            resolve_set_field("Points=8", &editmeta).unwrap(),
            serde_json::json!(8)
        );
        assert_eq!(
            resolve_set_field("Points=2.5", &editmeta).unwrap(),
            serde_json::json!(2.5)
        );
        let err = resolve_set_field("Points=eight", &editmeta).unwrap_err();
        assert!(format!("{err:#}").contains("expected a number"), "{err:#}");
        // Clearing still works.
        assert_eq!(
            resolve_set_field("Points=", &editmeta).unwrap(),
            serde_json::Value::Null
        );
    }

    #[test]
    fn date_fields_take_a_calendar_date_written_yyyy_mm_dd() {
        let editmeta = meta(&[
            ("duedate", "Due date", "date", None),
            ("customfield_2", "Start date", "date", None),
        ]);
        for (arg, sent) in [
            ("Due date=2026-12-24", serde_json::json!("2026-12-24")),
            ("Start date= 2024-02-29 ", serde_json::json!("2024-02-29")),
            ("Due date=", serde_json::Value::Null),
            ("Due date= ", serde_json::Value::Null),
        ] {
            assert_eq!(resolve_set_field(arg, &editmeta).unwrap(), sent, "{arg}");
        }
        for arg in [
            "Due date=24/12/2026",
            "Start date=tomorrow",
            "Due date=2026-02-30",
            "Due date=20261224",
            "Due date=2026-1-2",
            "Due date=+002026-12-24",
            "Due date=2026-12-24T10:00:00Z",
        ] {
            let err = format!("{:#}", resolve_set_field(arg, &editmeta).unwrap_err());
            assert!(err.contains("written YYYY-MM-DD"), "{arg}: {err}");
            assert!(err.contains("date field '"), "{arg}: {err}");
        }
        // A document value that is not text is rejected too; YAML null clears.
        for (yaml, ok) in [("20261224", false), ("[2026-12-24]", false), ("null", true)] {
            let scalars = BTreeMap::from([(
                "Due date".to_string(),
                serde_norway::from_str(yaml).unwrap(),
            )]);
            assert_eq!(
                resolve_custom_fields(&scalars, &[], &editmeta).is_ok(),
                ok,
                "{yaml}"
            );
        }
    }

    #[test]
    fn datetime_fields_are_sent_in_jira_form_with_their_offset() {
        let editmeta = meta(&[("customfield_3", "Go live", "datetime", None)]);
        for (arg, sent) in [
            (
                "Go live=2026-12-24T10:00:00+11:00",
                "2026-12-24T10:00:00.000+1100",
            ),
            (
                "Go live=2026-12-24T10:00:00.123+1100",
                "2026-12-24T10:00:00.123+1100",
            ),
            ("Go live=2026-12-24T10:00Z", "2026-12-24T10:00:00.000+0000"),
            (
                "Go live=2026-12-24T10:00:00-05:30",
                "2026-12-24T10:00:00.000-0530",
            ),
        ] {
            assert_eq!(
                resolve_set_field(arg, &editmeta).unwrap(),
                serde_json::json!(sent),
                "{arg}"
            );
        }
        assert_eq!(
            resolve_set_field("Go live=", &editmeta).unwrap(),
            serde_json::Value::Null
        );
        for arg in [
            "Go live=2026-12-24T10:00:00",
            "Go live=2026-12-24",
            "Go live=tomorrow 10am",
            "Go live=2026-02-30T10:00:00Z",
            "Go live=2026-12-24T10:00:00+05:30:15",
        ] {
            let err = format!("{:#}", resolve_set_field(arg, &editmeta).unwrap_err());
            assert!(err.contains("with a UTC offset"), "{arg}: {err}");
        }
        let scalars = BTreeMap::from([(
            "Go live".to_string(),
            serde_norway::from_str("20261224").unwrap(),
        )]);
        let err = format!(
            "{:#}",
            resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err()
        );
        assert!(err.contains("for datetime field 'Go live'"), "{err}");
    }

    #[test]
    fn labels_with_whitespace_are_rejected() {
        let custom_labels = meta_with_schema(
            "customfield_4",
            "Tags",
            EditMetaSchema {
                kind: "array".to_string(),
                items: Some("string".to_string()),
                custom: Some(LABELS_CUSTOM_TYPE.to_string()),
                ..EditMetaSchema::default()
            },
        );
        for (arg, editmeta) in [
            ("Labels=a b", labels_meta()),
            ("Labels=[ok, \"two words\"]", labels_meta()),
            ("Tags=x,y z", custom_labels.clone()),
        ] {
            let err = format!("{:#}", resolve_set_field(arg, &editmeta).unwrap_err());
            assert!(err.contains("cannot contain spaces"), "{arg}: {err}");
        }
        let err = format!(
            "{:#}",
            resolve_set_field("Labels=[a, \"\"]", &labels_meta()).unwrap_err()
        );
        assert!(err.contains("must not be empty"), "{err}");
        assert_eq!(
            resolve_set_field("Tags=x,y", &custom_labels).unwrap(),
            serde_json::json!(["x", "y"])
        );
        // Other string arrays are not labels and keep their spaces.
        let other = meta_with_schema(
            "customfield_5",
            "Notes",
            EditMetaSchema {
                kind: "array".to_string(),
                items: Some("string".to_string()),
                ..EditMetaSchema::default()
            },
        );
        assert_eq!(
            resolve_set_field("Notes=a b", &other).unwrap(),
            serde_json::json!(["a b"])
        );
    }

    #[test]
    fn set_field_list_and_comma_forms_for_array_fields() {
        let editmeta = labels_meta();
        for arg in ["Labels=[a, b]", "Labels=a,b", "Labels= [a, b] "] {
            assert_eq!(
                resolve_set_field(arg, &editmeta).unwrap(),
                serde_json::json!(["a", "b"]),
                "{arg}"
            );
        }
        assert_eq!(
            resolve_set_field(r#"Labels=["a,b"]"#, &editmeta).unwrap(),
            serde_json::json!(["a,b"])
        );
        assert_eq!(
            resolve_set_field("Labels=[]", &editmeta).unwrap(),
            serde_json::json!([])
        );
    }

    #[test]
    fn set_field_raw_adf_for_rich_text_field() {
        let editmeta = meta(&[("customfield_1", "Notes", "string", Some(CUSTOM_TEXTAREA))]);
        let arg = "Notes={type: doc, version: 1, content: [{type: paragraph, content: [{type: text, text: hi}]}]}";
        let value = resolve_set_field(arg, &editmeta).unwrap();
        assert_eq!(value["content"][0]["content"][0]["text"], "hi");
        // Braces that are not a document are Markdown.
        let value = resolve_set_field("Notes={not a doc}", &editmeta).unwrap();
        assert_eq!(value["content"][0]["content"][0]["text"], "{not a doc}");
    }

    #[test]
    fn set_field_issue_link_takes_a_key_or_a_payload() {
        let editmeta = meta(&[("parent", "Parent", "issuelink", None)]);
        assert_eq!(
            resolve_set_field("Parent=PROJ-1", &editmeta).unwrap(),
            serde_json::json!({"key": "PROJ-1"})
        );
        assert_eq!(
            resolve_set_field("Parent={id: '10001'}", &editmeta).unwrap(),
            serde_json::json!({"id": "10001"})
        );
    }

    #[test]
    fn array_of_unsupported_items_is_refused() {
        // Issue #88: these were sent as `[{"value": "x"}]`.
        let editmeta = meta_with_schema(
            "attachment",
            "Attachment",
            EditMetaSchema {
                kind: "array".to_string(),
                custom: None,
                items: Some("attachment".to_string()),
                system: Some("attachment".to_string()),
            },
        );
        let err = resolve_set_field("attachment=x", &editmeta).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("'array of attachment'"), "{msg}");
        assert!(msg.contains("jira attachment upload"), "{msg}");
        assert!(msg.contains("Attachment"), "{msg}");
    }

    #[test]
    fn sprint_field_accepts_numeric_id_and_points_bad_input_to_sprint_list() {
        let editmeta = meta_with_schema(
            "customfield_10020",
            "Sprint",
            EditMetaSchema {
                kind: "array".to_string(),
                custom: Some(SPRINT_CUSTOM_TYPE.to_string()),
                items: Some("json".to_string()),
                system: None,
            },
        );
        let out = resolve_set_field("Sprint=42", &editmeta).unwrap();
        assert_eq!(out, serde_json::json!(42));

        let err = resolve_set_field("Sprint=Sprint 1", &editmeta).unwrap_err();
        assert!(format!("{err:#}").contains("jira sprint list"), "{err:#}");
    }

    #[test]
    fn parse_set_field_preserves_spaces_in_name() {
        let (name, value) = parse_set_field("Planned / Unplanned Work=Unplanned").unwrap();
        assert_eq!(name, "Planned / Unplanned Work");
        assert_eq!(value, serde_norway::Value::String("Unplanned".to_string()));
    }

    #[test]
    fn parse_set_field_equals_in_value_preserved() {
        // Only the FIRST `=` splits name from value.
        let (name, value) = parse_set_field("Formula=a=b+c").unwrap();
        assert_eq!(name, "Formula");
        assert_eq!(value, serde_norway::Value::String("a=b+c".to_string()));
    }

    #[test]
    fn parse_set_field_requires_equals() {
        let err = parse_set_field("just-a-name").unwrap_err();
        assert!(err.to_string().contains("expected --set-field"));
    }

    #[test]
    fn parse_set_field_empty_name_errors() {
        let err = parse_set_field("=value").unwrap_err();
        assert!(err.to_string().contains("non-empty name"));
    }

    #[test]
    fn parse_set_fields_keys_each_value_by_its_name() {
        let given = |inputs: &[&str]| {
            parse_set_fields(&inputs.iter().map(ToString::to_string).collect::<Vec<_>>())
        };
        let fields =
            given(&["Priority=High", "Team=", "story points=1", "Story Points=2"]).unwrap();
        assert_eq!(
            fields.keys().collect::<Vec<_>>(),
            ["Priority", "Story Points", "Team", "story points"]
        );
        assert_eq!(fields["Priority"], serde_norway::Value::from("High"));
        assert!(fields["Team"].is_null());
        assert!(given(&[]).unwrap().is_empty());
        let err = given(&["no equals sign"]).unwrap_err().to_string();
        assert!(err.contains("NAME=VALUE"), "{err}");
    }

    #[test]
    fn a_set_field_name_given_twice_is_refused() {
        // The same value, an emptied one, and a name spaced differently are
        // all the name given again (issue #628).
        for inputs in [
            ["Team=A", "Team=B"],
            ["Team=A", "Team=A"],
            ["Team=", "Team=B"],
            ["Team=A", " Team =B"],
        ] {
            let inputs = inputs.map(str::to_string);
            let err = parse_set_fields(&inputs).unwrap_err().to_string();
            assert_eq!(
                err, "--set-field gives `Team` more than once; give each field only once",
                "{inputs:?}"
            );
        }
    }

    #[test]
    fn section_prefers_tag_id_over_name_lookup() {
        // Name "Acceptance Criteria" matches two different IDs globally, but
        // the section tag carries a specific ID so no ambiguity error.
        let editmeta = meta(&[(
            "customfield_10088",
            "Acceptance Criteria",
            "string",
            Some(CUSTOM_TEXTAREA),
        )]);
        let sections = [CustomFieldSection {
            name: "Acceptance Criteria".to_string(),
            id: "customfield_10088".to_string(),
            body: "body".to_string(),
        }];
        let out = resolve_custom_fields(&BTreeMap::new(), &sections, &editmeta).unwrap();
        assert!(out.contains_key("customfield_10088"));
    }

    // ── convert_textarea_string_values ────────────────────────────────

    #[test]
    fn convert_textarea_string_value_converts_to_adf() {
        let editmeta = meta(&[(
            "customfield_10088",
            "Acceptance Criteria",
            "string",
            Some(CUSTOM_TEXTAREA),
        )]);
        let mut fields = BTreeMap::new();
        fields.insert(
            "customfield_10088".to_string(),
            serde_json::Value::String("- one\n- two".to_string()),
        );
        convert_textarea_string_values(&mut fields, &editmeta).unwrap();
        let value = fields.get("customfield_10088").unwrap();
        assert_eq!(value["type"], "doc");
        assert_eq!(value["version"], 1);
        assert!(value["content"].is_array());
    }

    #[test]
    fn convert_textarea_object_value_passes_through() {
        let editmeta = meta(&[(
            "customfield_10088",
            "Acceptance Criteria",
            "string",
            Some(CUSTOM_TEXTAREA),
        )]);
        let raw_adf = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "x"}]}]
        });
        let mut fields = BTreeMap::new();
        fields.insert("customfield_10088".to_string(), raw_adf.clone());
        convert_textarea_string_values(&mut fields, &editmeta).unwrap();
        assert_eq!(fields.get("customfield_10088").unwrap(), &raw_adf);
    }

    #[test]
    fn convert_textarea_empty_string_clears_field() {
        let editmeta = meta(&[(
            "customfield_10088",
            "Acceptance Criteria",
            "string",
            Some(CUSTOM_TEXTAREA),
        )]);
        let mut fields = BTreeMap::new();
        fields.insert(
            "customfield_10088".to_string(),
            serde_json::Value::String(String::new()),
        );
        convert_textarea_string_values(&mut fields, &editmeta).unwrap();
        assert_eq!(
            fields.get("customfield_10088").unwrap(),
            &serde_json::Value::Null
        );
    }

    #[test]
    fn convert_non_textarea_string_passes_through() {
        let editmeta = meta(&[("customfield_10010", "Some Text", "string", None)]);
        let mut fields = BTreeMap::new();
        fields.insert(
            "customfield_10010".to_string(),
            serde_json::Value::String("plain".to_string()),
        );
        convert_textarea_string_values(&mut fields, &editmeta).unwrap();
        assert_eq!(
            fields.get("customfield_10010").unwrap(),
            &serde_json::Value::String("plain".to_string())
        );
    }

    #[test]
    fn convert_unknown_field_passes_through() {
        // Field id not present in editmeta — leave the value alone and let the
        // API surface its own error.
        let editmeta = meta(&[("customfield_OTHER", "Other", "string", None)]);
        let mut fields = BTreeMap::new();
        fields.insert(
            "customfield_99999".to_string(),
            serde_json::Value::String("- a".to_string()),
        );
        convert_textarea_string_values(&mut fields, &editmeta).unwrap();
        assert_eq!(
            fields.get("customfield_99999").unwrap(),
            &serde_json::Value::String("- a".to_string())
        );
    }

    #[test]
    fn convert_textarea_non_string_non_object_passes_through() {
        // Numbers, bools, arrays, nulls are not coerced — those are not
        // legitimate textarea payloads and the API will tell the caller.
        let editmeta = meta(&[(
            "customfield_10088",
            "Acceptance Criteria",
            "string",
            Some(CUSTOM_TEXTAREA),
        )]);
        let mut fields = BTreeMap::new();
        fields.insert(
            "customfield_10088".to_string(),
            serde_json::Value::Number(42.into()),
        );
        convert_textarea_string_values(&mut fields, &editmeta).unwrap();
        assert_eq!(
            fields.get("customfield_10088").unwrap(),
            &serde_json::Value::Number(42.into())
        );
    }

    #[test]
    fn convert_textarea_invalid_adf_nesting_errors() {
        let editmeta = meta(&[(
            "customfield_10088",
            "Acceptance Criteria",
            "string",
            Some(CUSTOM_TEXTAREA),
        )]);
        let mut fields = BTreeMap::new();
        fields.insert(
            "customfield_10088".to_string(),
            serde_json::Value::String(
                ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::".to_string(),
            ),
        );
        let err = convert_textarea_string_values(&mut fields, &editmeta).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("Acceptance Criteria"));
        assert!(msg.contains("ADF nesting validation"));
        assert!(msg.contains("`expand` cannot be a child of `panel`"));
    }

    // ── user-valued custom fields (issue #374) ────────────────

    /// Invented account IDs.
    const CAROL_ID: &str = "123456:00000000-0000-0000-0000-00000000000d";
    const DAN_ID: &str = "123456:00000000-0000-0000-0000-00000000000e";

    const USER_PICKER: &str = "com.atlassian.jira.plugin.system.customfieldtypes:userpicker";
    const MULTI_USER_PICKER: &str =
        "com.atlassian.jira.plugin.system.customfieldtypes:multiuserpicker";

    /// A screen with a user picker (`Reviewer`) and a multi-user picker
    /// (`Approvers`).
    fn user_meta() -> EditMeta {
        let mut editmeta = meta_with_schema(
            "customfield_20",
            "Reviewer",
            EditMetaSchema {
                kind: "user".to_string(),
                custom: Some(USER_PICKER.to_string()),
                ..EditMetaSchema::default()
            },
        );
        editmeta.fields.insert(
            "customfield_21".to_string(),
            EditMetaField {
                name: "Approvers".to_string(),
                schema: EditMetaSchema {
                    kind: "array".to_string(),
                    items: Some("user".to_string()),
                    custom: Some(MULTI_USER_PICKER.to_string()),
                    ..EditMetaSchema::default()
                },
                allowed_values: Vec::new(),
                allowed_options: Vec::new(),
                cascading_options: Vec::new(),
                required: false,
                has_default: false,
            },
        );
        editmeta
    }

    /// The API value of `yaml` for the `user_meta` field `name`.
    fn user_payload(name: &str, yaml: &str) -> Result<serde_json::Value> {
        let value: serde_norway::Value = serde_norway::from_str(yaml).unwrap();
        let scalars = BTreeMap::from([(name.to_string(), value)]);
        let mut out = resolve_custom_fields(&scalars, &[], &user_meta())?;
        Ok(out.pop_first().unwrap().1)
    }

    /// As [`user_payload`], for Server and Data Center.
    fn user_name_payload(name: &str, value: serde_norway::Value) -> Result<serde_json::Value> {
        let scalars = BTreeMap::from([(name.to_string(), value)]);
        let mut out = resolve_custom_fields_for(&scalars, &[], &user_meta(), JiraUserId::UserName)?;
        Ok(out.pop_first().unwrap().1)
    }

    fn yaml_value(yaml: &str) -> serde_norway::Value {
        serde_norway::from_str(yaml).unwrap()
    }

    fn text_value(text: &str) -> serde_norway::Value {
        serde_norway::Value::String(text.to_string())
    }

    #[test]
    fn a_server_dc_user_field_is_sent_the_user_name() {
        // Text is the name as written, whatever its shape.
        for text in [
            "jdoe",
            " jdoe ",
            "J.Doe@example.com",
            "John Smith",
            "Smith, John",
            "0012",
            "-1",
            "0123456789abcdef01234567",
        ] {
            assert_eq!(
                user_name_payload("Reviewer", text_value(text)).unwrap(),
                serde_json::json!({"name": text.trim()}),
                "{text:?}"
            );
        }
        for yaml in [
            "jdoe",
            "{name: jdoe}",
            "{name: jdoe, key: JIRAUSER1, display_name: John Doe, active: true}",
            "{account_id: jdoe}",
            "{accountId: jdoe}",
            "{name: jdoe, account_id: JDoe}",
            "{name: jdoe, account_id: ''}",
            "{name: null, account_id: jdoe}",
        ] {
            assert_eq!(
                user_name_payload("Reviewer", yaml_value(yaml)).unwrap(),
                serde_json::json!({"name": "jdoe"}),
                "{yaml}"
            );
        }
        // A mapping written as text, and a number without quotes.
        assert_eq!(
            user_name_payload("Reviewer", text_value("{name: jdoe}")).unwrap(),
            serde_json::json!({"name": "jdoe"})
        );
        for yaml in ["12345", "{name: 12345}"] {
            assert_eq!(
                user_name_payload("Reviewer", yaml_value(yaml)).unwrap(),
                serde_json::json!({"name": "12345"}),
                "{yaml}"
            );
        }
    }

    #[test]
    fn a_server_dc_multi_user_field_is_sent_a_list_of_user_names() {
        let expected = serde_json::json!([{"name": "jdoe"}, {"name": "asmith"}]);
        for value in [
            text_value("jdoe,asmith"),
            text_value(" jdoe , asmith, "),
            text_value("[jdoe, asmith]"),
            yaml_value("[jdoe, asmith]"),
            yaml_value("[{name: jdoe}, {account_id: asmith}]"),
        ] {
            assert_eq!(
                user_name_payload("Approvers", value.clone()).unwrap(),
                expected,
                "{value:?}"
            );
        }
        // A quoted name in a list keeps its comma, and leading zeros stay.
        assert_eq!(
            user_name_payload("Approvers", text_value(r#"["Smith, John", 007]"#)).unwrap(),
            serde_json::json!([{"name": "Smith, John"}, {"name": "007"}])
        );
        assert_eq!(
            user_name_payload("Approvers", text_value("jdoe")).unwrap(),
            serde_json::json!([{"name": "jdoe"}])
        );
    }

    #[test]
    fn a_server_dc_name_with_an_unquoted_comma_in_a_mapping_is_refused() {
        // Each reads as `name: Doe` and a key with no value, so only `Doe`
        // would be sent.
        for (field, text) in [
            ("Reviewer", "{name: Doe, John}"),
            ("Reviewer", "{account_id: Doe, John}"),
            ("Reviewer", "{name: Doe, John Smith}"),
            ("Reviewer", "{name: Doe, 5}"),
            ("Approvers", "[{name: Doe, John}]"),
            ("Approvers", "[jdoe, {name: Doe, John}]"),
            ("Approvers", "{name: Doe, John}"),
        ] {
            for value in [text_value(text), yaml_value(text)] {
                let err = user_name_payload(field, value).unwrap_err();
                let err = format!("{err:#}");
                assert!(err.contains("with no value"), "{field}={text}: {err}");
                assert!(err.contains("Quote a user name"), "{field}={text}: {err}");
            }
        }
        // Quoted, the comma is part of the name.
        assert_eq!(
            user_name_payload("Reviewer", text_value(r#"{name: "Doe, John"}"#)).unwrap(),
            serde_json::json!({"name": "Doe, John"})
        );
    }

    #[test]
    fn a_server_dc_user_record_passes_with_the_keys_it_prints() {
        // As `user search` and `user get` print one, and as `watcher list`
        // does, whose missing email address is `null`.
        for record in [
            "{name: jdoe, key: JIRAUSER1, display_name: John Doe, email_address: j@example.com, \
             active: true}",
            "{name: jdoe, key: JIRAUSER1, active: false}",
            "{display_name: John Doe, email_address: null, name: jdoe, key: JIRAUSER1}",
        ] {
            assert_eq!(
                user_name_payload("Reviewer", yaml_value(record)).unwrap(),
                serde_json::json!({"name": "jdoe"}),
                "{record}"
            );
        }
    }

    #[test]
    fn server_dc_user_text_that_does_not_read_as_a_collection_is_refused() {
        for (field, text) in [
            ("Approvers", r#"[jdoe, "asmith]"#),
            ("Approvers", "[jdoe, asmith"),
            ("Approvers", " {name: jdoe"),
            ("Approvers", "{name: jdoe}, {name: asmith}"),
            ("Approvers", "jdoe, [asmith"),
            ("Approvers", "jdoe, {name: asmith"),
            ("Reviewer", r#"[jdoe, "asmith]"#),
            ("Reviewer", "{name: Doe: John}"),
            ("Reviewer", "[ext] jdoe"),
        ] {
            let err = user_name_payload(field, text_value(text)).unwrap_err();
            let err = format!("{err:#}");
            assert!(
                err.contains("starts like a list or a mapping"),
                "{field}={text}: {err}"
            );
            assert!(err.contains(field), "{field}={text}: {err}");
        }
        // A name that starts with a bracket is quoted in a list or a mapping,
        // and one that holds a bracket further in is as written.
        for (field, text, expected) in [
            (
                "Approvers",
                r#"["[ext] jdoe"]"#,
                serde_json::json!([{"name": "[ext] jdoe"}]),
            ),
            (
                "Reviewer",
                r#"{name: "[ext] jdoe"}"#,
                serde_json::json!({"name": "[ext] jdoe"}),
            ),
            (
                "Reviewer",
                "jdoe [ext]",
                serde_json::json!({"name": "jdoe [ext]"}),
            ),
            (
                "Approvers",
                "{name: jdoe}",
                serde_json::json!([{"name": "jdoe"}]),
            ),
        ] {
            assert_eq!(
                user_name_payload(field, text_value(text)).unwrap(),
                expected,
                "{field}={text}"
            );
        }
    }

    #[test]
    fn a_server_dc_user_field_is_cleared_as_on_cloud() {
        for value in [serde_norway::Value::Null, text_value(""), text_value("  ")] {
            assert_eq!(
                user_name_payload("Reviewer", value.clone()).unwrap(),
                serde_json::Value::Null,
                "{value:?}"
            );
            assert_eq!(
                user_name_payload("Approvers", value.clone()).unwrap(),
                serde_json::json!([]),
                "{value:?}"
            );
        }
    }

    #[test]
    fn a_value_that_names_no_server_dc_user_is_refused() {
        for (field, yaml, wanted) in [
            ("Reviewer", "{key: JIRAUSER1}", "no user name was given"),
            ("Reviewer", "{display_name: John}", "no user name was given"),
            ("Reviewer", "{name: ''}", "no user name was given"),
            ("Approvers", "['']", "no user name was given"),
            ("Approvers", "[jdoe, ~]", "expected a user name"),
            ("Reviewer", "true", "expected a user name"),
            ("Reviewer", "[jdoe]", "expected a user name"),
            ("Reviewer", "'[jdoe]'", "expected a user name"),
            ("Reviewer", "{name: [jdoe]}", "expected a user name"),
            ("Reviewer", "-5", "must be written in quotes"),
            ("Reviewer", "{name: 1.5}", "must be written in quotes"),
            // A display name beside an account ID, as a Cloud document has.
            (
                "Reviewer",
                "{name: John Doe, account_id: 0123456789abcdef01234567}",
                "names two users",
            ),
            (
                "Reviewer",
                "{account_id: jdoe, accountId: asmith}",
                "names two users",
            ),
        ] {
            let err = user_name_payload(field, yaml_value(yaml)).unwrap_err();
            let err = format!("{err:#}");
            assert!(err.contains(wanted), "{field}={yaml}: {err}");
            assert!(err.contains(field), "{field}={yaml}: {err}");
        }
    }

    #[test]
    fn custom_user_fields_take_document_values_and_system_ones_do_not() {
        let editmeta = user_meta();
        assert!(accepts_document_value(&editmeta.fields["customfield_20"]));
        assert!(accepts_document_value(&editmeta.fields["customfield_21"]));
        for schema in [
            EditMetaSchema {
                kind: "user".to_string(),
                system: Some("assignee".to_string()),
                ..EditMetaSchema::default()
            },
            EditMetaSchema {
                kind: "array".to_string(),
                items: Some("user".to_string()),
                ..EditMetaSchema::default()
            },
        ] {
            let editmeta = meta_with_schema("f", "F", schema);
            assert!(!accepts_document_value(&editmeta.fields["f"]));
        }
    }

    #[test]
    fn a_user_picker_is_sent_by_account_id() {
        let wanted = serde_json::json!({ "accountId": CAROL_ID });
        for yaml in [
            // As a read writes it, with the name ignored.
            format!("{{name: Someone Else, account_id: '{CAROL_ID}'}}"),
            // Jira's own key, and the ID alone, padded.
            format!("{{accountId: '{CAROL_ID}'}}"),
            format!("' {CAROL_ID} '"),
            // A flow mapping written as text, as `--set-field` gives it.
            format!("'{{account_id: \"{CAROL_ID}\"}}'"),
        ] {
            assert_eq!(user_payload("Reviewer", &yaml).unwrap(), wanted, "{yaml}");
        }
    }

    #[test]
    fn a_user_picker_is_cleared_by_null_or_empty_text() {
        for yaml in ["~", "''", "'  '"] {
            assert_eq!(
                user_payload("Reviewer", yaml).unwrap(),
                serde_json::Value::Null,
                "{yaml}"
            );
        }
    }

    #[test]
    fn a_multi_user_picker_is_sent_as_a_list_of_account_ids() {
        let both = serde_json::json!([{ "accountId": CAROL_ID }, { "accountId": DAN_ID }]);
        for yaml in [
            format!("[{{name: Carol, account_id: '{CAROL_ID}'}}, {{accountId: '{DAN_ID}'}}]"),
            format!("['{CAROL_ID}', '{DAN_ID}']"),
            // Text, as `--set-field` gives it: a flow list or comma-separated.
            format!("'[{CAROL_ID}, {DAN_ID}]'"),
            format!("'{CAROL_ID}, {DAN_ID},'"),
        ] {
            assert_eq!(user_payload("Approvers", &yaml).unwrap(), both, "{yaml}");
        }
        let one = serde_json::json!([{ "accountId": CAROL_ID }]);
        for yaml in [
            format!("{{account_id: '{CAROL_ID}'}}"),
            format!("'{{account_id: \"{CAROL_ID}\"}}'"),
            format!("'{CAROL_ID}'"),
        ] {
            assert_eq!(user_payload("Approvers", &yaml).unwrap(), one, "{yaml}");
        }
        for yaml in ["~", "''", "[]"] {
            assert_eq!(
                user_payload("Approvers", yaml).unwrap(),
                serde_json::json!([]),
                "{yaml}"
            );
        }
    }

    #[test]
    fn a_user_named_without_an_account_id_is_refused() {
        for (name, yaml, given) in [
            ("Reviewer", "Carol Example", Some("Carol Example")),
            ("Reviewer", "carol", Some("carol")),
            ("Reviewer", "{name: Carol Example}", None),
            ("Reviewer", "{name: Carol Example, account_id: ''}", None),
            (
                "Reviewer",
                "{account_id: Carol Example}",
                Some("Carol Example"),
            ),
            ("Approvers", "[Carol Example]", Some("Carol Example")),
            ("Approvers", "Carol, Dan", Some("Carol")),
            ("Approvers", "[{displayName: Dan Example}]", None),
            // Shaped like no account ID (issue #384).
            ("Reviewer", "R2-D2", Some("R2-D2")),
            ("Reviewer", "'-1'", Some("-1")),
            (
                "Approvers",
                format!("['{CAROL_ID}', carol2]").as_str(),
                Some("carol2"),
            ),
            // A number is never one.
            ("Reviewer", "5570581234", Some("5570581234")),
            ("Approvers", "[{account_id: 42}]", Some("42")),
        ] {
            let err = user_payload(name, yaml).unwrap_err();
            let without = err.downcast_ref::<UserWithoutAccountId>();
            assert!(without.is_some(), "{yaml}: {err:#}");
            let without = without.unwrap();
            assert_eq!(without.field, name);
            assert_eq!(without.given.as_deref(), given, "{yaml}");
        }
        let err = user_payload("Reviewer", "Carol Example").unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "Failed to convert custom field 'Reviewer' (customfield_20) to API value: user \
             field 'Reviewer': \"Carol Example\" is not an account ID: an account ID is a \
             number, a colon and a UUID (`123456:00000000-0000-0000-0000-000000000000`), 24 \
             hexadecimal digits, or `qm:` and a service desk customer's ID. A user is not looked \
             up by display name. Give the account ID, alone or as `{name: ..., \
             account_id: ...}`; `jira user search` (MCP: `jira_user_search`) finds it"
        );
        let err = user_payload("Reviewer", "{name: Carol Example}").unwrap_err();
        assert!(
            format!("{err:#}").contains("user field 'Reviewer': the user has no `account_id`"),
            "{err:#}"
        );
    }

    #[test]
    fn a_user_value_that_is_not_one_is_refused() {
        for (name, yaml) in [
            ("Reviewer", "true"),
            ("Reviewer", "[a, b]"),
            // A list written as text, which one user cannot hold.
            ("Reviewer", "'[123456:abc1]'"),
            ("Approvers", "[[a]]"),
        ] {
            let err = user_payload(name, yaml).unwrap_err();
            assert!(
                err.downcast_ref::<UserWithoutAccountId>().is_none(),
                "{yaml}"
            );
            assert!(
                format!("{err:#}").contains(&format!(
                    "expected an account ID, or a mapping with `account_id`, for user field \
                     '{name}'"
                )),
                "{yaml}: {err:#}"
            );
        }
    }

    #[test]
    fn an_account_id_read_as_a_number_other_than_a_whole_one_needs_quotes() {
        // Such as a hexadecimal ID of digits and an `e`.
        for yaml in ["-5", "1.5", "{account_id: -5}", "[1.5]", "1e23"] {
            let name = if yaml.starts_with('[') {
                "Approvers"
            } else {
                "Reviewer"
            };
            let err = user_payload(name, yaml).unwrap_err();
            assert!(
                format!("{err:#}").contains(&format!(
                    "for user field '{name}' must be written in quotes"
                )),
                "{yaml}: {err:#}"
            );
        }
    }

    #[test]
    fn set_field_takes_an_account_id_for_a_user_field() {
        assert_eq!(
            resolve_set_field(&format!("Reviewer={CAROL_ID}"), &user_meta()).unwrap(),
            serde_json::json!({ "accountId": CAROL_ID })
        );
        assert_eq!(
            resolve_set_field(&format!("Approvers={CAROL_ID},{DAN_ID}"), &user_meta()).unwrap(),
            serde_json::json!([{ "accountId": CAROL_ID }, { "accountId": DAN_ID }])
        );
        assert_eq!(
            resolve_set_field("Reviewer=", &user_meta()).unwrap(),
            serde_json::Value::Null
        );
        let err = resolve_set_field("Reviewer=Carol Example", &user_meta()).unwrap_err();
        assert!(
            err.downcast_ref::<UserWithoutAccountId>().is_some(),
            "{err:#}"
        );
    }

    #[test]
    fn the_warning_for_a_user_without_an_account_id_names_the_entry() {
        assert_eq!(
            user_without_account_id_warning("Reviewer"),
            "`Reviewer` names a user without an account ID, and a user is not looked up by \
             display name; give the account ID in `account_id`. The document's value was skipped"
        );
    }

    // ── version pickers (issue #404) ──────────────────────────

    const VERSION_PICKER: &str = "com.atlassian.jira.plugin.system.customfieldtypes:version";

    /// A screen with the single version picker `Target version` offering
    /// `versions` as `(id, name)`.
    fn version_meta(versions: &[(&str, &str)]) -> EditMeta {
        let mut meta = meta_with_schema(
            "customfield_30",
            "Target version",
            EditMetaSchema {
                kind: "version".to_string(),
                custom: Some(VERSION_PICKER.to_string()),
                ..EditMetaSchema::default()
            },
        );
        let field = meta.fields.get_mut("customfield_30").unwrap();
        field.allowed_values = versions
            .iter()
            .map(|(_, name)| (*name).to_string())
            .collect();
        field.allowed_options = versions
            .iter()
            .map(|(id, name)| BulkFieldOption {
                id: (*id).to_string(),
                name: (*name).to_string(),
            })
            .collect();
        meta
    }

    fn resolve_version(meta: &EditMeta, value: serde_norway::Value) -> Result<serde_json::Value> {
        let scalars = BTreeMap::from([("Target version".to_string(), value)]);
        resolve_custom_fields(&scalars, &[], meta)
            .map(|mut out| out.remove("customfield_30").unwrap())
    }

    fn text(s: &str) -> serde_norway::Value {
        serde_norway::Value::String(s.to_string())
    }

    #[test]
    fn version_picker_takes_a_name_or_an_id_and_sends_the_id() {
        let meta = version_meta(&[("10200", "1.0"), ("10201", "2.0 beta")]);
        let id = |v| resolve_version(&meta, v).unwrap();
        assert_eq!(id(text("1.0")), serde_json::json!({"id": "10200"}));
        assert_eq!(id(text(" 2.0 Beta ")), serde_json::json!({"id": "10201"}));
        assert_eq!(id(text("10201")), serde_json::json!({"id": "10201"}));
        assert_eq!(
            id(serde_norway::Value::Number(10200.into())),
            serde_json::json!({"id": "10200"})
        );
    }

    #[test]
    fn version_picker_takes_a_mapping_as_a_read_gives_it() {
        let meta = version_meta(&[("10200", "1.0"), ("10201", "2.0")]);
        let id =
            |yaml: &str| resolve_version(&meta, serde_norway::from_str(yaml).unwrap()).unwrap();
        // A read gives the whole version.
        assert_eq!(
            id(
                "{self: 'https://example.atlassian.net/rest/api/3/version/10201', id: '10201', \
                name: '2.0', archived: false, released: false}"
            ),
            serde_json::json!({"id": "10201"})
        );
        // An edited name, or a read from another project whose ID this screen
        // does not list, names the version meant.
        assert_eq!(
            id("{id: '10201', name: '1.0'}"),
            serde_json::json!({"id": "10200"})
        );
        assert_eq!(
            id("{id: '20007', name: '2.0'}"),
            serde_json::json!({"id": "10201"})
        );
        // A name the screen does not list (renamed since the read) leaves the ID.
        assert_eq!(
            id("{id: '10200', name: 'old'}"),
            serde_json::json!({"id": "10200"})
        );
        assert_eq!(
            id("{id: '20007', name: 'old'}"),
            serde_json::json!({"id": "20007"})
        );
        assert_eq!(id("{id: 10200}"), serde_json::json!({"id": "10200"}));
        assert_eq!(id("{name: '2.0'}"), serde_json::json!({"id": "10201"}));
        // The same written as --set-field text.
        assert_eq!(
            resolve_version(&meta, text("{name: '2.0'}")).unwrap(),
            serde_json::json!({"id": "10201"})
        );
        let err = resolve_version(&meta, serde_norway::from_str("{key: x}").unwrap()).unwrap_err();
        assert!(
            format!("{err:#}")
                .contains("a mapping with an `id` or a `name`, for version field 'Target version'"),
            "{err:#}"
        );
        // Neither the name nor the ID names a version the screen lists.
        let err = resolve_version(&meta, serde_norway::from_str("{id: x, name: y}").unwrap())
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("\"x\" is not one of its options"),
            "{err:#}"
        );
    }

    #[test]
    fn version_picker_clears_on_null_or_empty_text() {
        let meta = version_meta(&[("10200", "1.0")]);
        for value in [serde_norway::Value::Null, text(""), text("  ")] {
            assert_eq!(
                resolve_version(&meta, value).unwrap(),
                serde_json::Value::Null
            );
        }
    }

    #[test]
    fn version_picker_refuses_a_name_the_screen_does_not_list() {
        let meta = version_meta(&[("10200", "1.0"), ("10201", "2.0")]);
        let err = resolve_version(&meta, text("3.0")).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("Field 'Target version' (customfield_30) takes one of its versions"),
            "{msg}"
        );
        assert!(
            msg.contains(
                r#""3.0" is not one of its options: "1.0" (id: 10200), "2.0" (id: 10201)"#
            ),
            "{msg}"
        );
    }

    #[test]
    fn version_picker_asks_for_the_id_when_two_versions_share_a_name() {
        let meta = version_meta(&[("10200", "1.0"), ("10201", "1.0")]);
        let err = resolve_version(&meta, text("1.0")).unwrap_err();
        assert!(
            format!("{err:#}")
                .contains("more than one of its options is called \"1.0\" (10200, 10201)"),
            "{err:#}"
        );
    }

    #[test]
    fn version_picker_sends_an_unlisted_id_for_jira_to_judge() {
        // The meta can leave out archived versions.
        let meta = version_meta(&[("10200", "1.0")]);
        assert_eq!(
            resolve_version(&meta, text("10209")).unwrap(),
            serde_json::json!({"id": "10209"})
        );
    }

    #[test]
    fn version_picker_without_listed_versions_takes_only_an_id() {
        let meta = version_meta(&[]);
        assert_eq!(
            resolve_version(&meta, text("10200")).unwrap(),
            serde_json::json!({"id": "10200"})
        );
        let err = resolve_version(&meta, text("1.0")).unwrap_err();
        assert!(
            format!("{err:#}").contains(
                "the screen lists no versions for it, so give the version's numeric ID in place \
                 of \"1.0\""
            ),
            "{err:#}"
        );
    }

    #[test]
    fn version_picker_refuses_a_list() {
        let meta = version_meta(&[("10200", "1.0")]);
        let err = resolve_version(&meta, serde_norway::from_str("[a, b]").unwrap()).unwrap_err();
        assert!(
            format!("{err:#}").contains("expected a version's name or ID for version field"),
            "{err:#}"
        );
    }

    // ── lists of components and versions (issue #525) ─────────

    fn resolve_components(meta: &EditMeta, yaml: &str) -> Result<serde_json::Value> {
        let value = serde_norway::from_str(yaml).unwrap();
        let scalars = BTreeMap::from([("Components".to_string(), value)]);
        resolve_custom_fields(&scalars, &[], meta).map(|mut out| out.remove("components").unwrap())
    }

    #[test]
    fn a_component_list_takes_names_ids_and_mappings() {
        let meta = components_meta(&[("20", "Backend"), ("21", "Web, mobile")]);
        let ids = |yaml: &str| resolve_components(&meta, yaml).unwrap();
        let both = serde_json::json!([{"id": "20"}, {"id": "21"}]);
        // Names (exact, or in any case) and IDs.
        assert_eq!(ids("[Backend, 'Web, mobile']"), both);
        assert_eq!(ids("[' backend ', '21']"), both);
        assert_eq!(ids("[20, 21]"), both);
        // An older read wrote the whole objects.
        assert_eq!(
            ids(
                "- {self: 'https://example.atlassian.net/rest/api/3/component/20', id: '20', \
                 name: Backend, description: Server side}\n\
                 - {self: 'https://example.atlassian.net/rest/api/3/component/21', id: '21', \
                 name: 'Web, mobile'}\n"
            ),
            both
        );
        // Mappings with one key, and mixed with names.
        assert_eq!(ids("[{name: Backend}, {id: 21}]"), both);
        assert_eq!(ids("[Backend, {id: '21'}]"), both);
        // A read in another project: the name decides over the ID.
        assert_eq!(
            ids("[{id: '9000', name: Backend}]"),
            serde_json::json!([{"id": "20"}])
        );
        // Text, as `--set-field` gives it: comma-separated or a flow list.
        assert_eq!(ids("'Backend, 21'"), both);
        assert_eq!(ids("'[Backend, \"Web, mobile\"]'"), both);
        assert_eq!(ids("'[{name: Backend}, {id: 21}]'"), both);
        // Null and an empty list empty the field.
        assert_eq!(ids("null"), serde_json::json!([]));
        assert_eq!(ids("[]"), serde_json::json!([]));
    }

    #[test]
    fn a_component_list_refuses_what_it_cannot_name_for_certain() {
        let meta = components_meta(&[("20", "Backend"), ("21", "API"), ("22", "api")]);
        let error = |yaml: &str| format!("{:#}", resolve_components(&meta, yaml).unwrap_err());
        // A name the screen does not list, with those it does.
        let unknown = error("[Backend, Frontend]");
        assert!(
            unknown.contains("Field 'Components' (components) takes one of its components"),
            "{unknown}"
        );
        assert!(
            unknown.contains("\"Frontend\" is not one of its options: \"Backend\" (id: 20)"),
            "{unknown}"
        );
        // Two share the name in this case; each is still named exactly.
        let shared = error("[Api]");
        assert!(
            shared.contains("more than one of its options is called \"Api\" (21, 22)"),
            "{shared}"
        );
        assert_eq!(
            resolve_components(&meta, "[API, api]").unwrap(),
            serde_json::json!([{"id": "21"}, {"id": "22"}])
        );
        for yaml in ["[Backend, '']", "[null]", "[' ']"] {
            let empty = error(yaml);
            assert!(
                empty.contains("an empty element in the list for component field 'Components'"),
                "{yaml}: {empty}"
            );
        }
        for yaml in ["[true]", "[[Backend]]"] {
            let odd = error(yaml);
            assert!(
                odd.contains("expected a component's name or ID for component field"),
                "{yaml}: {odd}"
            );
        }
        let keyless = error("[{description: x}]");
        assert!(
            keyless.contains("a mapping with an `id` or a `name`, for component field"),
            "{keyless}"
        );
        // A single mapping is not a list.
        let single = error("{name: Backend}");
        assert!(single.contains("expected a sequence"), "{single}");
    }

    #[test]
    fn a_component_list_without_listed_components_takes_only_ids() {
        let meta = components_meta(&[]);
        assert_eq!(
            resolve_components(&meta, "[20]").unwrap(),
            serde_json::json!([{"id": "20"}])
        );
        let err = resolve_components(&meta, "[Backend]").unwrap_err();
        assert!(
            format!("{err:#}").contains(
                "the screen lists no components for it, so give the component's numeric ID in \
                 place of \"Backend\""
            ),
            "{err:#}"
        );
    }

    #[test]
    fn a_mapping_s_name_is_never_taken_for_an_id() {
        let meta = components_meta(&[("20", "Backend"), ("21", "2024")]);
        let ids = |yaml: &str| resolve_components(&meta, yaml).unwrap();
        // A name of digits only is looked up as a name.
        assert_eq!(ids("[{name: '2024'}]"), serde_json::json!([{"id": "21"}]));
        // Neither an unlisted one nor one that is another's ID is sent as an
        // ID, as text of that shape would be.
        for name in ["2025", "20"] {
            let err = resolve_components(&meta, &format!("[{{name: '{name}'}}]")).unwrap_err();
            assert!(
                format!("{err:#}").contains(&format!("\"{name}\" is not one of its options")),
                "{err:#}"
            );
        }
        assert_eq!(ids("['2025']"), serde_json::json!([{"id": "2025"}]));
        // Beside an ID, an unlisted name leaves the ID.
        assert_eq!(
            ids("[{name: '20', id: '9000'}]"),
            serde_json::json!([{"id": "9000"}])
        );
        // A screen that lists nothing cannot look a name up.
        let err = resolve_components(&components_meta(&[]), "[{name: '2024'}]").unwrap_err();
        assert!(
            format!("{err:#}").contains("the screen lists no components for it"),
            "{err:#}"
        );
    }

    #[test]
    fn a_version_list_sends_an_unlisted_archived_version_by_its_id() {
        // A multi-version picker; Fix versions and Affects versions are lists
        // of the same items.
        let meta = meta_with_schema(
            "customfield_31",
            "Found in",
            EditMetaSchema {
                kind: "array".to_string(),
                items: Some("version".to_string()),
                custom: Some(
                    "com.atlassian.jira.plugin.system.customfieldtypes:multiversion".to_string(),
                ),
                ..EditMetaSchema::default()
            },
        );
        let meta = offering(meta, "customfield_31", &[("10200", "1.0")]);
        // A read gives an archived version, which the meta can leave out, as
        // `{name, id}`.
        let value = serde_norway::from_str("['1.0', {name: '0.9', id: '10100'}]").unwrap();
        let scalars = BTreeMap::from([("Found in".to_string(), value)]);
        let out = resolve_custom_fields(&scalars, &[], &meta).unwrap();
        assert_eq!(
            out["customfield_31"],
            serde_json::json!([{"id": "10200"}, {"id": "10100"}])
        );
        // Its name alone is not looked up anywhere else.
        let scalars = BTreeMap::from([(
            "Found in".to_string(),
            serde_norway::from_str("['0.9']").unwrap(),
        )]);
        let err = resolve_custom_fields(&scalars, &[], &meta).unwrap_err();
        assert!(
            format!("{err:#}").contains("takes one of its versions"),
            "{err:#}"
        );
    }

    // ── numbers given for text or names (issue #575) ──────────

    fn parsed(yaml: &str) -> serde_norway::Value {
        serde_norway::from_str(yaml).unwrap()
    }

    /// Resolves `value` for the field `name` of `meta`: its payload, or the
    /// whole error as text.
    fn resolve_one(
        meta: &EditMeta,
        name: &str,
        value: serde_norway::Value,
    ) -> std::result::Result<serde_json::Value, String> {
        let scalars = BTreeMap::from([(name.to_string(), value)]);
        resolve_custom_fields(&scalars, &[], meta)
            .map(|out| out.into_values().next().unwrap())
            .map_err(|err| format!("{err:#}"))
    }

    /// A screen with the one list field `Flags` of `items`.
    fn list_meta(items: Option<&str>) -> EditMeta {
        meta_with_schema(
            "customfield_1",
            "Flags",
            EditMetaSchema {
                kind: "array".to_string(),
                items: items.map(str::to_string),
                ..EditMetaSchema::default()
            },
        )
    }

    /// Asserts that `outcome` refused the number `read_as` for `field`.
    fn assert_asks_for_quotes(
        outcome: std::result::Result<serde_json::Value, String>,
        read_as: &str,
        field: &str,
    ) {
        let err = outcome.expect_err(field);
        let expected =
            format!("the number {read_as} for field '{field}' must be written in quotes");
        assert!(err.contains(&expected), "{err}");
    }

    #[test]
    fn only_a_whole_number_stands_for_text() {
        let number =
            |written: &str| serde_norway::from_str::<serde_norway::Number>(written).unwrap();
        for (written, text) in [
            ("0", "0"),
            ("10200", "10200"),
            ("-1", "-1"),
            ("18446744073709551615", "18446744073709551615"),
        ] {
            assert_eq!(number_as_text(&number(written), "F").unwrap(), text);
        }
        for (written, read_as) in [
            ("2.10", "2.1"),
            ("1.0", "1.0"),
            ("1e5", "100000.0"),
            (".5", "0.5"),
            (".inf", ".inf"),
            (".nan", ".nan"),
        ] {
            let err = number_as_text(&number(written), "F")
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with(&format!(
                    "the number {read_as} for field 'F' must be written in quotes"
                )),
                "{written}: {err}"
            );
        }
    }

    #[test]
    fn a_decimal_never_selects_a_component_or_version() {
        let offered: &[(&str, &str)] = &[("21", "2.1"), ("210", "2.10")];
        let components = components_meta(offered);
        let versions = |custom: Option<&str>| {
            let meta = meta_with_schema(
                "customfield_31",
                "Found in",
                EditMetaSchema {
                    kind: "array".to_string(),
                    items: Some("version".to_string()),
                    custom: custom.map(str::to_string),
                    ..EditMetaSchema::default()
                },
            );
            offering(meta, "customfield_31", offered)
        };
        let lists = [
            (components, "Components"),
            // Fix versions and Affects versions, and a multi-version picker.
            (versions(None), "Found in"),
            (
                versions(Some(
                    "com.atlassian.jira.plugin.system.customfieldtypes:multiversion",
                )),
                "Found in",
            ),
        ];
        for (meta, name) in &lists {
            for value in [
                parsed("[2.10]"),
                // As `--set-field` gives it.
                text("[2.10]"),
                text("['2.1', 2.10]"),
                parsed("[{name: 2.10}]"),
                text("[{name: 2.10}]"),
                // A decimal name does not fall back to the ID, nor is a
                // decimal ID passed over for the name.
                parsed("[{name: 2.10, id: '21'}]"),
                parsed("[{name: '2.10', id: 2.10}]"),
                parsed("[{id: 2.10}]"),
                // One number given as the whole list.
                parsed("2.10"),
                // As an MCP field map gives it.
                serde_norway::to_value(serde_json::json!([2.10])).unwrap(),
            ] {
                assert_asks_for_quotes(resolve_one(meta, name, value), "2.1", name);
            }
            // Quoted text names the one written, and a whole number is an ID.
            for (value, ids) in [
                (parsed("['2.10']"), serde_json::json!([{"id": "210"}])),
                (parsed("'2.10'"), serde_json::json!([{"id": "210"}])),
                (text("[\"2.10\"]"), serde_json::json!([{"id": "210"}])),
                (
                    text("2.10, 2.1"),
                    serde_json::json!([{"id": "210"}, {"id": "21"}]),
                ),
                (
                    parsed("[{name: '2.10'}, 21]"),
                    serde_json::json!([{"id": "210"}, {"id": "21"}]),
                ),
                (parsed("210"), serde_json::json!([{"id": "210"}])),
            ] {
                assert_eq!(resolve_one(meta, name, value.clone()), Ok(ids), "{value:?}");
            }
        }
    }

    #[test]
    fn a_boolean_in_a_mapping_is_not_passed_over_for_the_other_entry() {
        let meta = components_meta(&[("20", "True"), ("21", "Backend")]);
        for yaml in [
            "[{name: True, id: '21'}]",
            "[{name: 'True', id: false}]",
            "[{id: true}]",
        ] {
            let err = resolve_one(&meta, "Components", parsed(yaml)).unwrap_err();
            assert!(
                err.contains("for field 'Components' must be written in quotes"),
                "{yaml}: {err}"
            );
        }
        assert_eq!(
            resolve_one(&meta, "Components", parsed("[{name: 'True', id: '21'}]")),
            Ok(serde_json::json!([{"id": "20"}]))
        );
    }

    #[test]
    fn a_decimal_never_selects_a_version_in_a_single_picker() {
        let meta = version_meta(&[("21", "2.1"), ("210", "2.10")]);
        for value in [
            parsed("2.10"),
            parsed("{name: 2.10}"),
            text("{name: 2.10}"),
            parsed("{id: 2.10}"),
            serde_norway::to_value(serde_json::json!(2.10)).unwrap(),
        ] {
            assert_asks_for_quotes(
                resolve_one(&meta, "Target version", value),
                "2.1",
                "Target version",
            );
        }
        // Text, as `--set-field` gives it, is not a number.
        for value in [text("2.10"), text("{name: '2.10'}")] {
            assert_eq!(
                resolve_one(&meta, "Target version", value),
                Ok(serde_json::json!({"id": "210"}))
            );
        }
    }

    #[test]
    fn a_decimal_is_never_taken_as_an_option_or_a_label() {
        const RADIO: &str = "com.atlassian.jira.plugin.system.customfieldtypes:radiobuttons";
        let offered = &["2.1", "2.10", "2024"];
        let radio = meta_with_schema(
            "customfield_1",
            "Flags",
            EditMetaSchema {
                kind: "string".to_string(),
                custom: Some(RADIO.to_string()),
                ..EditMetaSchema::default()
            },
        );
        let mut singles = vec![
            meta_with_allowed("customfield_1", "Flags", "option", offered),
            radio,
        ];
        for meta in &mut singles {
            meta.fields.get_mut("customfield_1").unwrap().allowed_values =
                offered.map(str::to_string).to_vec();
            assert_asks_for_quotes(resolve_one(meta, "Flags", parsed("2.10")), "2.1", "Flags");
            for (value, sent) in [(parsed("'2.10'"), "2.10"), (parsed("2024"), "2024")] {
                assert_eq!(
                    resolve_one(meta, "Flags", value),
                    Ok(serde_json::json!({ "value": sent }))
                );
            }
        }
        // Labels, a list of strings, and a multi-select.
        let labels = |value| resolve_one(&labels_meta(), "Labels", value);
        for value in [parsed("[a, 2.10]"), text("[a, 2.10]"), parsed("2.10")] {
            assert_asks_for_quotes(labels(value), "2.1", "Labels");
        }
        assert_eq!(
            labels(parsed("['2.10', 2024]")),
            Ok(serde_json::json!(["2.10", "2024"]))
        );
        assert_eq!(labels(text("2.10")), Ok(serde_json::json!(["2.10"])));
        for items in [Some("string"), Some("option"), None] {
            let meta = list_meta(items);
            assert_asks_for_quotes(
                resolve_one(&meta, "Flags", parsed("[2.10]")),
                "2.1",
                "Flags",
            );
            assert!(resolve_one(&meta, "Flags", parsed("['2.10', 7]")).is_ok());
        }
    }

    #[test]
    fn a_text_field_refuses_a_decimal_and_a_number_field_takes_one() {
        let meta = meta(&[
            ("customfield_1", "Code name", "string", None),
            ("customfield_2", "Points", "number", None),
        ]);
        assert_asks_for_quotes(
            resolve_one(&meta, "Code name", parsed("2.10")),
            "2.1",
            "Code name",
        );
        assert_eq!(
            resolve_one(&meta, "Code name", parsed("'2.10'")),
            Ok(serde_json::json!("2.10"))
        );
        // Issue #594: Jira refuses a number for a text field, so a whole
        // number is sent as its digits.
        for (yaml, sent) in [("2024", "2024"), ("-7", "-7"), ("'007'", "007")] {
            assert_eq!(
                resolve_one(&meta, "Code name", parsed(yaml)),
                Ok(serde_json::json!(sent))
            );
        }
        // Issue #627: it refuses a boolean there too.
        for word in ["true", "false"] {
            assert_eq!(
                resolve_one(&meta, "Code name", parsed(word)),
                Ok(serde_json::json!(word))
            );
        }
        for value in [parsed("2.5"), text("2.5")] {
            assert_eq!(
                resolve_one(&meta, "Points", value),
                Ok(serde_json::json!(2.5))
            );
        }
    }

    #[test]
    fn an_issue_reference_refuses_a_decimal_key_or_id() {
        let meta = meta(&[("parent", "Parent", "issuelink", None)]);
        let parent = |yaml: &str| resolve_one(&meta, "Parent", parsed(yaml));
        for yaml in ["{key: 2.10}", "{id: 2.10}"] {
            assert_asks_for_quotes(parent(yaml), "2.1", "Parent");
        }
        assert_asks_for_quotes(
            resolve_one(&meta, "Parent", text("{id: 2.10}")),
            "2.1",
            "Parent",
        );
        assert_eq!(
            parent("{id: 10001}"),
            Ok(serde_json::json!({"id": "10001"}))
        );
        // The key decides; nothing else the mapping holds is read.
        assert_eq!(
            parent("{key: PROJ-1, id: 2.10}"),
            Ok(serde_json::json!({"key": "PROJ-1"}))
        );
    }

    #[test]
    fn a_date_given_a_decimal_still_says_what_it_got() {
        let meta = meta(&[("duedate", "Due date", "date", None)]);
        let err = resolve_one(&meta, "Due date", parsed("2.10")).unwrap_err();
        assert!(
            err.contains("expected a date written YYYY-MM-DD (e.g. 2026-12-24) for date field 'Due date', got 2.1"),
            "{err}"
        );
        let err = resolve_one(&meta, "Due date", parsed("true")).unwrap_err();
        assert!(err.contains("got true"), "{err}");
    }

    // ── clearing a field (issue #414) ─────────────────────────

    /// What an empty value sends for each field type the help says it
    /// clears: `null`, or `[]` for a list field. The CLI's `NAME=` arrives as
    /// null; an MCP field map gives `null` or `""`.
    #[test]
    fn an_empty_value_clears_every_field_type() {
        const SELECT: &str = "com.atlassian.jira.plugin.system.customfieldtypes:select";
        const RADIO: &str = "com.atlassian.jira.plugin.system.customfieldtypes:radiobuttons";
        const USER: &str = "com.atlassian.jira.plugin.system.customfieldtypes:userpicker";
        const MULTI_USER: &str =
            "com.atlassian.jira.plugin.system.customfieldtypes:multiuserpicker";
        let schema = |kind: &str, items: Option<&str>, custom: Option<&str>| EditMetaSchema {
            kind: kind.to_string(),
            items: items.map(str::to_string),
            custom: custom.map(str::to_string),
            ..EditMetaSchema::default()
        };
        let null = serde_json::Value::Null;
        let empty = serde_json::json!([]);
        let cases = [
            ("Team", schema("option", None, Some(SELECT)), &null),
            ("Choice", schema("string", None, Some(RADIO)), &null),
            ("Parent", schema("issuelink", None, None), &null),
            ("Points", schema("number", None, None), &null),
            ("Due", schema("date", None, None), &null),
            ("When", schema("datetime", None, None), &null),
            ("Target", schema("version", None, None), &null),
            ("Reviewer", schema("user", None, Some(USER)), &null),
            (
                "Reviewers",
                schema("array", Some("user"), Some(MULTI_USER)),
                &empty,
            ),
            ("Labels", schema("array", Some("string"), None), &empty),
            ("Flags", schema("array", Some("option"), None), &empty),
            (
                "Components",
                schema("array", Some("component"), None),
                &empty,
            ),
            (
                "Fix versions",
                schema("array", Some("version"), None),
                &empty,
            ),
        ];
        for (name, schema, expected) in cases {
            let mut meta = meta_with_schema("customfield_1", name, schema);
            // A listed option list must not refuse the clear.
            meta.fields.get_mut("customfield_1").unwrap().allowed_values =
                vec!["Red".to_string(), "Blue".to_string()];
            for value in [serde_norway::Value::Null, text(""), text("  ")] {
                let scalars = BTreeMap::from([(name.to_string(), value.clone())]);
                let out = resolve_custom_fields(&scalars, &[], &meta).map_err(|e| e.to_string());
                assert_eq!(
                    out.as_ref().map(|out| &out["customfield_1"]),
                    Ok(expected),
                    "{name} = {value:?}"
                );
            }
        }
    }

    #[test]
    fn clears_only_null_and_blank_text() {
        assert!(clears(&serde_norway::Value::Null));
        assert!(clears(&text("")));
        assert!(clears(&text(" \t")));
        assert!(!clears(&text("Red")));
        assert!(!clears(&serde_norway::Value::Number(0.into())));
        assert!(!clears(&serde_norway::Value::Bool(false)));
        assert!(!clears(&serde_norway::from_str("[]").unwrap()));
    }

    #[test]
    fn a_text_field_takes_an_empty_value_as_written() {
        let meta = meta(&[("customfield_1", "Code name", "string", None)]);
        let resolve = |value| {
            let scalars = BTreeMap::from([("Code name".to_string(), value)]);
            resolve_custom_fields(&scalars, &[], &meta).unwrap()["customfield_1"].clone()
        };
        assert_eq!(resolve(serde_norway::Value::Null), serde_json::Value::Null);
        assert_eq!(resolve(text("")), serde_json::json!(""));
    }

    #[test]
    fn an_empty_value_does_not_make_an_unsupported_type_settable() {
        let meta = meta_with_schema(
            "customfield_1",
            "Files",
            EditMetaSchema {
                kind: "array".to_string(),
                items: Some("attachment".to_string()),
                ..EditMetaSchema::default()
            },
        );
        let scalars = BTreeMap::from([("Files".to_string(), serde_norway::Value::Null)]);
        let err = resolve_custom_fields(&scalars, &[], &meta).unwrap_err();
        assert!(
            format!("{err:#}").contains("Unsupported field type 'array of attachment'"),
            "{err:#}"
        );
    }

    #[test]
    fn an_option_still_checks_a_value_that_does_not_clear() {
        let meta = meta_with_allowed("customfield_1", "Team", "option", &["Red"]);
        let scalars = BTreeMap::from([("Team".to_string(), text("Green"))]);
        let err = resolve_custom_fields(&scalars, &[], &meta).unwrap_err();
        assert!(
            format!("{err:#}").contains("'Green' is not an allowed option"),
            "{err:#}"
        );
        let scalars = BTreeMap::from([("Team".to_string(), text("Red"))]);
        assert_eq!(
            resolve_custom_fields(&scalars, &[], &meta).unwrap()["customfield_1"],
            serde_json::json!({"value": "Red"})
        );
    }

    // ── spellings YAML reads by value (issue #593) ────────────

    /// Resolves `--set-field "NAME=VALUE"` against `meta`.
    fn resolve_argument(
        meta: &EditMeta,
        argument: &str,
    ) -> std::result::Result<serde_json::Value, String> {
        let (name, value) = parse_set_field(argument).unwrap();
        resolve_one(meta, &name, value)
    }

    #[test]
    fn flow_text_keeps_numbers_and_booleans_as_written() {
        let strings = list_meta(Some("string"));
        assert_eq!(
            resolve_argument(
                &strings,
                "Flags=[0x10, 0o17, 0b11, +5, -0, True, TRUE, False]"
            ),
            Ok(serde_json::json!([
                "0x10", "0o17", "0b11", "+5", "-0", "True", "TRUE", "False"
            ]))
        );
        // Written as they read, they are as before.
        assert_eq!(
            resolve_argument(&strings, "Flags=[16, -5, true, false, '0x10', 007]"),
            Ok(serde_json::json!([
                "16", "-5", "true", "false", "0x10", "007"
            ]))
        );
        assert_eq!(
            resolve_argument(&list_meta(Some("option")), "Flags=[+5, True]"),
            Ok(serde_json::json!([{"value": "+5"}, {"value": "True"}]))
        );
        // A decimal is still refused.
        assert_asks_for_quotes(resolve_argument(&strings, "Flags=[+2.10]"), "2.1", "Flags");
    }

    #[test]
    fn a_number_written_another_way_selects_no_other_version_or_component() {
        // Each of 16 and 5 is both a name and an ID the screen lists.
        let offered: &[(&str, &str)] = &[("16", "5"), ("5", "16")];
        let components = components_meta(offered);
        for value in ["[0x10]", "[+5]", "[{name: 0x10}]", "[{id: 0x10}]"] {
            let err = resolve_argument(&components, &format!("Components={value}")).unwrap_err();
            assert!(
                err.contains("takes one of its components"),
                "{value}: {err}"
            );
        }
        let versions = version_meta(offered);
        for value in ["{name: +5}", "{id: 0x10}"] {
            let err = resolve_argument(&versions, &format!("Target version={value}")).unwrap_err();
            assert!(err.contains("takes one of its versions"), "{value}: {err}");
        }
        // A name written that way is that name, a boolean's spelling too.
        let named = components_meta(&[("20", "0x10"), ("21", "True")]);
        assert_eq!(
            resolve_argument(&named, "Components=[0x10, {name: True}]"),
            Ok(serde_json::json!([{"id": "20"}, {"id": "21"}]))
        );
        assert_eq!(
            resolve_argument(&version_meta(&[("20", "+5")]), "Target version={name: +5}"),
            Ok(serde_json::json!({"id": "20"}))
        );
    }

    #[test]
    fn a_number_field_reads_a_signed_number_and_refuses_other_spellings() {
        let meta = meta(&[("customfield_2", "Points", "number", None)]);
        for (written, sent) in [("+5", 5), ("-0", 0)] {
            assert_eq!(
                resolve_one(&meta, "Points", text(written)),
                Ok(serde_json::json!(sent))
            );
        }
        let err = resolve_one(&meta, "Points", text("0x10")).unwrap_err();
        assert!(err.contains("got '0x10'"), "{err}");
    }

    #[test]
    fn an_issue_reference_keeps_a_key_or_id_as_written() {
        let meta = meta(&[("parent", "Parent", "issuelink", None)]);
        assert_eq!(
            resolve_argument(&meta, "Parent={id: 0x10}"),
            Ok(serde_json::json!({"id": "0x10"}))
        );
        assert_eq!(
            resolve_argument(&meta, "Parent={key: +5}"),
            Ok(serde_json::json!({"key": "+5"}))
        );
    }

    #[test]
    fn a_raw_adf_document_written_as_text_keeps_its_json_values() {
        let value = flow_collection(
            "{type: doc, version: +1, content: [{type: table, attrs: \
             {isNumberColumnEnabled: True}}]}",
        )
        .unwrap();
        assert_eq!(value["version"], serde_norway::Value::Number(1.into()));
        assert_eq!(
            value["content"][0]["attrs"]["isNumberColumnEnabled"],
            serde_norway::Value::Bool(true)
        );
    }

    // ── two values for one field (issue #599) ─────────────────

    fn assert_set_twice(
        result: Result<BTreeMap<String, serde_json::Value>>,
        first: &str,
        second: &str,
        field: &str,
    ) {
        let err = format!("{:#}", result.unwrap_err());
        let expected = format!("{first} and {second} both set field {field}; give it only once");
        assert_eq!(err, expected);
    }

    #[test]
    fn a_field_given_by_its_name_and_its_id_is_refused() {
        let meta = meta(&[
            ("customfield_1", "Points", "number", None),
            ("customfield_2", "Zone", "string", None),
        ]);
        let scalars = |entries: &[(&str, &str)]| {
            entries
                .iter()
                .map(|(name, value)| ((*name).to_string(), text(value)))
                .collect::<BTreeMap<_, _>>()
        };
        // Whichever sorts later, and even where the two agree.
        for (name, id, field) in [
            ("Points", "customfield_1", "'Points' (customfield_1)"),
            ("Zone", "customfield_2", "'Zone' (customfield_2)"),
        ] {
            for values in [("5", "8"), ("8", "8"), ("", "8")] {
                let given = scalars(&[(name, values.0), (id, values.1)]);
                let (first, second) = if name < id { (name, id) } else { (id, name) };
                assert_set_twice(
                    resolve_custom_fields(&given, &[], &meta),
                    &format!("`{first}`"),
                    &format!("`{second}`"),
                    field,
                );
            }
        }
        let different = scalars(&[("Points", "5"), ("customfield_2", "x")]);
        assert_eq!(
            resolve_custom_fields(&different, &[], &meta).unwrap().len(),
            2
        );
    }

    #[test]
    fn a_rich_text_field_given_twice_is_refused() {
        let meta = meta(&[("customfield_1", "Notes", "string", Some(CUSTOM_TEXTAREA))]);
        let section = |name: &str, id: &str| CustomFieldSection {
            name: name.to_string(),
            id: id.to_string(),
            body: "Text".to_string(),
        };
        let entry = BTreeMap::from([("customfield_1".to_string(), text("Other"))]);
        assert_set_twice(
            resolve_custom_fields(&entry, &[section("Notes", "customfield_1")], &meta),
            "`customfield_1`",
            "the body section `Notes`",
            "'Notes' (customfield_1)",
        );
        // One section is found by its ID, the other by its name.
        assert_set_twice(
            resolve_custom_fields(
                &BTreeMap::new(),
                &[
                    section("Old name", "customfield_1"),
                    section("Notes", "customfield_9"),
                ],
                &meta,
            ),
            "the body section `Old name`",
            "the body section `Notes`",
            "'Notes' (customfield_1)",
        );
    }

    // ── Time tracking, cascading selects, and sprints (issue #763) ──

    fn timetracking_meta() -> EditMeta {
        meta_with_schema(
            "timetracking",
            "Time tracking",
            EditMetaSchema {
                kind: "timetracking".to_string(),
                system: Some("timetracking".to_string()),
                ..EditMetaSchema::default()
            },
        )
    }

    fn cascading_meta(options: Vec<CreateMetaAllowedValue>) -> EditMeta {
        let mut editmeta = meta_with_schema(
            "customfield_10055",
            "Region",
            EditMetaSchema {
                kind: "option-with-child".to_string(),
                custom: Some(
                    "com.atlassian.jira.plugin.system.customfieldtypes:cascadingselect".to_string(),
                ),
                ..EditMetaSchema::default()
            },
        );
        editmeta
            .fields
            .get_mut("customfield_10055")
            .unwrap()
            .cascading_options = options;
        editmeta
    }

    fn sample_cascading_options() -> Vec<CreateMetaAllowedValue> {
        vec![
            CreateMetaAllowedValue {
                id: Some("10100".to_string()),
                value: Some("Europe".to_string()),
                children: vec![
                    CreateMetaAllowedValue {
                        id: Some("10101".to_string()),
                        value: Some("France".to_string()),
                        children: Vec::new(),
                    },
                    CreateMetaAllowedValue {
                        id: Some("10102".to_string()),
                        value: Some("Germany".to_string()),
                        children: Vec::new(),
                    },
                ],
            },
            CreateMetaAllowedValue {
                id: Some("10200".to_string()),
                value: Some("Antarctica".to_string()),
                children: Vec::new(),
            },
        ]
    }

    fn sprint_meta() -> EditMeta {
        meta_with_schema(
            "customfield_10020",
            "Sprint",
            EditMetaSchema {
                kind: "array".to_string(),
                items: Some("json".to_string()),
                custom: Some(SPRINT_CUSTOM_TYPE.to_string()),
                ..EditMetaSchema::default()
            },
        )
    }

    #[test]
    fn timetracking_accepts_estimates_in_camel_and_snake_case() {
        let editmeta = timetracking_meta();
        let out = resolve_set_field(
            "Time tracking={originalEstimate: 1w 2d, remainingEstimate: 4d}",
            &editmeta,
        )
        .unwrap();
        assert_eq!(
            out,
            serde_json::json!({"originalEstimate": "1w 2d", "remainingEstimate": "4d"})
        );

        let snake = resolve_set_field(
            "Time tracking={original_estimate: 2h, remaining_estimate: 30m}",
            &editmeta,
        )
        .unwrap();
        assert_eq!(
            snake,
            serde_json::json!({"originalEstimate": "2h", "remainingEstimate": "30m"})
        );

        // Single estimate only, and whole-number duration (`0`).
        let orig_only =
            resolve_set_field("Time tracking={originalEstimate: 3h}", &editmeta).unwrap();
        assert_eq!(orig_only, serde_json::json!({"originalEstimate": "3h"}));
        let zero = resolve_set_field("Time tracking={remainingEstimate: 0}", &editmeta).unwrap();
        assert_eq!(zero, serde_json::json!({"remainingEstimate": "0"}));
    }

    #[test]
    fn timetracking_ignores_read_only_keys_from_jira_read() {
        let editmeta = timetracking_meta();
        let yaml: serde_norway::Value = serde_norway::from_str(
            "originalEstimate: 2h\noriginalEstimateSeconds: 7200\nremainingEstimate: 1h\n\
             remainingEstimateSeconds: 3600\ntimeSpent: 1h\ntimeSpentSeconds: 3600\n",
        )
        .unwrap();
        let scalars = BTreeMap::from([("Time tracking".to_string(), yaml)]);
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(
            out["timetracking"],
            serde_json::json!({"originalEstimate": "2h", "remainingEstimate": "1h"})
        );
    }

    #[test]
    fn timetracking_clears_whole_field_or_individual_estimate() {
        let editmeta = timetracking_meta();
        let cleared = resolve_set_field("Time tracking=", &editmeta).unwrap();
        assert_eq!(
            cleared,
            serde_json::json!({"originalEstimate": "", "remainingEstimate": ""})
        );

        let clear_rem = resolve_set_field(
            "Time tracking={originalEstimate: 2h, remainingEstimate: null}",
            &editmeta,
        )
        .unwrap();
        assert_eq!(
            clear_rem,
            serde_json::json!({"originalEstimate": "2h", "remainingEstimate": ""})
        );
    }

    #[test]
    fn timetracking_rejects_bad_keys_duplicates_empty_and_non_mappings() {
        let editmeta = timetracking_meta();
        // Plain scalar is refused so originalEstimate vs remainingEstimate is unambiguous.
        let err = resolve_set_field("Time tracking=2h", &editmeta).unwrap_err();
        assert!(format!("{err:#}").contains("originalEstimate"), "{err:#}");

        // Unknown key refused.
        let err = resolve_set_field("Time tracking={estimate: 2h}", &editmeta).unwrap_err();
        assert!(
            format!("{err:#}").contains("unknown key 'estimate'"),
            "{err:#}"
        );

        // Both camel and snake case refused.
        let err = resolve_set_field(
            "Time tracking={originalEstimate: 2h, original_estimate: 3h}",
            &editmeta,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("not both"), "{err:#}");

        // Decimal duration refused.
        let err =
            resolve_set_field("Time tracking={originalEstimate: 1.5}", &editmeta).unwrap_err();
        assert!(format!("{err:#}").contains("written in quotes"), "{err:#}");

        // Non-string duration (e.g. boolean) refused.
        let err =
            resolve_set_field("Time tracking={originalEstimate: true}", &editmeta).unwrap_err();
        assert!(format!("{err:#}").contains("duration string"), "{err:#}");

        // Read-only keys only / empty mapping returns EmptyTimeTracking.
        let err = resolve_set_field("Time tracking={timeSpent: 1h}", &editmeta).unwrap_err();
        assert!(err.downcast_ref::<EmptyTimeTracking>().is_some());
        assert!(format!("{err:#}").contains("has no estimates to set"));
        let err = resolve_set_field("Time tracking={}", &editmeta).unwrap_err();
        assert!(err.downcast_ref::<EmptyTimeTracking>().is_some());
        assert!(format!("{err:#}").contains("originalEstimate"));

        // Non-string mapping key refused.
        let mut map = serde_norway::Mapping::new();
        map.insert(
            serde_norway::Value::from(1),
            serde_norway::Value::from("2h"),
        );
        let scalars = BTreeMap::from([(
            "Time tracking".to_string(),
            serde_norway::Value::Mapping(map),
        )]);
        let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
        assert!(
            format!("{err:#}").contains("expected string keys"),
            "{err:#}"
        );
    }

    #[test]
    fn cascading_select_accepts_parent_only_flat_nested_id_and_clear() {
        let editmeta = cascading_meta(sample_cascading_options());

        // Plain string → parent only.
        let out = resolve_set_field("Region=Europe", &editmeta).unwrap();
        assert_eq!(out, serde_json::json!({"value": "Europe"}));

        // Flat `{value, child}`.
        let out = resolve_set_field("Region={value: Europe, child: France}", &editmeta).unwrap();
        assert_eq!(
            out,
            serde_json::json!({"value": "Europe", "child": {"value": "France"}})
        );

        // Nested Jira shape `{value, child: {value}}`.
        let out = resolve_set_field("Region={value: Europe, child: {value: Germany}}", &editmeta)
            .unwrap();
        assert_eq!(
            out,
            serde_json::json!({"value": "Europe", "child": {"value": "Germany"}})
        );

        // IDs.
        let out =
            resolve_set_field("Region={id: '10100', child: {id: '10101'}}", &editmeta).unwrap();
        assert_eq!(
            out,
            serde_json::json!({"id": "10100", "child": {"id": "10101"}})
        );

        // Clearing child with `child: null` emits parent only.
        let out = resolve_set_field("Region={value: Europe, child: null}", &editmeta).unwrap();
        assert_eq!(out, serde_json::json!({"value": "Europe"}));

        // Raw Jira object with both `value` and `id` prefers `value`.
        let raw: serde_norway::Value = serde_norway::from_str(
            "self: https://example.atlassian.net/x\nid: '10100'\nvalue: Europe\n\
             child:\n  self: https://example.atlassian.net/y\n  id: '10101'\n  value: France\n",
        )
        .unwrap();
        let scalars = BTreeMap::from([("Region".to_string(), raw)]);
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(
            out["customfield_10055"],
            serde_json::json!({"value": "Europe", "child": {"value": "France"}})
        );

        // Clearing the whole field sends `null`.
        let cleared = resolve_set_field("Region=", &editmeta).unwrap();
        assert_eq!(cleared, serde_json::Value::Null);
    }

    #[test]
    fn cascading_select_validates_options_and_rejects_bad_inputs() {
        let editmeta = cascading_meta(sample_cascading_options());

        // Unknown parent value.
        let err = resolve_set_field("Region=Asia", &editmeta).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("'Asia' is not an allowed option"), "{msg}");
        assert!(msg.contains("Europe, Antarctica"), "{msg}");

        // Unknown parent ID.
        let err = resolve_set_field("Region={id: '99999'}", &editmeta).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("option ID '99999' is not an allowed option"),
            "{msg}"
        );
        assert!(msg.contains("Europe (10100)"), "{msg}");

        // Parent with no children given a child.
        let err =
            resolve_set_field("Region={value: Antarctica, child: Pole}", &editmeta).unwrap_err();
        assert!(
            format!("{err:#}").contains("parent option 'Antarctica' has no child options"),
            "{err:#}"
        );

        // Unknown child value.
        let err =
            resolve_set_field("Region={value: Europe, child: Brazil}", &editmeta).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("'Brazil' is not an allowed child option"),
            "{msg}"
        );
        assert!(msg.contains("France, Germany"), "{msg}");

        // Unknown child ID.
        let err =
            resolve_set_field("Region={id: '10100', child: {id: '99999'}}", &editmeta).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("child option ID '99999' is not an allowed child option"),
            "{msg}"
        );
        assert!(msg.contains("France (10101)"), "{msg}");

        // Unknown key in parent or child mapping.
        let err = resolve_set_field("Region={parent: Europe}", &editmeta).unwrap_err();
        assert!(
            format!("{err:#}").contains("unknown key 'parent'"),
            "{err:#}"
        );
        let err = resolve_set_field("Region={value: Europe, child: {name: France}}", &editmeta)
            .unwrap_err();
        assert!(format!("{err:#}").contains("unknown key 'name'"), "{err:#}");

        // Missing value/id in parent or child mapping.
        let err = resolve_set_field("Region={}", &editmeta).unwrap_err();
        assert!(
            format!("{err:#}").contains("expected `value` or `id`"),
            "{err:#}"
        );
        let err = resolve_set_field("Region={value: Europe, child: {}}", &editmeta).unwrap_err();
        assert!(
            format!("{err:#}").contains("expected `value` or `id`"),
            "{err:#}"
        );
        // Non-string value or child sequence refused.
        let err = resolve_set_field("Region={value: [a]}", &editmeta).unwrap_err();
        assert!(
            format!("{err:#}").contains("expected a string `value`"),
            "{err:#}"
        );
        let err = resolve_set_field("Region={value: Europe, child: [a]}", &editmeta).unwrap_err();
        assert!(
            format!("{err:#}").contains("expected a child option value"),
            "{err:#}"
        );
        // Option with ID only (no display value) formats cleanly in errors.
        let id_only_meta = cascading_meta(vec![CreateMetaAllowedValue {
            id: Some("10300".to_string()),
            value: None,
            children: Vec::new(),
        }]);
        let err = resolve_set_field("Region={id: '99999'}", &id_only_meta).unwrap_err();
        assert!(format!("{err:#}").contains("10300"), "{err:#}");

        // Unquoted decimal refused.
        let err = resolve_set_field("Region={value: 2.10}", &editmeta).unwrap_err();
        assert!(format!("{err:#}").contains("written in quotes"), "{err:#}");

        // Non-string mapping key refused.
        let mut map = serde_norway::Mapping::new();
        map.insert(
            serde_norway::Value::from(1),
            serde_norway::Value::from("Europe"),
        );
        let scalars = BTreeMap::from([("Region".to_string(), serde_norway::Value::Mapping(map))]);
        let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
        assert!(
            format!("{err:#}").contains("expected string keys"),
            "{err:#}"
        );

        // Sequence for cascading select or child refused.
        let scalars = BTreeMap::from([(
            "Region".to_string(),
            serde_norway::Value::Sequence(vec!["Europe".into()]),
        )]);
        assert!(resolve_custom_fields(&scalars, &[], &editmeta).is_err());

        // When screen lists no cascading_options, values pass through.
        let open_meta = cascading_meta(Vec::new());
        let out = resolve_set_field("Region={value: Custom, child: Sub}", &open_meta).unwrap();
        assert_eq!(
            out,
            serde_json::json!({"value": "Custom", "child": {"value": "Sub"}})
        );
    }

    #[test]
    fn sprint_accepts_numeric_id_mapping_open_list_and_clear() {
        let editmeta = sprint_meta();

        // Bare number and string digits.
        let scalars = BTreeMap::from([("Sprint".to_string(), serde_norway::Value::from(42))]);
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(out["customfield_10020"], serde_json::json!(42));

        let out = resolve_set_field("Sprint=42", &editmeta).unwrap();
        assert_eq!(out, serde_json::json!(42));

        // Mapping `{id: 42}` and single-element list `[42]`.
        let out =
            resolve_set_field("Sprint={id: 42, name: Sprint 2, state: active}", &editmeta).unwrap();
        assert_eq!(out, serde_json::json!(42));

        let out = resolve_set_field("Sprint=[42]", &editmeta).unwrap();
        assert_eq!(out, serde_json::json!(42));

        // Read sprint list with closed history + one active/future sprint picks the open one.
        let list: serde_norway::Value = serde_norway::from_str(
            "- id: 12\n  name: Sprint 1\n  state: closed\n- id: 15\n  name: Sprint 2\n  state: active\n",
        )
        .unwrap();
        let scalars = BTreeMap::from([("Sprint".to_string(), list)]);
        let out = resolve_custom_fields(&scalars, &[], &editmeta).unwrap();
        assert_eq!(out["customfield_10020"], serde_json::json!(15));

        // Clearing via empty `--set-field`, `null`, or `[]` sends `null` (not `[]`).
        for input in ["Sprint=", "Sprint=[]"] {
            let cleared = resolve_set_field(input, &editmeta).unwrap();
            assert_eq!(cleared, serde_json::Value::Null, "{input}");
        }
    }

    #[test]
    fn sprint_rejects_invalid_ids_closed_only_and_multiple_sprints() {
        let editmeta = sprint_meta();

        for bad in [
            "Sprint=0",
            "Sprint=-1",
            "Sprint=1.5",
            "Sprint=Sprint 2",
            "Sprint=0x10",
        ] {
            let err = resolve_set_field(bad, &editmeta).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("positive numeric sprint ID"), "{bad}: {msg}");
            assert!(msg.contains("jira sprint list"), "{bad}: {msg}");
        }

        // Boolean / negative YAML number refused.
        for bad in [
            serde_norway::Value::Bool(true),
            serde_norway::Value::from(0),
            serde_norway::Value::from(-5),
            serde_norway::Value::from(1.5),
        ] {
            let scalars = BTreeMap::from([("Sprint".to_string(), bad.clone())]);
            assert!(
                resolve_custom_fields(&scalars, &[], &editmeta).is_err(),
                "{bad:?}"
            );
        }

        // Mapping missing `id` or with structured `id` refused.
        let err = resolve_set_field("Sprint={name: Sprint 2}", &editmeta).unwrap_err();
        assert!(format!("{err:#}").contains("mapping with `id`"), "{err:#}");
        let err = resolve_set_field("Sprint={id: [1]}", &editmeta).unwrap_err();
        assert!(format!("{err:#}").contains("structured value"), "{err:#}");

        // Closed-only sprint list and closed sprint mapping return ClosedSprintsOnly.
        let closed_list: serde_norway::Value =
            serde_norway::from_str("- id: 12\n  name: Sprint 1\n  state: closed\n").unwrap();
        let err = resolve_custom_fields(
            &BTreeMap::from([("Sprint".to_string(), closed_list)]),
            &[],
            &editmeta,
        )
        .unwrap_err();
        assert!(err.downcast_ref::<ClosedSprintsOnly>().is_some());
        assert!(format!("{err:#}").contains("only lists closed sprints"));

        let err = resolve_set_field("Sprint={id: 12, state: closed}", &editmeta).unwrap_err();
        assert!(err.downcast_ref::<ClosedSprintsOnly>().is_some());
        assert!(format!("{err:#}").contains("jira sprint list"));

        // Future sprint in list is selected cleanly.
        let future_list: serde_norway::Value =
            serde_norway::from_str("- id: 20\n  name: Next\n  state: future\n").unwrap();
        let out = resolve_custom_fields(
            &BTreeMap::from([("Sprint".to_string(), future_list)]),
            &[],
            &editmeta,
        )
        .unwrap();
        assert_eq!(out["customfield_10020"], serde_json::json!(20));

        // Multiple plain IDs or multiple open sprints refused.
        let err = resolve_set_field("Sprint=[12, 15]", &editmeta).unwrap_err();
        assert!(
            format!("{err:#}").contains("single numeric sprint ID"),
            "{err:#}"
        );

        let two_open: serde_norway::Value =
            serde_norway::from_str("- id: 15\n  state: active\n- id: 16\n  state: future\n")
                .unwrap();
        let err = resolve_custom_fields(
            &BTreeMap::from([("Sprint".to_string(), two_open)]),
            &[],
            &editmeta,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("non-closed sprints"), "{err:#}");
    }

    #[test]
    fn resolve_rich_text_edit_field_validates_screen_and_schema() {
        let mut screen = meta(&[
            (
                "customfield_10",
                "Acceptance Criteria",
                "string",
                Some(CUSTOM_TEXTAREA),
            ),
            ("customfield_20", "Story Points", "number", None),
        ]);
        screen.fields.insert(
            "description".to_string(),
            EditMetaField {
                name: "Description".to_string(),
                schema: crate::atlassian::jira_types::EditMetaSchema {
                    kind: "string".to_string(),
                    custom: None,
                    items: None,
                    system: Some("description".to_string()),
                },
                allowed_values: Vec::new(),
                allowed_options: Vec::new(),
                cascading_options: Vec::new(),
                required: false,
                has_default: false,
            },
        );
        screen.fields.insert(
            "environment".to_string(),
            EditMetaField {
                name: "Environment".to_string(),
                schema: crate::atlassian::jira_types::EditMetaSchema {
                    kind: "string".to_string(),
                    custom: None,
                    items: None,
                    system: Some("environment".to_string()),
                },
                allowed_values: Vec::new(),
                allowed_options: Vec::new(),
                cascading_options: Vec::new(),
                required: false,
                has_default: false,
            },
        );

        assert_eq!(
            resolve_rich_text_edit_field(&screen, "Acceptance Criteria", "--field").unwrap(),
            (
                "customfield_10".to_string(),
                "Acceptance Criteria".to_string()
            )
        );
        assert_eq!(
            resolve_rich_text_edit_field(&screen, "customfield_10", "--field").unwrap(),
            (
                "customfield_10".to_string(),
                "Acceptance Criteria".to_string()
            )
        );
        assert_eq!(
            resolve_rich_text_edit_field(&screen, "Environment", "--field").unwrap(),
            ("environment".to_string(), "Environment".to_string())
        );

        let empty = resolve_rich_text_edit_field(&screen, "   ", "--field")
            .unwrap_err()
            .to_string();
        assert_eq!(empty, "--field cannot be empty");

        for desc in ["description", "Description"] {
            let err = resolve_rich_text_edit_field(&screen, desc, "--field")
                .unwrap_err()
                .to_string();
            assert!(err.contains("omit --field"), "{err}");
        }

        let scalar = resolve_rich_text_edit_field(&screen, "Story Points", "--field")
            .unwrap_err()
            .to_string();
        assert!(scalar.contains("is not a rich-text field"), "{scalar}");

        let unknown = resolve_rich_text_edit_field(&screen, "Nope", "--field")
            .unwrap_err()
            .to_string();
        assert!(
            unknown.contains("Unknown custom field 'Nope'.")
                && unknown.contains("Fields on the edit screen:"),
            "{unknown}"
        );
    }

    #[tokio::test]
    async fn resolve_rich_text_read_field_handles_names_environment_and_team_managed_projects() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "id": "description",
                    "name": "Description",
                    "custom": false,
                    "schema": {"type": "string", "system": "description"}
                },
                {
                    "id": "environment",
                    "name": "Environment",
                    "custom": false,
                    "schema": {"type": "string", "system": "environment"}
                },
                {
                    "id": "customfield_10",
                    "name": "Acceptance Criteria",
                    "custom": true,
                    "schema": {"type": "string", "custom": CUSTOM_TEXTAREA},
                    "scope": {"type": "PROJECT", "project": {"id": "10001"}}
                },
                {
                    "id": "customfield_11",
                    "name": "Acceptance Criteria",
                    "custom": true,
                    "schema": {"type": "string", "custom": CUSTOM_TEXTAREA},
                    "scope": {"type": "PROJECT", "project": {"id": "10002"}}
                },
                {
                    "id": "customfield_20",
                    "name": "Duplicate Global",
                    "custom": true,
                    "schema": {"type": "string", "custom": CUSTOM_TEXTAREA}
                },
                {
                    "id": "customfield_21",
                    "name": "Duplicate Global",
                    "custom": true,
                    "schema": {"type": "string", "custom": CUSTOM_TEXTAREA}
                },
                {
                    "id": "customfield_30",
                    "name": "Story Points",
                    "custom": true,
                    "schema": {"type": "number"}
                },
                {
                    "id": "customfield_40",
                    "name": "Design Notes",
                    "custom": true,
                    "schema": {"type": "string", "custom": CUSTOM_TEXTAREA}
                }
            ])))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/proj-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "PROJ-1",
                "fields": {
                    "project": {"id": "10002"},
                    "environment": {"version": 1, "type": "doc", "content": []},
                    "customfield_11": {"version": 1, "type": "doc", "content": []},
                    "customfield_40": null
                }
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "token").unwrap();

        // Team-managed duplicate field names resolve to the issue's own project.
        let resolved =
            resolve_rich_text_read_field(&client, "proj-1", "Acceptance Criteria", "--field")
                .await
                .unwrap();
        assert_eq!(resolved.issue_key, "PROJ-1");
        assert_eq!(resolved.field_id, "customfield_11");
        assert!(resolved.value.is_some());

        // Case-insensitive single match and null value.
        let notes = resolve_rich_text_read_field(&client, "proj-1", "design notes", "--field")
            .await
            .unwrap();
        assert_eq!(notes.field_id, "customfield_40");
        assert!(notes.value.is_none());

        // System `environment` field.
        let env_field = resolve_rich_text_read_field(&client, "proj-1", "Environment", "--field")
            .await
            .unwrap();
        assert_eq!(env_field.field_id, "environment");

        // Refusals: empty, description, non-rich-text, unknown, and global ambiguity.
        assert_eq!(
            resolve_rich_text_read_field(&client, "proj-1", " ", "--field")
                .await
                .unwrap_err()
                .to_string(),
            "--field cannot be empty"
        );
        assert!(
            resolve_rich_text_read_field(&client, "proj-1", "Description", "--field")
                .await
                .unwrap_err()
                .to_string()
                .contains("omit --field")
        );
        assert!(
            resolve_rich_text_read_field(&client, "proj-1", "Story Points", "--field")
                .await
                .unwrap_err()
                .to_string()
                .contains("is not a rich-text field")
        );
        assert!(
            resolve_rich_text_read_field(&client, "proj-1", "Missing", "--field")
                .await
                .unwrap_err()
                .to_string()
                .contains("Unknown field `Missing`")
        );
        assert!(
            resolve_rich_text_read_field(&client, "proj-1", "Duplicate Global", "--field")
                .await
                .unwrap_err()
                .to_string()
                .contains("Ambiguous field name `Duplicate Global`")
        );
    }

    #[test]
    fn an_attachment_image_is_refused_as_such_or_left_to_the_caller() {
        // Issue rust-works/jiraiya#915.
        let editmeta = meta(&[("customfield_1", "Notes", "string", Some(CUSTOM_TEXTAREA))]);
        let adf = crate::test_support::broken_image_body().to_string();
        for value in ["![a](attachment:a.png)", adf.as_str()] {
            let scalars = BTreeMap::from([(
                "Notes".to_string(),
                serde_norway::Value::String(value.to_string()),
            )]);
            let err = resolve_custom_fields(&scalars, &[], &editmeta).unwrap_err();
            let message = format!("{err:#}");
            assert!(
                message.starts_with("Custom field 'Notes' (customfield_1) cannot be sent: Refused"),
                "{message}"
            );
            resolve_custom_fields_over(&scalars, &[], &editmeta).unwrap();
        }
    }

    #[test]
    fn a_document_for_a_field_that_is_not_rich_text_is_checked() {
        // Issue rust-works/jiraiya#914.
        let editmeta = meta(&[("customfield_1", "Code", "string", None)]);
        let scalars = |value: &serde_json::Value| {
            BTreeMap::from([("Code".to_string(), serde_norway::to_value(value).unwrap())])
        };
        let valid = crate::test_support::paragraph_body("a");
        let resolved = resolve_custom_fields(&scalars(&valid), &[], &editmeta).unwrap();
        assert_eq!(resolved["customfield_1"], valid);

        for (value, said) in [
            (
                crate::test_support::expand_in_panel_body("a"),
                "invalid ADF nesting",
            ),
            (
                crate::test_support::broken_image_body(),
                "Refused to send `attachment:a.png`",
            ),
        ] {
            let err = resolve_custom_fields(&scalars(&value), &[], &editmeta).unwrap_err();
            let message = format!("{err:#}");
            assert!(
                message.starts_with(&format!(
                    "Field 'Code' (customfield_1) cannot be sent: {said}"
                )),
                "{message}"
            );
            // A write over an issue leaves it to the check against the issue.
            resolve_custom_fields_over(&scalars(&value), &[], &editmeta).unwrap();
        }
    }

    #[test]
    fn a_document_for_a_field_that_is_not_rich_text_is_given_local_ids() {
        // Issue rust-works/jiraiya#939.
        let editmeta = meta(&[("customfield_1", "Code", "string", None)]);
        let value = crate::test_support::task_and_decision_body(false);
        let scalars =
            BTreeMap::from([("Code".to_string(), serde_norway::to_value(value).unwrap())]);
        let filled = crate::test_support::task_and_decision_body(true);
        for resolved in [
            resolve_custom_fields(&scalars, &[], &editmeta).unwrap(),
            resolve_custom_fields_over(&scalars, &[], &editmeta).unwrap(),
        ] {
            assert_eq!(resolved["customfield_1"], filled);
        }
    }
}
