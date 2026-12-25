//! Plans the field changes a JFM document asks to make to an existing JIRA
//! issue.
//!
//! `jira write`, `jira edit` and the `jira_write` MCP tool all go through
//! [`plan_document_fields`], so a document means the same thing on each of
//! them: every writable frontmatter field that differs from the issue is sent,
//! and a difference that cannot be written is rejected or reported as a
//! warning. Nothing is dropped silently.
//!
//! The description is not planned with the fields. Callers convert
//! [`JiraDocument::body`] themselves, so it can be validated before any request
//! is made, and [`DescriptionEffect::of`] says whether it differs from the
//! issue's, and so whether it is sent. A description written without a
//! document is compared the same way, whether it is a body
//! ([`DescriptionEffect::read`]) or an explicit field
//! ([`compare_description_field`]).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::ops::Range;

use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;

use crate::atlassian::account_id::{is_account_id, ACCOUNT_ID_FORMS};
use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_compare::same_document;
use crate::atlassian::adf_validated::check_value_schema;
use crate::atlassian::attachment_refs::AttachmentRefs;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_write::same_site;
use crate::atlassian::convert::{adf_to_markdown, markdown_to_adf};
use crate::atlassian::custom_fields::{
    accepts_document_value, clears, extract_sprint_id, flow_collection, is_namesake,
    is_other_sites_id, list_items, local_section, mapping_text, name_or_id_text, number_from_text,
    on_edit_screen, parse_cascading_input, parse_timetracking_mapping, resolve_custom_fields_over,
    resolve_section_field, site_fields, user_list_elements, user_without_account_id_warning,
    FieldClaims, FieldSource, OptionSelector, UserWithoutAccountId, TIMETRACKING_READ_ONLY_KEYS,
};
use crate::atlassian::document::{
    custom_section_ranges, extract_custom_field_scalar, is_adf_document, split_delimited,
    split_frontmatter, user_account, CustomFieldSection, JfmDocument, JfmFrontmatter,
    JiraFrontmatter, NamedItem,
};
use crate::atlassian::jira_deployment::{JiraUserId, ServerDcGap};
use crate::atlassian::jira_hierarchy::{check_parent_text, TypeChange};
use crate::atlassian::jira_label::check_labels;
use crate::atlassian::jira_named_ids::{
    check_unlisted_ids, offering_held, saying_archived, WriteTarget,
};
use crate::atlassian::jira_team::{
    change_preview, gives_team_id, held_team_label, is_team_field, names_held_team, offer_teams,
    other_sites_team_warning, unused_name,
};
use crate::atlassian::jira_types::{
    AssignableScope, EditMeta, EditMetaField, FieldSelection, JiraField, JiraIssue,
    JiraUserSearchResult,
};
use crate::atlassian::media_embed::has_embeddable_images;
use crate::atlassian::warnings;

/// Frontmatter keys a `type: jira` document may carry.
pub(crate) const FRONTMATTER_KEYS: [&str; 16] = [
    "type",
    "instance",
    "key",
    "project",
    "summary",
    "status",
    "issue_type",
    "parent",
    "assignee",
    "assignee_account_id",
    "reporter",
    "reporter_account_id",
    "priority",
    "labels",
    "custom_fields",
    "digest",
];

/// The field ID of the description.
const DESCRIPTION: &str = "description";

/// Longest rendering of a field value in a [`FieldChange`].
const PREVIEW_CHARS: usize = 80;

/// A JFM document addressed at an existing issue.
#[derive(Debug, Clone)]
pub struct JiraDocument {
    /// Typed frontmatter.
    pub frontmatter: JiraFrontmatter,

    /// Frontmatter keys the document spells out. An omitted field is left
    /// alone, while a field present but empty asks for a change.
    present: BTreeSet<String>,

    /// Markdown of the description, without the custom field sections.
    pub body: String,

    /// Rich-text custom field sections that follow the description.
    pub sections: Vec<CustomFieldSection>,
}

impl JiraDocument {
    /// Parses a `type: jira` JFM document, rejecting frontmatter keys that no
    /// write would apply.
    pub fn parse(input: &str) -> Result<Self> {
        let (yaml, _) = split_frontmatter(input)?;
        let mut mapping: serde_norway::Mapping = match yaml {
            Some(yaml) => serde_norway::from_str(yaml).unwrap_or_default(),
            None => serde_norway::Mapping::new(),
        };

        let unknown: Vec<String> = mapping
            .keys()
            .map(|k| match k.as_str() {
                Some(s) => s.to_string(),
                None => render_value(k),
            })
            .filter(|k| !FRONTMATTER_KEYS.contains(&k.as_str()))
            .collect();

        // A bare `labels:` is how an editor leaves an emptied list; the typed
        // frontmatter only accepts a sequence there.
        let mut emptied = false;
        for (key, empty) in [
            ("labels", serde_norway::Value::Sequence(Vec::new())),
            (
                "custom_fields",
                serde_norway::Value::Mapping(serde_norway::Mapping::new()),
            ),
        ] {
            if let Some(value) = mapping.get_mut(key) {
                if value.is_null() {
                    *value = empty;
                    emptied = true;
                }
            }
        }

        let doc = if emptied {
            let (_, body) = split_frontmatter(input)?;
            let mut frontmatter =
                serde_norway::from_value(serde_norway::Value::Mapping(mapping.clone()))
                    .context("Failed to parse JFM frontmatter YAML")?;
            // Issue #291: as `JfmDocument::parse` does, so that a `summary:
            // 0x10` is not read as 16.
            if let (JfmFrontmatter::Jira(jira), Some(yaml)) = (&mut frontmatter, yaml) {
                jira.keep_text_as_written(yaml);
            }
            JfmDocument { frontmatter, body }
        } else {
            JfmDocument::parse(input)?
        };

        let (body, sections) = doc.split_custom_sections();
        let JfmFrontmatter::Jira(frontmatter) = doc.frontmatter else {
            bail!(
                "Expected a `type: jira` document, got `type: {}`",
                doc.frontmatter.doc_type()
            );
        };

        if !unknown.is_empty() {
            bail!(
                "Unknown JIRA frontmatter key(s): {}. Supported keys are {}; put any other \
                 field under `custom_fields:`",
                unknown.join(", "),
                FRONTMATTER_KEYS.join(", ")
            );
        }

        check_labels(&frontmatter.labels).context("Invalid frontmatter `labels`")?;

        let present = mapping
            .keys()
            .filter_map(|k| k.as_str().map(str::to_string))
            .collect();

        Ok(Self {
            frontmatter,
            present,
            body,
            sections,
        })
    }

    /// The fields to fetch so that this document can be compared with the
    /// issue it targets.
    pub fn field_selection(&self) -> FieldSelection {
        if self.has_custom_values() {
            FieldSelection::All
        } else {
            FieldSelection::Standard
        }
    }

    /// Whether the document carries any custom field value or section.
    pub fn has_custom_values(&self) -> bool {
        !self.frontmatter.custom_fields.is_empty() || !self.sections.is_empty()
    }

    /// Whether the frontmatter spells out `key`.
    fn has(&self, key: &str) -> bool {
        self.present.contains(key)
    }

    /// Fails when the document names an issue other than the one targeted: by
    /// its key, or by the site that key belongs to. `current_key` covers an
    /// issue that has moved to a new key.
    fn check_target(&self, target: &str, current_key: &str, instance_url: &str) -> Result<()> {
        let key = self.frontmatter.key.trim();
        if key.is_empty() {
            return Ok(());
        }
        if key.eq_ignore_ascii_case(target) || key.eq_ignore_ascii_case(current_key) {
            let instance = self.frontmatter.instance.trim();
            if !instance.is_empty() && !same_site(instance, instance_url) {
                // A key only identifies an issue together with its site.
                bail!(
                    "The document is for issue {key} on {instance} but the write targets \
                     {target} on {instance_url}. Write it to that site, or change its \
                     `instance:` line to apply it here"
                );
            }
            return Ok(());
        }
        bail!(
            "The document is for issue {key} but the write targets {target}. Write it to {key}, \
             or change or remove its `key:` line to apply it to {target}"
        )
    }
}

/// One field a write changes, rendered for previews and confirmation prompts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FieldChange {
    /// Field name as the document or caller spelled it.
    pub field: String,
    /// Current value.
    pub from: String,
    /// Value that will be written.
    pub to: String,
}

impl std::fmt::Display for FieldChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {} -> {}", self.field, self.from, self.to)
    }
}

/// The field part of a write: the payload, a readable account of it, and
/// everything the document asked for that will not happen.
#[derive(Debug, Clone, Default)]
pub struct FieldPlan {
    /// API values keyed by field ID.
    pub fields: BTreeMap<String, serde_json::Value>,
    /// Changes keyed by field ID.
    pub changes: BTreeMap<String, FieldChange>,
    /// Requested changes that will not be applied.
    pub warnings: Vec<String>,
    /// What the write leaves out of what the document asks for: those of
    /// [`Self::warnings`] that decline a value, and what converting a custom
    /// field value warns about that converting the held value does not. A
    /// warning that only informs is not here. `jira edit` keeps its document
    /// when this is not empty (issue rust-works/jiraiya#616).
    pub not_applied: Vec<String>,
    /// What the write does to the description, which travels apart from
    /// [`Self::fields`]. Set by [`Self::set_description`].
    pub description: DescriptionEffect,
}

impl FieldPlan {
    fn set(&mut self, id: &str, name: &str, value: serde_json::Value, from: String, to: String) {
        self.fields.insert(id.to_string(), value);
        self.changes.insert(
            id.to_string(),
            FieldChange {
                field: name.to_string(),
                from,
                to,
            },
        );
    }

    /// Sends field `id`, already planned, as the name `name`.
    fn rename(&mut self, id: &str, name: String) {
        let to = preview_str(&name);
        self.changes
            .entry(id.to_string())
            .and_modify(|change| change.to = to);
        self.fields
            .insert(id.to_string(), serde_json::json!({ "name": name }));
    }

    /// Records `effect`, the description's, and lists the description among
    /// the changes when it is sent. `current` is the issue it was computed
    /// against.
    pub fn set_description(&mut self, effect: DescriptionEffect, current: &JiraIssue) {
        self.description = effect;
        if let Some(change) = effect.change(current) {
            self.changes.insert(DESCRIPTION.to_string(), change);
        }
    }

    /// The changes to the fields, without the description.
    pub fn field_changes(&self) -> impl Iterator<Item = &FieldChange> {
        self.changes
            .iter()
            .filter(|(id, _)| *id != DESCRIPTION)
            .map(|(_, change)| change)
    }

    /// Warns that a value the document asks for is not applied, for the
    /// reason `warning` gives.
    fn decline(&mut self, warning: String) {
        self.not_applied.push(warning.clone());
        self.warnings.push(warning);
    }

    /// Notes that a document value lost to an explicit flag or parameter.
    fn overridden(&mut self, name: &str) {
        self.decline(overridden_warning(name));
    }

    /// Notes that a document value given only by `id`, a custom field ID of
    /// another site, is not written, unless an `explicit` value of the field
    /// here replaces it.
    fn other_sites_id(&mut self, id: &str, explicit: &BTreeMap<String, serde_json::Value>) {
        if explicit.contains_key(id) {
            self.overridden(id);
        } else {
            self.decline(other_sites_id_warning(id));
        }
    }
}

/// The warning that the document's `name` lost to an explicit flag or
/// parameter, which a write and a create both give.
pub(crate) fn overridden_warning(name: &str) -> String {
    format!("the document's `{name}` was not applied: an explicitly supplied value overrides it")
}

/// What a document write does to the issue's description.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DescriptionEffect {
    /// The body says what the description says, so it is not sent.
    #[default]
    Unchanged,
    /// The body replaces the description.
    Overwrite,
    /// The body is empty and empties the description.
    Clear,
}

impl DescriptionEffect {
    /// Compares `wanted`, the document body as ADF, with the description of
    /// `current`. The comparison is of content, not spelling (see
    /// [`same_document`]), and a description that is `null` counts as empty,
    /// so an empty body leaves it `null`.
    pub fn of(current: &JiraIssue, wanted: &AdfDocument) -> Result<Self> {
        let wanted = serde_json::to_value(wanted).context("Failed to serialize ADF document")?;
        Ok(Self::of_value(current, &wanted))
    }

    /// [`Self::of`] of `wanted` as it is sent: an ADF document, or `null`.
    fn of_value(current: &JiraIssue, wanted: &serde_json::Value) -> Self {
        if same_document(current.description_adf.as_ref(), Some(wanted)) {
            Self::Unchanged
        } else {
            Self::unread_value(wanted)
        }
    }

    /// Reads the issue `key` and compares `wanted` with its description, as
    /// [`Self::of`] does, for a write that carries no document. `None`, with a
    /// warning, when the issue cannot be read: the body is then sent, since
    /// leaving it out by mistake would lose a change.
    pub async fn read(client: &AtlassianClient, key: &str, wanted: &AdfDocument) -> Option<Self> {
        let current = read_for_description(client, key).await?;
        // Fails only if `wanted` does not serialize.
        Self::of(&current, wanted).ok()
    }

    /// The effect to report for `wanted` when there is no description to
    /// compare it with, so it is sent: `Clear` for an empty body, otherwise
    /// `Overwrite`.
    pub fn unread(wanted: &AdfDocument) -> Self {
        serde_json::to_value(wanted).map_or(Self::Overwrite, |wanted| Self::unread_value(&wanted))
    }

    /// [`Self::unread`] of `wanted` as it is sent: an ADF document, or `null`.
    fn unread_value(wanted: &serde_json::Value) -> Self {
        if same_document(None, Some(wanted)) {
            Self::Clear
        } else {
            Self::Overwrite
        }
    }

    /// Whether the write sends the description.
    pub fn sends(self) -> bool {
        self != Self::Unchanged
    }

    /// How a preview describes the effect: `unchanged`, `will overwrite` or
    /// `will clear`.
    pub fn label(self) -> &'static str {
        match self {
            Self::Unchanged => "unchanged",
            Self::Overwrite => "will overwrite",
            Self::Clear => "will clear",
        }
    }

    /// The change listed with the field changes, or `None` when the
    /// description is not sent. `current` is the issue the effect was
    /// computed against.
    pub fn change(self, current: &JiraIssue) -> Option<FieldChange> {
        let from = if same_document(current.description_adf.as_ref(), None) {
            "(none)"
        } else {
            "(rich text)"
        };
        let to = match self {
            Self::Unchanged => return None,
            Self::Overwrite => "(rewritten from the body)",
            Self::Clear => "(none)",
        };
        Some(FieldChange {
            field: DESCRIPTION.to_string(),
            from: from.to_string(),
            to: to.to_string(),
        })
    }
}

/// The issue `key`, read to compare a description with its own, or `None`,
/// with a warning, when it cannot be read.
async fn read_for_description(client: &AtlassianClient, key: &str) -> Option<JiraIssue> {
    client
        .get_issue(key)
        .await
        .map_err(|err| {
            warnings::report(format!(
                "{key} was not read, so the description was not compared with its current \
                 one: {err:#}"
            ));
        })
        .ok()
}

/// Takes out of `fields` a description that says what that of `key` does.
///
/// `fields` holds the explicit values of a write that carries no description
/// body (issue rust-works/jiraiya#650). The comparison is that of
/// [`DescriptionEffect::read`], for a body. When the issue cannot be read the
/// value stays, with a warning.
///
/// `None` when `fields` has no description that can be compared: none at all,
/// or a value that is neither an ADF document nor `null`, which is left for
/// Jira to judge. Fails on a site whose issues cannot be edited, before any
/// request, as the write would.
pub async fn compare_description_field(
    client: &AtlassianClient,
    key: &str,
    fields: &mut BTreeMap<String, serde_json::Value>,
) -> Result<Option<DescriptionEffect>> {
    let Some(wanted) = fields.get(DESCRIPTION).filter(|v| is_rich_text_value(v)) else {
        return Ok(None);
    };
    client.require_jira_cloud("Editing a Jira issue", ServerDcGap::RichText)?;
    let effect = match read_for_description(client, key).await {
        Some(current) => DescriptionEffect::of_value(&current, wanted),
        None => DescriptionEffect::unread_value(wanted),
    };
    if !effect.sends() {
        fields.remove(DESCRIPTION);
    }
    Ok(Some(effect))
}

/// Whether `value` is what a rich-text field is sent or read as: an ADF
/// document, or `null` for none.
fn is_rich_text_value(value: &serde_json::Value) -> bool {
    value.is_null() || is_adf_document(value)
}

/// Refuses `fields`, which a write of issue `key` is about to send, when one
/// adds to what that field holds an `attachment:` image, or a way of breaking
/// the ADF schema ([`check_value_schema`]). The issue is read only when a
/// value holds such an image or breaks the schema.
///
/// # Errors
///
/// Fails when a field adds one, or the issue cannot be read.
pub(crate) async fn check_field_values(
    client: &AtlassianClient,
    key: &str,
    fields: &BTreeMap<String, serde_json::Value>,
) -> Result<()> {
    let mut read = None;
    for (id, value) in fields {
        let refs = AttachmentRefs::of_value(value);
        if refs.is_empty() && check_value_schema(value, &[]).is_ok() {
            continue;
        }
        let issue = match &mut read {
            Some(issue) => issue,
            none => none.insert(
                client
                    .get_issue_with_fields(key, FieldSelection::All)
                    .await?,
            ),
        };
        let held = current_values(issue, id);
        refs.check(&AttachmentRefs::of_stored(held.first()))
            .map_err(anyhow::Error::from)
            .and_then(|()| check_value_schema(value, &held))
            .with_context(|| format!("The field `{id}` cannot be sent"))?;
    }
    Ok(())
}

/// Compares `document` with `current`, the issue as it stands, and returns the
/// fields to send.
///
/// `explicit` holds values the caller supplied outside the document (flags or
/// tool parameters), already in API shape. They are always sent and take
/// precedence over the document. `editmeta` is fetched into the slot only when
/// a custom field has to be resolved; callers that already hold it pass it in.
pub async fn plan_document_fields(
    client: &AtlassianClient,
    key: &str,
    document: &JiraDocument,
    current: &JiraIssue,
    explicit: &BTreeMap<String, serde_json::Value>,
    editmeta: &mut Option<EditMeta>,
) -> Result<FieldPlan> {
    document.check_target(key, &current.key, client.instance_url())?;

    let mut plan = FieldPlan::default();
    // Without a `key` the document is not tied to an issue, so another site is
    // only worth mentioning.
    let instance = document.frontmatter.instance.trim();
    if !instance.is_empty() && !same_site(instance, client.instance_url()) {
        plan.warnings.push(format!(
            "the document's `instance` is {instance}, but it is being written to {}",
            client.instance_url()
        ));
    }
    plan_standard_fields(client, document, current, explicit, &mut plan).await?;
    plan_reporter(
        client, key, document, current, explicit, editmeta, &mut plan,
    )
    .await?;
    if document.has("parent") {
        let wanted = document.frontmatter.parent.as_deref();
        plan_parent(client, key, wanted, current, explicit, editmeta, &mut plan).await?;
    }

    if document.has_custom_values() {
        plan_custom_fields(
            client, key, document, current, explicit, editmeta, &mut plan,
        )
        .await?;
        if let Some(screen) = editmeta.as_ref() {
            let target = WriteTarget::Issue(&current.key);
            check_unlisted_ids(client, target, screen, &plan.fields).await?;
        }
    }
    check_named_fields(client, key, current, explicit, editmeta, &mut plan).await?;

    for (id, value) in explicit {
        if plan.fields.contains_key(id) {
            plan.overridden(id);
        }
        let from = preview_current(current, id);
        plan.set(id, id, value.clone(), from, preview_json(value));
    }

    check_field_values(client, key, &plan.fields).await?;

    Ok(plan)
}

/// Plans the fields that have their own frontmatter key.
async fn plan_standard_fields(
    client: &AtlassianClient,
    document: &JiraDocument,
    current: &JiraIssue,
    explicit: &BTreeMap<String, serde_json::Value>,
    plan: &mut FieldPlan,
) -> Result<()> {
    let wanted = &document.frontmatter;

    if wanted.summary != current.summary {
        if wanted.summary.trim().is_empty() {
            plan.decline(format!(
                "`summary` cannot be empty; kept {}",
                preview_str(&current.summary)
            ));
        } else {
            plan.set(
                "summary",
                "summary",
                serde_json::json!(wanted.summary),
                preview_str(&current.summary),
                preview_str(&wanted.summary),
            );
        }
    }

    for (id, name, requested, existing) in [
        (
            "issuetype",
            "issue_type",
            &wanted.issue_type,
            &current.issue_type,
        ),
        ("priority", "priority", &wanted.priority, &current.priority),
    ] {
        if !document.has(name) {
            continue;
        }
        let requested = requested.as_deref().unwrap_or_default().trim();
        let existing = existing.as_deref().unwrap_or_default();
        if requested.eq_ignore_ascii_case(existing) {
            continue;
        }
        if requested.is_empty() {
            plan.decline(format!(
                "`{name}` cannot be cleared from a document; kept {}",
                preview_str(existing)
            ));
            continue;
        }
        plan.set(
            id,
            name,
            serde_json::json!({ "name": requested }),
            preview_optional(existing),
            preview_str(requested),
        );
    }

    plan_assignee(client, document, current, explicit, plan).await?;

    if document.has("labels") {
        let requested: BTreeSet<&str> = wanted.labels.iter().map(String::as_str).collect();
        let existing: BTreeSet<&str> = current.labels.iter().map(String::as_str).collect();
        if requested != existing {
            let to = serde_json::json!(wanted.labels);
            plan.set(
                "labels",
                "labels",
                to.clone(),
                preview_json(&serde_json::json!(current.labels)),
                preview_json(&to),
            );
        }
    }

    // An emptied line asks for something too, which is not done either (issue
    // rust-works/jiraiya#639).
    if document.has("status") {
        let status = wanted.status.as_deref().unwrap_or_default();
        let existing = current.status.as_deref().unwrap_or_default();
        if !status.trim().eq_ignore_ascii_case(existing.trim()) {
            let to = if status.trim().is_empty() {
                "another status".to_string()
            } else {
                preview_str(status)
            };
            plan.decline(format!(
                "`status` is read-only here and stays {}; use `jira transition` (MCP: \
                 `jira_transition`) to move the issue to {to}",
                preview_optional(existing),
            ));
        }
    }

    if document.has("project") {
        let project = wanted.project.as_deref().unwrap_or_default();
        let existing = current.key.rsplit_once('-').map_or("", |(p, _)| p);
        if !project.trim().eq_ignore_ascii_case(existing) {
            plan.decline(if project.trim().is_empty() {
                format!(
                    "`project` is read-only here; {} stays in project {}",
                    current.key,
                    preview_str(existing)
                )
            } else {
                format!(
                    "`project` is read-only here; a write cannot move {} to project {}",
                    current.key,
                    preview_str(project)
                )
            });
        }
    }

    Ok(())
}

/// Plans the document's `parent`, the key of the issue's parent. It is sent as
/// `jira link parent` sends it, when the edit screen has it. An empty value
/// removes the parent, as `jira link parent --remove` does, unless the screen
/// marks the field required: a sub-task cannot lose its parent.
async fn plan_parent(
    client: &AtlassianClient,
    key: &str,
    requested: Option<&str>,
    current: &JiraIssue,
    explicit: &BTreeMap<String, serde_json::Value>,
    editmeta: &mut Option<EditMeta>,
    plan: &mut FieldPlan,
) -> Result<()> {
    let requested = requested.unwrap_or_default().trim();
    let existing = current.parent.as_deref().unwrap_or_default();
    if requested.eq_ignore_ascii_case(existing) {
        return Ok(());
    }
    if explicit.contains_key("parent") {
        plan.overridden("parent");
        return Ok(());
    }
    check_parent_text(requested)?;
    let editmeta = match editmeta {
        Some(meta) => meta,
        None => editmeta.insert(client.get_editmeta(key).await?),
    };
    match editmeta.fields.get("parent") {
        None => plan.decline(read_only_warning("parent")),
        Some(field) if requested.is_empty() && field.required => {
            plan.decline(format!(
                "`parent` is required on {key}'s edit screen (as a sub-task's is) and cannot \
                 be removed; kept {}",
                preview_str(existing)
            ));
        }
        Some(_) if requested.is_empty() => plan.set(
            "parent",
            "parent",
            serde_json::Value::Null,
            preview_str(existing),
            preview_optional(""),
        ),
        Some(_) => plan.set(
            "parent",
            "parent",
            serde_json::json!({ "key": requested }),
            preview_optional(existing),
            preview_str(requested),
        ),
    }
    Ok(())
}

/// Checks the `priority` and `issue_type` the document changes against the
/// site, and sends each name as the site spells it.
///
/// JIRA matches these names case-sensitively. An unknown priority is answered
/// with HTTP 400 (`Specify the Priority (name) in the string format`), but an
/// unknown issue type is answered with success and changes nothing, so both
/// are checked here. A priority is one of the project's priorities (it can be
/// set even when the edit screen does not list it); an issue type is one the
/// edit screen allows, and when the screen has no issue type the change is
/// reported and not sent. A change between a sub-task type and a standard one
/// is refused ([`TypeChange`]). A value an explicit one overrides is not
/// checked.
async fn check_named_fields(
    client: &AtlassianClient,
    key: &str,
    current: &JiraIssue,
    explicit: &BTreeMap<String, serde_json::Value>,
    editmeta: &mut Option<EditMeta>,
    plan: &mut FieldPlan,
) -> Result<()> {
    if let Some(requested) = planned_name(plan, explicit, "priority") {
        let project = current.key.rsplit_once('-').map_or(key, |(p, _)| p);
        let names: Vec<String> = client
            .get_priorities(Some(project))
            .await
            .context("Failed to read the priorities, to check `priority`")?
            .into_iter()
            .map(|priority| priority.name)
            .collect();
        let found = site_spelling(&requested, &names).ok_or_else(|| {
            anyhow!(
                "`priority: {requested}` is not a priority of project {project}; use one of: {}",
                names.join(", ")
            )
        })?;
        plan.rename("priority", found);
    }

    if let Some(requested) = planned_name(plan, explicit, "issuetype") {
        let meta = match editmeta {
            Some(meta) => meta,
            None => editmeta.insert(client.get_editmeta(key).await?),
        };
        match meta.fields.get("issuetype") {
            None => {
                plan.fields.remove("issuetype");
                plan.changes.remove("issuetype");
                plan.decline(read_only_warning("issue_type"));
            }
            Some(field) => {
                // The edit screen may offer a sub-task the standard types,
                // all of which Jira then refuses.
                let change = match current.issue_type.as_deref() {
                    Some(held) => TypeChange::read(client, &current.key, held).await?,
                    None => None,
                };
                if let Some(change) = &change {
                    change.check(&serde_json::json!(requested))?;
                }
                // With none listed there is nothing to check against.
                if !field.allowed_values.is_empty() {
                    let found = site_spelling(&requested, &field.allowed_values)
                        .ok_or_else(|| unknown_type(key, &requested, field, change.as_ref()))?;
                    plan.rename("issuetype", found);
                }
            }
        }
    }
    Ok(())
}

/// Why `requested` is not an issue type `key` can be changed to, offering
/// those of `field`, the edit screen's issue type, that an edit can make it.
fn unknown_type(
    key: &str,
    requested: &str,
    field: &EditMetaField,
    change: Option<&TypeChange>,
) -> anyhow::Error {
    let offered: Vec<&str> = field
        .allowed_values
        .iter()
        .map(String::as_str)
        .filter(|name| change.is_none_or(|change| change.keeps_kind(name)))
        .collect();
    let subtask = if change.is_some_and(TypeChange::is_subtask) {
        ". It is a sub-task, which an edit cannot make a standard issue: convert it with `jira \
         move` (MCP: `jira_move`)"
    } else {
        ""
    };
    let use_one = if offered.is_empty() {
        String::new()
    } else {
        format!("; use one of: {}", offered.join(", "))
    };
    anyhow!(
        "`issue_type: {requested}` is not an issue type {key} can be changed to{use_one}{subtask}"
    )
}

/// The `{"name": …}` the plan sends for field `id` from the document, unless an
/// explicit value replaces it.
fn planned_name(
    plan: &FieldPlan,
    explicit: &BTreeMap<String, serde_json::Value>,
    id: &str,
) -> Option<String> {
    if explicit.contains_key(id) {
        return None;
    }
    plan.fields
        .get(id)?
        .get("name")?
        .as_str()
        .map(str::to_string)
}

/// The entry of `names` that is `requested` ignoring case, preferring an exact
/// match.
pub(crate) fn site_spelling(requested: &str, names: &[String]) -> Option<String> {
    names
        .iter()
        .find(|name| *name == requested)
        .or_else(|| {
            names
                .iter()
                .find(|name| name.eq_ignore_ascii_case(requested))
        })
        .cloned()
}

/// Plans the assignee from `assignee_account_id` and `assignee`.
///
/// A changed account ID decides: it is sent as written, with no lookup. An
/// emptied one is taken as absent, as on a create, so the name decides then.
/// Otherwise a changed display name is looked up (`''` unassigns), so that a
/// document whose name alone was edited still applies.
async fn plan_assignee(
    client: &AtlassianClient,
    document: &JiraDocument,
    current: &JiraIssue,
    explicit: &BTreeMap<String, serde_json::Value>,
    plan: &mut FieldPlan,
) -> Result<()> {
    let wanted = &document.frontmatter;
    let existing = current.assignee.as_deref().unwrap_or_default();
    let name_changed = document.has("assignee")
        && wanted.assignee.as_deref().unwrap_or_default().trim() != existing;
    let id = wanted
        .assignee_account_id
        .as_deref()
        .unwrap_or_default()
        .trim();
    let existing_id = current.assignee_account_id.as_deref().unwrap_or_default();
    let id_changed = !id.is_empty() && id != existing_id;

    let kind = client.jira_user_id();
    if id_changed {
        if explicit.contains_key("assignee") {
            plan.overridden("assignee_account_id");
            return Ok(());
        }
        if kind == JiraUserId::UserName {
            bail!(NO_ACCOUNT_IDS_ON_SERVER);
        }
        check_account_id("assignee_account_id", id)?;
        if name_changed {
            plan.warnings.push(
                "the document's `assignee` was not looked up: its `assignee_account_id` changed \
                 too, and the issue is assigned to that account ID"
                    .to_string(),
            );
        }
        plan.set(
            "assignee",
            "assignee_account_id",
            serde_json::json!({ "accountId": id }),
            preview_optional(existing_id),
            preview_str(id),
        );
        return Ok(());
    }

    if !name_changed {
        return Ok(());
    }
    let requested = wanted.assignee.as_deref().unwrap_or_default().trim();
    if explicit.contains_key("assignee") {
        plan.overridden("assignee");
    } else if requested.is_empty() {
        plan.set(
            "assignee",
            "assignee",
            serde_json::Value::Null,
            preview_optional(existing),
            preview_optional(""),
        );
    } else {
        let otherwise = match kind {
            JiraUserId::AccountId => {
                "Give their account ID instead, in `assignee_account_id:` or as `jira write \
                 --assignee` (the `assignee` parameter of `jira_write`; `jira user search`, MCP \
                 `jira_user_search`, finds it)"
            }
            JiraUserId::UserName => {
                "Give their user name in `assignee:` instead (`jira user search`, MCP \
                 `jira_user_search`, finds it)"
            }
        };
        let id = resolve_assignee(
            client,
            requested,
            &AssignableScope::Issue(current.key.clone()),
            otherwise,
        )
        .await?;
        plan.set(
            "assignee",
            "assignee",
            kind.reference(&assigned_id(&id, requested, kind)?),
            preview_optional(existing),
            preview_str(requested),
        );
    }
    Ok(())
}

/// Why a document's `assignee_account_id` is refused on Server and Data
/// Center, which have no account IDs. The assignee is named there in
/// `assignee`, which is looked up, and a user name is matched in full.
pub(crate) const NO_ACCOUNT_IDS_ON_SERVER: &str =
    "`assignee_account_id` is not applied: Jira Server and Data Center have no account IDs. Name \
     the assignee in `assignee`, by user name, display name or email, and remove \
     `assignee_account_id`";

/// Why a document's `reporter_account_id` is refused on Server and Data
/// Center, which have no account IDs. A reporter is not looked up by name, so
/// there is no other way to name one in a document.
pub(crate) const NO_REPORTER_ACCOUNT_IDS_ON_SERVER: &str =
    "`reporter_account_id` is not applied: Jira Server and Data Center have no account IDs, and \
     a reporter is not looked up by name, so a document cannot set the reporter there. Remove \
     `reporter_account_id`";

/// The ID a lookup found for `assignee`, refused when empty: Jira sends no
/// user name for some Server and Data Center users, and an empty one in the
/// request could mean anything.
pub(crate) fn assigned_id(id: &str, assignee: &str, kind: JiraUserId) -> Result<String> {
    let id = id.trim();
    if id.is_empty() {
        bail!(
            "Jira returned the user `{assignee}` matches with no {}, so the issue cannot be \
             assigned to them by name; `jira user get` (`jira_user_get`) shows what it knows of \
             them",
            kind.noun()
        );
    }
    Ok(id.to_string())
}

/// Plans the reporter from `reporter_account_id`.
///
/// A changed account ID is sent as written, as for the assignee. An emptied
/// one is taken as absent, so a document cannot clear the reporter. A changed
/// `reporter` name is never looked up: the reporter need not be a user who can
/// be assigned the issue, so there is no search to scope it to, and the change
/// is reported instead. So is an emptied name.
///
/// Jira lets only a user with the Modify Reporter permission change the
/// reporter, and its edit screen lists the field only then, so a change it
/// does not list is refused before anything is sent: the dry run fails where
/// the write would.
async fn plan_reporter(
    client: &AtlassianClient,
    key: &str,
    document: &JiraDocument,
    current: &JiraIssue,
    explicit: &BTreeMap<String, serde_json::Value>,
    editmeta: &mut Option<EditMeta>,
    plan: &mut FieldPlan,
) -> Result<()> {
    let wanted = &document.frontmatter;
    let name = wanted.reporter.as_deref().unwrap_or_default().trim();
    let existing = current.reporter.as_deref().unwrap_or_default();
    let name_changed = document.has("reporter") && name != existing.trim();
    let id = wanted
        .reporter_account_id
        .as_deref()
        .unwrap_or_default()
        .trim();
    let existing_id = current.reporter_account_id.as_deref().unwrap_or_default();
    let id_changed = !id.is_empty() && id != existing_id;

    if (id_changed || name_changed) && explicit.contains_key("reporter") {
        plan.overridden(if id_changed {
            "reporter_account_id"
        } else {
            "reporter"
        });
        return Ok(());
    }
    if id_changed {
        if client.jira_user_id() == JiraUserId::UserName {
            bail!(NO_REPORTER_ACCOUNT_IDS_ON_SERVER);
        }
        check_account_id("reporter_account_id", id)?;
        let meta = match editmeta {
            Some(meta) => meta,
            None => editmeta.insert(client.get_editmeta(key).await?),
        };
        if !meta.fields.contains_key("reporter") {
            bail!(
                "`reporter_account_id` cannot be applied: the Reporter field is not on {key}'s \
                 edit screen for you. Changing the reporter needs the Modify Reporter project \
                 permission and the field on the screen; ask a Jira administrator for them, or \
                 leave `reporter_account_id` as it is"
            );
        }
        if name_changed {
            plan.warnings.push(
                "the document's `reporter` was not looked up: its `reporter_account_id` changed \
                 too, and the reporter is set to that account ID"
                    .to_string(),
            );
        }
        plan.set(
            "reporter",
            "reporter_account_id",
            serde_json::json!({ "accountId": id }),
            preview_optional(existing_id),
            preview_str(id),
        );
    } else if name_changed && name.is_empty() {
        plan.decline(format!(
            "an emptied `reporter` does not clear the reporter, which stays {}; where the \
             project allows an issue without one, use `jira write --reporter \"\"` (MCP: \
             `jira_write` with `reporter: \"\"`)",
            preview_optional(existing)
        ));
    } else if name_changed {
        plan.decline(format!(
            "`reporter` is not looked up by name, so the reporter stays {}; give the new \
             reporter's account ID in `reporter_account_id` (find it with `jira user search`, \
             MCP: `jira_user_search`)",
            preview_optional(existing)
        ));
    }
    Ok(())
}

/// Fails unless `id`, the value of the frontmatter key `key`, has the shape
/// of an Atlassian account ID (see [`crate::atlassian::account_id`]). A
/// display name put there is refused here, before Jira answers with an error
/// that does not say why.
pub(crate) fn check_account_id(key: &str, id: &str) -> Result<()> {
    if !is_account_id(id) {
        // Only the assignee is also looked up by its display name.
        let instead = match key {
            "assignee_account_id" => {
                "Give the person's display name in `assignee` and remove `assignee_account_id`, \
                 or find"
            }
            _ => "Find",
        };
        bail!(
            "`{key}` {id:?} is not an account ID: {ACCOUNT_ID_FORMS}. {instead} the account ID \
             with `jira user search` (MCP: `jira_user_search`)"
        );
    }
    Ok(())
}

/// The most users the site-wide lookup of an `assignee` reads: the thousand
/// that the assignable search also looks at.
const SITE_SEARCH_LIMIT: u32 = 1000;

/// What an `assignee` has to match, said at the end of every refusal of one,
/// after the caller's advice. Jira can hide a user's email address (their
/// profile visibility), and one it hides cannot be matched (see
/// [`exact_matches`]), so no advice may count on it.
pub(crate) const MATCH_RULE: &str =
    "a display name or email must match in full, and an email only matches \
     where Jira shows it to you";

/// Finds the one active user a frontmatter `assignee` names among the users
/// who can be assigned `scope`, and returns their account ID. `otherwise`
/// tells the user what to do when there is no such single user.
///
/// On Server and Data Center the user is named by user name, not account ID
/// (see [`JiraUserId`]), so what is returned is the user name there.
///
/// See [`resolve_assignee_user`], which also gives the user's display name.
pub(crate) async fn resolve_assignee(
    client: &AtlassianClient,
    assignee: &str,
    scope: &AssignableScope,
    otherwise: &str,
) -> Result<String> {
    let user = resolve_assignee_user(client, assignee, scope, otherwise).await?;
    Ok(user.id().to_string())
}

/// Finds the one active user `assignee` (a display name, email, or account ID
/// or, on Server and Data Center, user name) names among the users who can be
/// assigned `scope`. `otherwise` tells the
/// user what to do when there is no such single user, and the error ends with
/// it and [`MATCH_RULE`]. A value that matches several of them is refused with
/// each one listed.
///
/// Jira's assignable search never lists app accounts by name, though some can
/// be assigned. So when it matches no one, the name is looked up site-wide,
/// each match is checked by account ID, and the one Jira confirms can be
/// assigned `scope` is used.
pub(crate) async fn resolve_assignee_user(
    client: &AtlassianClient,
    assignee: &str,
    scope: &AssignableScope,
    otherwise: &str,
) -> Result<JiraUserSearchResult> {
    let kind = client.jira_user_id();
    let lookup = || format!("Failed to look up assignee `{assignee}`");
    let found = client
        .search_assignable_jira_users(scope, Some(assignee), None, 0)
        .await
        .with_context(lookup)?;
    let matches = exact_matches(kind, &found.users, assignee);
    let (assignable, refused) = match matches.as_slice() {
        [user] => return Ok((*user).clone()),
        [] => {
            let mut site = assignable_site_matches(client, assignee, scope)
                .await
                .with_context(lookup)?;
            if site.assignable.len() == 1 {
                return Ok(site.assignable.remove(0));
            }
            (site.assignable, site.refused)
        }
        several => (several.iter().map(|u| (*u).clone()).collect(), 0),
    };
    let refused = match refused {
        0 => String::new(),
        1 => format!(
            " 1 active account of that name on the site cannot be assigned {} either.",
            scope.describe()
        ),
        n => format!(
            " {n} active accounts of that name on the site cannot be assigned {} either.",
            scope.describe()
        ),
    };
    // Several matches are listed here, since the assignable listing leaves out
    // an app account among them; with none, it is where to look.
    let next = if assignable.is_empty() {
        format!(
            "; `jira user assignable {}` (`jira_user_assignable`) lists them.",
            scope.cli_flag()
        )
    } else {
        format!(". The matches: {}.", candidates(kind, &assignable))
    };
    bail!(
        "assignee `{assignee}` matches {} active users who can be assigned {}, so it cannot be \
         applied{next}{refused} {otherwise}: {MATCH_RULE}",
        assignable.len(),
        scope.describe(),
    )
}

/// The users an ambiguous `assignee` matched, for its error: each one's
/// display name, email when Jira shows it, and account ID (or user name), joined
/// by `; `.
fn candidates(kind: JiraUserId, users: &[JiraUserSearchResult]) -> String {
    let listed: Vec<String> = users
        .iter()
        .map(|user| {
            let name = user.display_name.as_deref().unwrap_or("(no name)");
            let email = match user.email_address.as_deref() {
                Some(email) if !email.is_empty() => format!(" <{email}>"),
                _ => String::new(),
            };
            format!("{name}{email} ({} {})", kind.noun(), user.id())
        })
        .collect();
    listed.join("; ")
}

/// The active users whose display name or email is `assignee`, ignoring case,
/// or whose account ID (user name, on Server and Data Center) is `assignee`.
/// On Server and Data Center a single user whose user name is `assignee` is
/// the only match, even when other users' display names or emails read so.
///
/// A search hit that shows no email is not taken for an email `assignee`, even
/// when it is the only one. Jira's `query` matches the start of an address or
/// display name, not only the whole of it, so nothing tells that such a hit has
/// the address asked for: it may have a longer one, or a name that starts so.
fn exact_matches<'a>(
    kind: JiraUserId,
    users: &'a [JiraUserSearchResult],
    assignee: &str,
) -> Vec<&'a JiraUserSearchResult> {
    // On Server and Data Center a user name is unique and what the request
    // sends, so the one active user whose user name is `assignee` wins over
    // users whose display name or email happens to read the same.
    if kind == JiraUserId::UserName {
        let named: Vec<_> = users
            .iter()
            .filter(|u| u.active && kind.matches(u.id(), assignee))
            .collect();
        if let [_] = named.as_slice() {
            return named;
        }
    }
    let wanted = assignee.to_lowercase();
    let same = |value: Option<&str>| value.is_some_and(|v| v.to_lowercase() == wanted);
    users
        .iter()
        .filter(|u| u.active)
        .filter(|u| {
            same(u.display_name.as_deref())
                || same(u.email_address.as_deref())
                || kind.matches(u.id(), assignee)
        })
        .collect()
}

/// What the site-wide lookup of an `assignee` found among its exact matches.
struct SiteMatches {
    /// The users Jira confirms can be assigned the scope.
    assignable: Vec<JiraUserSearchResult>,
    /// How many it refused.
    refused: usize,
}

/// Looks `assignee` up among the site's active users and checks each exact
/// match by account ID against `scope`. This finds an app account, which the
/// assignable search leaves out unless asked by account ID.
async fn assignable_site_matches(
    client: &AtlassianClient,
    assignee: &str,
    scope: &AssignableScope,
) -> Result<SiteMatches> {
    let found = client
        .search_jira_users(assignee, SITE_SEARCH_LIMIT)
        .await?;
    let kind = client.jira_user_id();
    let candidates = exact_matches(kind, &found.users, assignee);
    let checks = candidates.iter().map(|user| async move {
        let checked = client
            .search_assignable_jira_users(scope, None, Some(user.id()), 0)
            .await?;
        let assignable = checked
            .users
            .iter()
            .any(|u| u.active && kind.matches(u.id(), user.id()));
        Ok::<_, anyhow::Error>(assignable.then(|| (*user).clone()))
    });
    let assignable: Vec<JiraUserSearchResult> = futures::future::try_join_all(checks)
        .await?
        .into_iter()
        .flatten()
        .collect();
    Ok(SiteMatches {
        refused: candidates.len() - assignable.len(),
        assignable,
    })
}

/// Plans the `custom_fields:` map and the rich-text body sections.
async fn plan_custom_fields(
    client: &AtlassianClient,
    key: &str,
    document: &JiraDocument,
    current: &JiraIssue,
    explicit: &BTreeMap<String, serde_json::Value>,
    editmeta: &mut Option<EditMeta>,
    plan: &mut FieldPlan,
) -> Result<()> {
    // A custom field ID in a document of another site is that site's (issue
    // #729), so what is given by one alone is not written.
    let instance = document.frontmatter.instance.trim();
    let of_this_site = instance.is_empty() || same_site(instance, client.instance_url());
    // Only values that differ from the issue are resolved, so a document read
    // with its custom fields writes back even though some are read-only.
    let mut scalars = Vec::new();
    for (name, value) in &document.frontmatter.custom_fields {
        if is_other_sites_id(name, of_this_site) {
            plan.other_sites_id(name, explicit);
            continue;
        }
        let existing = current_values(current, name);
        if !existing.iter().any(|raw| same_value(value, raw)) {
            scalars.push((name, value, existing));
        }
    }
    let mut sections = Vec::new();
    for (index, section) in document.sections.iter().enumerate() {
        if is_other_sites_id(&section.name, of_this_site) {
            plan.other_sites_id(&section.name, explicit);
            continue;
        }
        let existing = section_values(current, section, of_this_site);
        let unchanged = existing
            .iter()
            .any(|raw| same_value(&serde_norway::Value::String(section.body.clone()), raw));
        if !unchanged {
            sections.push((index, existing));
        }
    }
    if scalars.is_empty() && sections.is_empty() {
        return Ok(());
    }

    let editmeta = match editmeta {
        Some(meta) => meta,
        None => editmeta.insert(client.get_editmeta(key).await?),
    };
    let places = place_sections(client, document, current, editmeta, of_this_site).await?;
    check_named_once(document, current, explicit, editmeta, of_this_site, &places)?;
    for (name, value, existing) in scalars {
        let ids = matching_ids(editmeta, name);
        if ids.is_empty() && !existing.is_empty() {
            plan.decline(read_only_warning(name));
            continue;
        }
        if let Some((held, screen)) = read_from_another(current, editmeta, name) {
            if explicit.contains_key(screen) {
                plan.overridden(name);
            } else {
                plan.decline(read_from_another_warning(name, held, screen));
            }
            continue;
        }
        if let [id] = ids.as_slice() {
            if explicit.contains_key(*id) {
                plan.overridden(name);
                continue;
            }
            if plan.fields.contains_key(*id) {
                return Err(conflict(name, id));
            }
        }
        if let [id] = ids.as_slice() {
            if let Some(field) = editmeta.fields.get(*id) {
                if !accepts_document_value(field) {
                    plan.decline(format!(
                        "`{name}` cannot be written from a document (field type `{}`); the \
                         document's value was skipped",
                        field.schema.kind
                    ));
                    continue;
                }
            }
        }
        // The team the issue holds, given by its ID or name, is no change, and
        // is not looked up.
        let team = matches!(ids.as_slice(), [id]
            if editmeta.fields.get(*id).is_some_and(is_team_field));
        if team {
            if let Some(held) = existing.iter().find(|raw| names_held_team(value, raw)) {
                if let Some(unused) = unused_name(value, held) {
                    plan.decline(format!(
                        "`{name}` names the team the issue holds by its `id`, so its `name` \
                         (\"{unused}\") was not applied"
                    ));
                }
                continue;
            }
            // As for a custom field ID, a team ID of another site is that
            // site's.
            if !of_this_site && gives_team_id(value) {
                plan.decline(other_sites_team_warning(name));
                continue;
            }
        }
        // What converting the value warns about.
        let mut dropped = Vec::new();
        let (id, payload) = {
            let one = BTreeMap::from([(name.clone(), value.clone())]);
            let teams = offer_teams(client, &one, editmeta).await?;
            let (resolved, warned) =
                warnings::observe(|| resolve_custom_fields_over(&one, &[], &teams));
            // An archived version the issue holds can be named too, though
            // the screen leaves it out.
            let mut wider = None;
            let resolved = resolved.or_else(|refused| {
                wider = ids
                    .first()
                    .and_then(|id| offering_held(&teams, id, &current_values(current, id)));
                match &wider {
                    Some(wider) => resolve_custom_fields_over(&one, &[], wider),
                    None => Err(refused),
                }
            });
            dropped.clone_from(&warned);
            plan.not_applied.extend(newly_warned(warned, &existing));
            match resolved {
                Ok(resolved) => single(resolved, name)?,
                // A user named without an account ID, as a document read
                // before account IDs were given has them, is not looked up.
                Err(err) if err.downcast_ref::<UserWithoutAccountId>().is_some() => {
                    plan.decline(user_without_account_id_warning(name));
                    continue;
                }
                Err(err) => {
                    let screen = wider.as_ref().unwrap_or(&teams);
                    let target = WriteTarget::Issue(key);
                    let err = saying_archived(client, target, &one, screen, err).await;
                    return Err(on_edit_screen(err));
                }
            }
        };
        // The components or versions the issue holds, written another way (in
        // another order, in another case, or as read before a rename), are no
        // change.
        if existing.iter().any(|raw| sends_held_items(&payload, raw)) {
            continue;
        }
        if id == "description" {
            bail!("`{name}` is the description; edit the document body, not `custom_fields`");
        }
        if editmeta
            .fields
            .get(&id)
            .is_some_and(EditMetaField::is_adf_rich_text)
            && says_what_is_held(&payload, current, &id, &dropped)
        {
            continue;
        }
        if plan.fields.contains_key(&id) {
            return Err(conflict(name, &id));
        }
        let (from, to) = if editmeta.fields.get(&id).is_some_and(is_team_field) {
            // A team as a read gives it is too long to tell one from another.
            change_preview(existing.first(), value, &payload)
        } else {
            let from = existing
                .first()
                .map_or_else(|| preview_optional(""), preview_raw);
            (from, preview_document_value(value))
        };
        plan.set(&id, name, payload, from, to);
    }

    for (index, existing) in sections {
        let section = match section_target(editmeta, &places[index], &existing, explicit)? {
            SectionTarget::Field(section) => section,
            SectionTarget::ReadOnly(field) => {
                plan.decline(read_only_warning(field));
                continue;
            }
            SectionTarget::Overridden(field) => {
                plan.overridden(field);
                continue;
            }
        };
        let one = std::slice::from_ref(section);
        let (resolved, warned) =
            warnings::observe(|| resolve_custom_fields_over(&BTreeMap::new(), one, editmeta));
        let (id, payload) = single(resolved.map_err(on_edit_screen)?, &section.name)?;
        if id == "description" {
            bail!(
                "The body section for `{}` is the description; put that text in the document \
                 body, before any field section",
                section.name
            );
        }
        let unsent = says_what_is_held(&payload, current, &id, &warned);
        plan.not_applied.extend(newly_warned(warned, &existing));
        if unsent {
            continue;
        }
        plan.set(
            &id,
            &section.name,
            payload,
            "(rich text)".to_string(),
            "(rewritten from the body section)".to_string(),
        );
    }

    Ok(())
}

/// What a write does with a body section.
enum SectionTarget<'a> {
    /// Its field is planned from it.
    Field(&'a CustomFieldSection),
    /// The edit screen lacks its field, named here.
    ReadOnly(&'a str),
    /// An explicit value replaces what its field, named here, is given.
    Overridden(&'a str),
}

/// What a write does with the body section at `place`, whose field holds
/// `existing`.
fn section_target<'a>(
    editmeta: &EditMeta,
    place: &'a SectionPlace<'_>,
    existing: &[serde_json::Value],
    explicit: &BTreeMap<String, serde_json::Value>,
) -> Result<SectionTarget<'a>> {
    let section = match place {
        SectionPlace::Screen(section) => section.as_ref(),
        SectionPlace::OffScreen(field) => return Ok(SectionTarget::ReadOnly(field)),
    };
    let known_to_editmeta = editmeta.fields.contains_key(&section.id)
        || !matching_ids(editmeta, &section.name).is_empty();
    if !known_to_editmeta && !existing.is_empty() {
        return Ok(SectionTarget::ReadOnly(&section.name));
    }
    // The field is found first: a section that an explicit value replaces
    // is not converted, so its Markdown cannot fail the write.
    let (id, _) = resolve_section_field(editmeta, section).map_err(on_edit_screen)?;
    Ok(if explicit.contains_key(&id) {
        SectionTarget::Overridden(&section.name)
    } else {
        SectionTarget::Field(section)
    })
}

/// The body sections of `document`, by their place among them, that a write of
/// issue `key` sends nothing from, as far as can be told before their images
/// are embedded: those of a field the edit screen lacks or that an `explicit`
/// value replaces, and with `unchanged` those that say what their field holds.
/// `current` is the issue with every field.
///
/// # Errors
///
/// Fails when the edit screen or the site's fields cannot be read.
pub(crate) async fn unwritten_sections(
    client: &AtlassianClient,
    key: &str,
    document: &JiraDocument,
    current: &JiraIssue,
    explicit: &BTreeMap<String, serde_json::Value>,
    unchanged: bool,
) -> Result<Vec<usize>> {
    if document.sections.is_empty() {
        return Ok(Vec::new());
    }
    let instance = document.frontmatter.instance.trim();
    let of_this_site = instance.is_empty() || same_site(instance, client.instance_url());
    let editmeta = client.get_editmeta(key).await?;
    let places = place_sections(client, document, current, &editmeta, of_this_site).await?;
    let mut unwritten = Vec::new();
    for (index, (section, place)) in document.sections.iter().zip(&places).enumerate() {
        if is_other_sites_id(&section.name, of_this_site) {
            unwritten.push(index);
            continue;
        }
        let existing = section_values(current, section, of_this_site);
        let says_held = || {
            let body = serde_norway::Value::String(section.body.clone());
            existing.iter().any(|raw| same_value(&body, raw))
        };
        let left = match section_target(&editmeta, place, &existing, explicit) {
            Ok(SectionTarget::Field(section)) => {
                unchanged && (says_held() || converts_to_held(section, current, &editmeta))
            }
            Ok(SectionTarget::ReadOnly(_) | SectionTarget::Overridden(_)) => true,
            // The check of the write says why, before anything is uploaded.
            Err(_) => unchanged && says_held(),
        };
        if left {
            unwritten.push(index);
        }
    }
    Ok(unwritten)
}

/// Whether `section`, converted, changes nothing of what its field holds
/// ([`says_what_is_held`]).
fn converts_to_held(
    section: &CustomFieldSection,
    current: &JiraIssue,
    editmeta: &EditMeta,
) -> bool {
    let one = std::slice::from_ref(section);
    // Only asked about, so nothing is said here.
    let (resolved, warned) =
        warnings::probe(|| resolve_custom_fields_over(&BTreeMap::new(), one, editmeta));
    resolved
        .and_then(|resolved| single(resolved, &section.name))
        .is_ok_and(|(id, payload)| says_what_is_held(&payload, current, &id, &warned))
}

/// The parts of `input`, a document about to be written to issue `key`, whose
/// images need no embedding: the body sections the write sends nothing from
/// ([`unwritten_sections`]), as byte ranges. `explicit` gives the fields set
/// outside the document.
///
/// Nothing is read unless a section holds an image to embed. A document that
/// does not parse has no such part: the check of the write says why.
///
/// # Errors
///
/// Fails when the issue, its edit screen or the site's fields cannot be read,
/// or on a site whose issues cannot be edited.
pub(crate) async fn unwritten_parts<F, Fut>(
    client: &AtlassianClient,
    key: &str,
    input: &str,
    explicit: F,
    upload_images: bool,
) -> Result<Vec<Range<usize>>>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<BTreeMap<String, serde_json::Value>>>,
{
    let (Ok(document), Ok((_, body))) = (JiraDocument::parse(input), split_delimited(input)) else {
        return Ok(Vec::new());
    };
    let head = input.len() - body.len();
    let sections: Vec<Range<usize>> = custom_section_ranges(&body)
        .into_iter()
        .map(|range| head + range.start..head + range.end)
        .collect();
    if !sections
        .iter()
        .any(|range| has_embeddable_images(&input[range.clone()], upload_images))
    {
        return Ok(Vec::new());
    }
    client.require_jira_cloud("Editing a Jira issue", ServerDcGap::RichText)?;
    let current = client
        .get_issue_with_fields(key, FieldSelection::All)
        .await?;
    let explicit = explicit().await?;
    let unwritten = unwritten_sections(client, key, &document, &current, &explicit, false).await?;
    Ok(unwritten
        .into_iter()
        .filter_map(|index| sections.get(index).cloned())
        .collect())
}

/// Those of `warned`, the warnings of converting a document's value for a
/// field, that converting what the field holds, as a read renders it, does not
/// give: what the write drops of what has been written since.
fn newly_warned(mut warned: Vec<String>, held: &[serde_json::Value]) -> Vec<String> {
    if warned.is_empty() {
        return warned;
    }
    // Only what the document says is being written, so nothing is said here.
    let ((), shown) = warnings::probe(|| {
        for markdown in held.iter().filter_map(rich_text_markdown) {
            // Only its warnings are wanted.
            let _ = markdown_to_adf(&markdown);
        }
    });
    warned.retain(|warning| !shown.contains(warning));
    warned
}

/// Whether `payload`, a value about to be sent for the rich-text field `id`,
/// changes nothing of what `current` holds there, so that it is not sent
/// (issue rust-works/jiraiya#639). `warned` is what converting the value
/// warned about.
///
/// It changes nothing when it holds the same content. Nor when all that was
/// edited is something the conversion drops and warns about: the payload is
/// then what converting the held value, as a read renders it, gives, and
/// sending it could only lose what a read does not show. That takes a warning
/// the held value does not give, and every warning it does give, so that
/// removing something a read shows is still sent.
fn says_what_is_held(
    payload: &serde_json::Value,
    current: &JiraIssue,
    id: &str,
    warned: &[String],
) -> bool {
    let held = current_values(current, id);
    let held = held.first();
    if same_document(held, Some(payload)) {
        return true;
    }
    let Some(shown) = held.and_then(rich_text_markdown) else {
        return false;
    };
    // Only what the document says is being written, so nothing is said here.
    let (converted, shown_warned) = warnings::probe(|| markdown_to_adf(&shown));
    shown_warned.iter().all(|warning| warned.contains(warning))
        && warned.iter().any(|warning| !shown_warned.contains(warning))
        && converted
            .ok()
            .and_then(|converted| serde_json::to_value(converted).ok())
            .is_some_and(|converted| same_document(Some(&converted), Some(payload)))
}

/// The markdown a read gives for `value`, if it is rich text.
fn rich_text_markdown(value: &serde_json::Value) -> Option<String> {
    if !is_adf_document(value) {
        return None;
    }
    let document: AdfDocument = serde_json::from_value(value.clone()).ok()?;
    warnings::discard(|| adf_to_markdown(&document)).ok()
}

/// Raw current values of the field `section` is for, as far as the issue tells
/// without the edit screen: those under its tagged ID, else under its name. In
/// a document that is not `of_this_site`, a custom field ID tags the section's
/// field only when the issue's field of that ID has the tag's name.
fn section_values(
    current: &JiraIssue,
    section: &CustomFieldSection,
    of_this_site: bool,
) -> Vec<serde_json::Value> {
    let tagged = !is_other_sites_id(&section.id, of_this_site)
        || current
            .custom_fields
            .iter()
            .any(|f| f.id == section.id && f.name == section.name);
    let by_id = if tagged {
        current_values(current, &section.id)
    } else {
        Vec::new()
    };
    if by_id.is_empty() {
        current_values(current, &section.name)
    } else {
        by_id
    }
}

/// Which field a body section of a document is for, seen from the edit screen.
enum SectionPlace<'a> {
    /// The section is resolved against the screen, as given here.
    Screen(Cow<'a, CustomFieldSection>),
    /// No field of the screen, whatever it has of the section's name: the
    /// field the section is for is one the screen lacks, as a warning names
    /// it here, or is given only by a custom field ID of another site (which
    /// is declined before the sections are placed).
    OffScreen(String),
}

/// Places each body section of `document`, in order (see [`SectionPlace`]).
/// The site's field list is read only for a section whose tagged ID the edit
/// screen lacks, that holds no value on the issue, and whose name a field of
/// the screen has.
async fn place_sections<'a>(
    client: &AtlassianClient,
    document: &'a JiraDocument,
    current: &JiraIssue,
    editmeta: &EditMeta,
    of_this_site: bool,
) -> Result<Vec<SectionPlace<'a>>> {
    let mut site: Option<Vec<JiraField>> = None;
    let mut places = Vec::with_capacity(document.sections.len());
    for section in &document.sections {
        let local = local_section(editmeta, section, of_this_site);
        if is_other_sites_id(&section.name, of_this_site)
            || is_off_screen(&local, current, editmeta)
        {
            places.push(SectionPlace::OffScreen(local.name.clone()));
            continue;
        }
        if of_this_site && !editmeta.fields.contains_key(&local.id) {
            let named = matching_ids(editmeta, &local.name);
            // The issue holds nothing under the tagged ID, as when the field
            // was cleared since the read, or the section was added by hand
            // (issue #729). The ID still tells it from the screen's field.
            if !named.is_empty()
                && is_namesake(site_fields(client, &mut site).await?, &local.id, &named)
            {
                places.push(SectionPlace::OffScreen(format!(
                    "{} ({})",
                    local.name, local.id
                )));
                continue;
            }
        }
        places.push(SectionPlace::Screen(local));
    }
    Ok(places)
}

/// Whether the issue holds a value under the section's own ID, a field the
/// edit screen lacks: the section is that field's, not that of a field of the
/// screen which shares its name.
fn is_off_screen(section: &CustomFieldSection, current: &JiraIssue, editmeta: &EditMeta) -> bool {
    !editmeta.fields.contains_key(&section.id)
        && current.custom_fields.iter().any(|f| f.id == section.id)
}

/// The field a `custom_fields:` entry keyed by `name` was read from, and the
/// screen's field of that name, when they differ: the issue holds a value
/// under the name only in fields the edit screen lacks (issue #729). The entry
/// is theirs, not that of the screen's field, which holds nothing.
fn read_from_another<'a>(
    current: &'a JiraIssue,
    editmeta: &'a EditMeta,
    name: &str,
) -> Option<(&'a str, &'a str)> {
    let [screen] = matching_ids(editmeta, name)[..] else {
        return None;
    };
    if screen == name {
        return None;
    }
    // A read shows the parent and the reporter only under keys of their own.
    let mut held = current
        .custom_fields
        .iter()
        .filter(|f| f.name == name && !matches!(f.id.as_str(), "parent" | "reporter"));
    if held.clone().any(|f| f.id == screen) {
        return None;
    }
    held.find(|f| !editmeta.fields.contains_key(&f.id))
        .map(|f| (f.id.as_str(), screen))
}

/// Refuses a document two of whose `custom_fields:` entries or body sections
/// name one field (issue #599). An entry that matches the issue counts, as the
/// other would be sent in its place. A field given an `explicit` value is left
/// out: that value replaces both. So is an entry or section of a field the
/// screen lacks, or given only by another site's ID. `places` are those of the
/// document's sections.
fn check_named_once(
    document: &JiraDocument,
    current: &JiraIssue,
    explicit: &BTreeMap<String, serde_json::Value>,
    editmeta: &EditMeta,
    of_this_site: bool,
    places: &[SectionPlace<'_>],
) -> Result<()> {
    let entries = document
        .frontmatter
        .custom_fields
        .keys()
        .filter(|name| !is_other_sites_id(name, of_this_site))
        .filter(|name| read_from_another(current, editmeta, name).is_none())
        .map(|name| (matching_ids(editmeta, name), FieldSource::Entry(name)));
    let sections = places.iter().filter_map(|place| {
        let SectionPlace::Screen(section) = place else {
            return None;
        };
        let mut ids = matching_ids(editmeta, &section.id);
        if ids.is_empty() {
            ids = matching_ids(editmeta, &section.name);
        }
        Some((ids, FieldSource::Section(&section.name)))
    });
    let mut claims = FieldClaims::default();
    for (ids, source) in entries.chain(sections) {
        // With no field or several, nothing is sent for it, or the resolver
        // says why not.
        if let [id] = ids.as_slice() {
            if !explicit.contains_key(*id) {
                claims.claim(editmeta, id, source)?;
            }
        }
    }
    Ok(())
}

fn conflict(name: &str, id: &str) -> anyhow::Error {
    anyhow!(
        "`custom_fields` entry `{name}` and another frontmatter entry both change field \
         `{id}`; keep one of them"
    )
}

fn read_only_warning(name: &str) -> String {
    format!("`{name}` is not editable on this issue; the document's new value was not written")
}

/// The warning that the `custom_fields:` entry `name` was read from field
/// `held`, which the edit screen lacks, so it is not written to `screen`, the
/// field of that name the screen has.
fn read_from_another_warning(name: &str, held: &str, screen: &str) -> String {
    format!(
        "`{name}` was not written: the issue holds its value of that name in {held}, which is \
         not editable on this issue; to set {screen}, the edit screen's `{name}`, key the entry \
         by that ID"
    )
}

/// The warning that a value given only by `id`, a custom field ID in a
/// document of another site, was not written.
fn other_sites_id_warning(id: &str) -> String {
    format!(
        "`{id}` was not written: the document's `instance` is another site, where this ID may \
         name another field"
    )
}

/// The single entry of a one-field resolution.
fn single(
    resolved: BTreeMap<String, serde_json::Value>,
    name: &str,
) -> Result<(String, serde_json::Value)> {
    resolved
        .into_iter()
        .next()
        .with_context(|| format!("Field `{name}` resolved to nothing"))
}

/// Editable field IDs that `name` refers to, preferring an exact ID.
pub(crate) fn matching_ids<'a>(editmeta: &'a EditMeta, name: &str) -> Vec<&'a str> {
    if let Some((id, _)) = editmeta.fields.get_key_value(name) {
        return vec![id.as_str()];
    }
    editmeta
        .fields
        .iter()
        .filter(|(_, f)| f.name == name)
        .map(|(id, _)| id.as_str())
        .collect()
}

/// Raw current values of every field `name` (an ID or a display name) refers
/// to. Empty when the issue holds no such value.
fn current_values(issue: &JiraIssue, name: &str) -> Vec<serde_json::Value> {
    let by_id: Vec<_> = issue
        .custom_fields
        .iter()
        .filter(|f| f.id == name)
        .map(|f| f.value.clone())
        .collect();
    if !by_id.is_empty() {
        return by_id;
    }
    // A custom field may share its name with a standard one (`Priority`).
    standard_value(issue, name)
        .into_iter()
        .chain(
            issue
                .custom_fields
                .iter()
                .filter(|f| f.name == name)
                .map(|f| f.value.clone()),
        )
        .collect()
}

/// The current value of a standard field, which [`JiraIssue`] keeps outside
/// `custom_fields`.
fn standard_value(issue: &JiraIssue, name: &str) -> Option<serde_json::Value> {
    let named = |value: &Option<String>| value.as_ref().map(|v| serde_json::json!(v));
    match name.to_ascii_lowercase().as_str() {
        "summary" => Some(serde_json::json!(issue.summary)),
        "labels" => Some(serde_json::json!(issue.labels)),
        "priority" => named(&issue.priority),
        "assignee" => named(&issue.assignee),
        "status" => named(&issue.status),
        "issuetype" | "issue type" => named(&issue.issue_type),
        "parent" => named(&issue.parent),
        "description" => issue.description_adf.clone(),
        _ => None,
    }
}

/// Whether a document value is what a read of `raw` would have produced.
///
/// The document value is taken as a read would render it, so that an older
/// document holding a whole issue object compares by its key (issue #142).
fn same_value(wanted: &serde_norway::Value, raw: &serde_json::Value) -> bool {
    if is_adf_document(raw) {
        if let Some(markdown) = wanted.as_str() {
            return serde_json::from_value::<AdfDocument>(raw.clone())
                .ok()
                .and_then(|doc| adf_to_markdown(&doc).ok())
                .is_some_and(|current| current.trim_matches('\n') == markdown.trim_matches('\n'));
        }
    }
    if let Some(same) = same_user_value(wanted, raw) {
        return same;
    }
    if let Some(same) = same_named_list(wanted, raw) {
        return same;
    }
    if let Some(same) = same_timetracking_value(wanted, raw) {
        return same;
    }
    if let Some(same) = same_cascading_value(wanted, raw) {
        return same;
    }
    if let Some(same) = same_sprint_value(wanted, raw) {
        return same;
    }
    let wanted = as_read(wanted);
    match extract_custom_field_scalar(raw) {
        Some(current) => yaml_equal(&wanted, &current),
        None => wanted.is_null() || wanted.as_sequence().is_some_and(Vec::is_empty),
    }
}

/// Whether `wanted` matches a `timetracking` JSON object `raw` returned by
/// Jira, or `None` when `raw` is not a time tracking object.
fn same_timetracking_value(wanted: &serde_norway::Value, raw: &serde_json::Value) -> Option<bool> {
    let map = raw.as_object()?;
    if map.is_empty()
        || !map.keys().all(|k| {
            matches!(k.as_str(), "originalEstimate" | "remainingEstimate")
                || TIMETRACKING_READ_ONLY_KEYS.contains(&k.as_str())
        })
    {
        return None;
    }
    let raw_orig = map
        .get("originalEstimate")
        .and_then(serde_json::Value::as_str);
    let raw_rem = map
        .get("remainingEstimate")
        .and_then(serde_json::Value::as_str);
    if clears(wanted) {
        return Some(raw_orig.is_none() && raw_rem.is_none());
    }
    let written = match wanted {
        serde_norway::Value::String(s) => {
            flow_collection(s).filter(serde_norway::Value::is_mapping)
        }
        _ => None,
    };
    let serde_norway::Value::Mapping(wanted_map) = written.as_ref().unwrap_or(wanted) else {
        return Some(false);
    };
    let Ok(parsed) = parse_timetracking_mapping(wanted_map, "") else {
        return Some(false);
    };
    if parsed.original_estimate.is_none() && parsed.remaining_estimate.is_none() {
        return Some(raw_orig.is_none() && raw_rem.is_none());
    }
    let orig_same = parsed
        .original_estimate
        .as_ref()
        .is_none_or(|w| w.as_option() == raw_orig);
    let rem_same = parsed
        .remaining_estimate
        .as_ref()
        .is_none_or(|w| w.as_option() == raw_rem);
    Some(orig_same && rem_same)
}

/// Whether `wanted` matches a Jira option / cascading-select object `raw`, or
/// `None` when `raw` is not one.
fn same_cascading_value(wanted: &serde_norway::Value, raw: &serde_json::Value) -> Option<bool> {
    let map = raw.as_object()?;
    let raw_val = map.get("value")?.as_str()?;
    let raw_child = map
        .get("child")
        .and_then(serde_json::Value::as_object)
        .filter(|c| c.get("value").is_some() || c.get("id").is_some());
    let is_option_url = map
        .get("self")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|u| u.contains("/customFieldOption/"));
    if raw_child.is_none() && !is_option_url {
        return None;
    }
    let raw_id = map.get("id").and_then(serde_json::Value::as_str);
    if clears(wanted) {
        return Some(false);
    }
    let Ok(selection) = parse_cascading_input(wanted, "") else {
        return Some(false);
    };
    let parent_same = match &selection.parent {
        OptionSelector::Value(v) => v == raw_val,
        OptionSelector::Id(id) => raw_id == Some(id.as_str()),
    };
    let child_same = match (&selection.child, raw_child) {
        (None, None) => true,
        (Some(child), Some(rc)) => match child {
            OptionSelector::Value(v) => {
                rc.get("value").and_then(serde_json::Value::as_str) == Some(v.as_str())
            }
            OptionSelector::Id(id) => {
                rc.get("id").and_then(serde_json::Value::as_str) == Some(id.as_str())
            }
        },
        _ => false,
    };
    Some(parent_same && child_same)
}

/// Whether `wanted` matches a Jira Software sprint list `raw`, or `None` when
/// `raw` is not a list of sprint objects.
fn same_sprint_value(wanted: &serde_norway::Value, raw: &serde_json::Value) -> Option<bool> {
    let items = raw.as_array().filter(|a| !a.is_empty())?;
    let sprints: Vec<(u64, &str)> = items
        .iter()
        .map(|item| {
            let obj = item.as_object()?;
            let id = obj.get("id")?.as_u64()?;
            let _name = obj.get("name")?.as_str()?;
            let state = obj.get("state")?.as_str()?;
            if !matches!(
                state.to_ascii_lowercase().as_str(),
                "active" | "future" | "closed"
            ) {
                return None;
            }
            Some((id, state))
        })
        .collect::<Option<Vec<_>>>()?;

    let raw_current = sprints
        .iter()
        .find(|(_, state)| state.eq_ignore_ascii_case("active"))
        .or_else(|| {
            sprints
                .iter()
                .find(|(_, state)| state.eq_ignore_ascii_case("future"))
        })
        .map(|(id, _)| *id);

    if clears(wanted) || wanted.as_sequence().is_some_and(Vec::is_empty) {
        return Some(raw_current.is_none());
    }
    if extract_custom_field_scalar(raw).is_some_and(|current| yaml_equal(wanted, &current)) {
        return Some(true);
    }
    match extract_sprint_id(wanted, "") {
        Ok(Some(id)) => Some(raw_current == Some(id)),
        Ok(None) => Some(raw_current.is_none()),
        Err(_) => Some(false),
    }
}

/// Whether a document value names the users a user-valued field holds, or
/// `None` when `raw` is not a user with an account ID, or a list of them
/// (issue #361).
///
/// A user written with an `account_id` matches by that ID alone, so a display
/// name that changed since the read is not a change. A user written by name
/// only (a plain string, as a read wrote it before account IDs were given, or
/// a mapping without `account_id`) matches by display name. A list matches
/// user by user, in order.
fn same_user_value(wanted: &serde_norway::Value, raw: &serde_json::Value) -> Option<bool> {
    if let Some((account_id, name)) = user_account(raw) {
        return Some(same_user(wanted, account_id, name));
    }
    let users = raw
        .as_array()
        .filter(|items| !items.is_empty())?
        .iter()
        .map(user_account)
        .collect::<Option<Vec<_>>>()?;
    // Listed as a write takes it: a sequence, `[a, b]` or `a, b` as text, or
    // one user.
    let wanted = user_list_elements(wanted);
    Some(
        wanted.len() == users.len()
            && wanted
                .iter()
                .zip(users)
                .all(|(wanted, (account_id, name))| same_user(wanted, account_id, name)),
    )
}

/// Whether one document value names the user with `account_id` and display
/// `name`; see [`same_user_value`].
fn same_user(wanted: &serde_norway::Value, account_id: &str, name: Option<&str>) -> bool {
    use serde_norway::Value as Y;
    let named = |written: Option<&str>| written.is_some() && written == name;
    match wanted {
        // The account ID alone, as a write takes it, or a display name.
        Y::String(written) => match flow_collection(written) {
            Some(user @ Y::Mapping(_)) => same_user(&user, account_id, name),
            _ => written.trim() == account_id || named(Some(written)),
        },
        Y::Number(written) => written.to_string() == account_id,
        Y::Mapping(user) => {
            // Jira's own user object (pasted from `--format adf`) is read the
            // same way, by its `accountId` or else its `displayName`.
            let field = |key: &str, jira_key: &str| user.get(key).or_else(|| user.get(jira_key));
            // An all-digit ID written without quotes reads as a number.
            let written_id = match field("account_id", "accountId") {
                Some(Y::String(id)) => Some(id.trim().to_string()),
                Some(Y::Number(id)) => Some(id.to_string()),
                _ => None,
            };
            match written_id.filter(|id| !id.is_empty()) {
                Some(id) => id == account_id,
                None => named(field("name", "displayName").and_then(Y::as_str)),
            }
        }
        _ => false,
    }
}

/// Whether a document value lists the components or versions a field holds, or
/// `None` when `raw` is not a list of them (issue #525).
///
/// The value is listed as a write takes it and matched item by item, in order.
/// An older read wrote each one as the whole object, which still matches.
fn same_named_list(wanted: &serde_norway::Value, raw: &serde_json::Value) -> Option<bool> {
    let held = NamedItem::list(raw)?;
    // A value that is no list, such as `null`, empties the field or is refused.
    let Ok(wanted) = list_items(wanted, "") else {
        return Some(false);
    };
    Some(
        wanted.len() == held.len()
            && wanted
                .iter()
                .zip(held)
                .all(|(wanted, item)| names_item(wanted, item)),
    )
}

/// Whether one element of a document's list names `item`: its name or ID, or a
/// mapping with that `name`, or with no `name` and that `id`. As in a write, a
/// mapping's name decides over its ID, and a decimal names nothing (it may not
/// be as written), so the list reads as changed and the write refuses it.
fn names_item(wanted: &serde_norway::Value, item: NamedItem<'_>) -> bool {
    match wanted {
        serde_norway::Value::Mapping(mapping) => {
            // The refusal, which names the field, is the write's to give.
            let entry = |key: &str| mapping_text(mapping, key, "");
            match (entry("name"), entry("id")) {
                (Ok(Some(name)), Ok(_)) => name == item.name,
                (Ok(None), Ok(id)) => id.is_some_and(|id| id == item.id),
                _ => false,
            }
        }
        other => name_or_id_text(other, "")
            .ok()
            .flatten()
            .is_some_and(|written| written == item.name || written == item.id),
    }
}

/// Whether `payload` sends by ID the components or versions `raw` holds, all
/// of them and no others, in any order.
fn sends_held_items(payload: &serde_json::Value, raw: &serde_json::Value) -> bool {
    let sent = payload.as_array().and_then(|items| {
        items
            .iter()
            .map(|item| item.get("id")?.as_str())
            .collect::<Option<Vec<_>>>()
    });
    let (Some(mut sent), Some(held)) = (sent, NamedItem::list(raw)) else {
        return false;
    };
    let mut held: Vec<&str> = held.iter().map(|item| item.id).collect();
    sent.sort_unstable();
    held.sort_unstable();
    sent == held
}

/// A document value as a read renders it: an issue object becomes its key.
/// Only mappings change; anything else is returned as it is.
fn as_read(value: &serde_norway::Value) -> serde_norway::Value {
    if !value.is_mapping() {
        return value.clone();
    }
    match serde_json::to_value(value) {
        // An object always reads as something.
        Ok(json) => extract_custom_field_scalar(&json).unwrap_or_default(),
        // A mapping JSON cannot hold (a key that is not text) stays as it is.
        Err(_) => value.clone(),
    }
}

/// One-line rendering of a document value, as a read would show it.
fn preview_document_value(value: &serde_norway::Value) -> String {
    render_value(&as_read(value))
}

/// Whether the document value `a` is the value `b` a read gives: YAML equality
/// that does not distinguish `8` from `8.0`, nor a whole number or boolean from
/// the text of it.
fn yaml_equal(a: &serde_norway::Value, b: &serde_norway::Value) -> bool {
    use serde_norway::Value as Y;
    match (a, b) {
        (Y::Number(x), Y::Number(y)) => x == y || x.as_f64() == y.as_f64(),
        // A whole number the document writes is the text of its digits (issue
        // #594), and a number it writes as text (`+5`) is that number.
        (Y::Number(wanted), Y::String(held)) => !wanted.is_f64() && wanted.to_string() == *held,
        // So is an unquoted `true` or `false` that text (issue #627).
        (Y::Bool(wanted), Y::String(held)) => wanted.to_string() == *held,
        (Y::String(wanted), Y::Number(held)) => {
            number_from_text(wanted).is_some_and(|wanted| wanted.as_f64() == held.as_f64())
        }
        (Y::Sequence(x), Y::Sequence(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| yaml_equal(x, y))
        }
        (Y::Mapping(x), Y::Mapping(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|w| yaml_equal(v, w)))
        }
        _ => a == b,
    }
}

pub(crate) fn truncate(text: String) -> String {
    if text.chars().count() <= PREVIEW_CHARS {
        return text;
    }
    let head: String = text.chars().take(PREVIEW_CHARS).collect();
    format!("{head}...")
}

fn preview_json(value: &serde_json::Value) -> String {
    if value.is_null() {
        return "(none)".to_string();
    }
    if is_adf_document(value) {
        return "(rich text)".to_string();
    }
    truncate(value.to_string())
}

fn preview_str(value: &str) -> String {
    preview_json(&serde_json::Value::String(value.to_string()))
}

fn preview_optional(value: &str) -> String {
    if value.is_empty() {
        "(none)".to_string()
    } else {
        preview_str(value)
    }
}

/// Renders a raw API value the way a read would show it.
fn preview_raw(raw: &serde_json::Value) -> String {
    if is_adf_document(raw) {
        return preview_json(raw);
    }
    // A team as a read gives it is cut short before its name or ID.
    if let Some(team) = held_team_label(raw) {
        return team;
    }
    extract_custom_field_scalar(raw).map_or_else(|| "(none)".to_string(), |v| render_value(&v))
}

fn preview_current(issue: &JiraIssue, id: &str) -> String {
    current_values(issue, id)
        .first()
        .map_or_else(|| "(not read)".to_string(), preview_raw)
}

/// One-line rendering of a document value.
fn render_value(value: &serde_norway::Value) -> String {
    serde_json::to_value(value).map_or_else(|_| "(unprintable)".to_string(), |v| preview_json(&v))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_types::JiraCustomField;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(url: &str) -> AtlassianClient {
        AtlassianClient::new(url, "user@test.com", "token").unwrap()
    }

    fn adf(text: &str) -> serde_json::Value {
        serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": text}]}]
        })
    }

    /// Invented account IDs of the people in the tests.
    const ALICE_ID: &str = "123456:00000000-0000-0000-0000-00000000000a";
    const BOB_ID: &str = "123456:00000000-0000-0000-0000-00000000000b";
    const RITA_ID: &str = "123456:00000000-0000-0000-0000-00000000000c";

    fn issue() -> JiraIssue {
        JiraIssue {
            parent: None,
            key: "PROJ-1".to_string(),
            summary: "Old summary".to_string(),
            description_adf: Some(adf("Body")),
            status: Some("To Do".to_string()),
            issue_type: Some("Task".to_string()),
            assignee: Some("Alice Example".to_string()),
            assignee_account_id: Some(ALICE_ID.to_string()),
            reporter: Some("Rita Example".to_string()),
            reporter_account_id: Some(RITA_ID.to_string()),
            priority: Some("Medium".to_string()),
            labels: vec!["alpha".to_string(), "beta".to_string()],
            custom_fields: vec![
                custom("customfield_1", "Points", serde_json::json!(8.0)),
                custom(
                    "customfield_2",
                    "Severity",
                    serde_json::json!({"self": "u", "value": "Low", "id": "1"}),
                ),
                custom("customfield_3", "Notes", adf("Some notes")),
                custom("created", "Created", serde_json::json!("2026-01-01")),
            ],
        }
    }

    fn custom(id: &str, name: &str, value: serde_json::Value) -> JiraCustomField {
        JiraCustomField {
            id: id.to_string(),
            name: name.to_string(),
            value,
        }
    }

    fn editmeta_body() -> serde_json::Value {
        let textarea = "com.atlassian.jira.plugin.system.customfieldtypes:textarea";
        serde_json::json!({"fields": {
            "customfield_1": {"name": "Points", "schema": {"type": "number"}},
            "customfield_2": {"name": "Severity", "schema": {"type": "option"},
                "allowedValues": [{"value": "Low"}, {"value": "High"}]},
            "customfield_3": {"name": "Notes",
                "schema": {"type": "string", "custom": textarea}},
            "priority": {"name": "Priority", "schema": {"type": "priority"}},
            "issuetype": {"name": "Issue Type", "schema": {"type": "issuetype"},
                "allowedValues": [{"name": "Task"}, {"name": "Bug"}, {"name": "Story"}]}
        }})
    }

    /// The priorities of project `PROJ` in the tests.
    const PRIORITIES: [&str; 4] = ["Highest", "High", "Medium", "Low"];

    async fn mount_editmeta(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(editmeta_body()))
            .mount(server)
            .await;
    }

    /// Mounts an edit screen of `PROJ-1` that has the Reporter field, as a
    /// user with the Modify Reporter permission sees it.
    async fn mount_reporter_editmeta(server: &MockServer) {
        let mut body = editmeta_body();
        body["fields"]["reporter"] = serde_json::json!({"name": "Reporter", "schema": {"type": "user", "system": "reporter"}});
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    /// Paths of the requests `server` received.
    async fn request_paths(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_string())
            .collect()
    }

    /// The `instance` of the test documents, which [`plan`] takes to mean the
    /// mock server.
    const SITE: &str = "https://example.atlassian.net";

    fn document(frontmatter: &str, body: &str) -> JiraDocument {
        JiraDocument::parse(&format!(
            "---\ntype: jira\ninstance: {SITE}\n{frontmatter}---\n\n{body}"
        ))
        .unwrap()
    }

    /// `doc` as read from `server`, unless it names a site of its own.
    fn on_site(doc: &JiraDocument, server: &MockServer) -> JiraDocument {
        let mut doc = doc.clone();
        if doc.frontmatter.instance == SITE {
            doc.frontmatter.instance = server.uri();
        }
        doc
    }

    async fn plan(server: &MockServer, doc: &JiraDocument) -> Result<FieldPlan> {
        plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(doc, server),
            &issue(),
            &BTreeMap::new(),
            &mut None,
        )
        .await
    }

    #[tokio::test]
    async fn an_emptied_read_only_line_is_declined() {
        // Issue rust-works/jiraiya#639.
        let server = MockServer::start().await;
        for (lines, warning) in [
            (
                "status: ''\n",
                "`status` is read-only here and stays \"To Do\"; use `jira transition` (MCP: \
                 `jira_transition`) to move the issue to another status",
            ),
            (
                "status:\n",
                "`status` is read-only here and stays \"To Do\"; use `jira transition` (MCP: \
                 `jira_transition`) to move the issue to another status",
            ),
            (
                "project:\n",
                "`project` is read-only here; PROJ-1 stays in project \"PROJ\"",
            ),
            (
                "reporter: ''\n",
                "an emptied `reporter` does not clear the reporter, which stays \"Rita Example\"; \
                 where the project allows an issue without one, use `jira write --reporter \"\"` \
                 (MCP: `jira_write` with `reporter: \"\"`)",
            ),
            (
                "reporter:\nreporter_account_id:\n",
                "an emptied `reporter` does not clear the reporter, which stays \"Rita Example\"; \
                 where the project allows an issue without one, use `jira write --reporter \"\"` \
                 (MCP: `jira_write` with `reporter: \"\"`)",
            ),
        ] {
            let doc = document(&format!("summary: Old summary\n{lines}"), "Body\n");
            let plan = plan(&server, &doc).await.unwrap();
            assert!(plan.fields.is_empty(), "{lines:?}: {:?}", plan.fields);
            assert_eq!(plan.warnings, [warning], "{lines:?}");
            assert_eq!(plan.not_applied, plan.warnings, "{lines:?}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_empty_line_for_a_value_the_issue_lacks_asks_for_nothing() {
        let server = MockServer::start().await;
        let current = JiraIssue {
            status: None,
            reporter: None,
            reporter_account_id: None,
            ..issue()
        };
        let doc = document("summary: Old summary\nstatus:\nreporter: ''\n", "Body\n");
        let plan = plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(&doc, &server),
            &current,
            &BTreeMap::new(),
            &mut None,
        )
        .await
        .unwrap();
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    }

    #[tokio::test]
    async fn an_emptied_reporter_beside_a_changed_account_id_only_informs() {
        let server = MockServer::start().await;
        mount_reporter_editmeta(&server).await;
        let doc = document(
            &format!("summary: Old summary\nreporter:\nreporter_account_id: {BOB_ID}\n"),
            "Body\n",
        );
        let plan = plan(&server, &doc).await.unwrap();
        assert_eq!(
            plan.fields["reporter"],
            serde_json::json!({"accountId": BOB_ID})
        );
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
        assert!(plan.not_applied.is_empty(), "{:?}", plan.not_applied);
    }

    #[tokio::test]
    async fn an_explicit_reporter_overrides_an_emptied_one() {
        let server = MockServer::start().await;
        let explicit = BTreeMap::from([(
            "reporter".to_string(),
            serde_json::json!({"accountId": ALICE_ID}),
        )]);
        let doc = document("summary: Old summary\nreporter:\n", "Body\n");
        let plan = plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(&doc, &server),
            &issue(),
            &explicit,
            &mut None,
        )
        .await
        .unwrap();
        assert_eq!(plan.warnings, [overridden_warning("reporter")]);
        assert_eq!(
            plan.fields["reporter"],
            serde_json::json!({"accountId": ALICE_ID})
        );
    }

    /// [`issue`] whose rich-text field `Notes` holds `value`, or nothing.
    fn issue_with_notes(value: Option<serde_json::Value>) -> JiraIssue {
        let mut issue = issue();
        issue.custom_fields.retain(|f| f.id != "customfield_3");
        issue
            .custom_fields
            .extend(value.map(|value| custom("customfield_3", "Notes", value)));
        issue
    }

    /// The `Notes` value sent when a document gives it, in `frontmatter` or in
    /// `sections` after the body, to an issue holding `held`.
    async fn notes_sent(
        held: Option<serde_json::Value>,
        frontmatter: &str,
        sections: &str,
    ) -> Option<serde_json::Value> {
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        let doc = document(
            &format!("summary: Old summary\n{frontmatter}"),
            &format!("Body\n{sections}"),
        );
        let plan = plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(&doc, &server),
            &issue_with_notes(held),
            &BTreeMap::new(),
            &mut None,
        )
        .await
        .unwrap();
        assert!(
            plan.fields.keys().all(|id| id == "customfield_3"),
            "{:?}",
            plan.fields
        );
        assert_eq!(plan.changes.len(), plan.fields.len(), "{:?}", plan.changes);
        plan.fields.get("customfield_3").cloned()
    }

    /// A body section giving `Notes` as `markdown`.
    fn notes_section(markdown: &str) -> String {
        format!("\n---\n<!-- field: Notes (customfield_3) -->\n\n{markdown}\n")
    }

    /// A `custom_fields:` entry giving `Notes` as `value`.
    fn notes_entry(value: &serde_json::Value) -> String {
        format!("custom_fields:\n  Notes: {value}\n")
    }

    /// Notes holding text and an untitled image.
    const NOTES: &str = "Some notes\n\n![shot](https://example.com/a.png)";

    /// [`NOTES`] with a title typed on the image, which conversion drops.
    const TITLED: &str = "Some notes\n\n![shot](https://example.com/a.png \"Typed\")";

    /// [`NOTES`] as Jira holds it.
    fn notes_body() -> serde_json::Value {
        serde_json::to_value(markdown_to_adf(NOTES).unwrap()).unwrap()
    }

    /// [`notes_body`] with an attribute that conversion to JFM and back does
    /// not carry: an id that is a number, where JFM reads only a string.
    fn notes_jfm_does_not_carry() -> serde_json::Value {
        let mut body = notes_body();
        body["content"][0]["attrs"] = serde_json::json!({"localId": 7});
        body
    }

    #[tokio::test]
    async fn a_rich_text_value_that_changes_nothing_is_not_sent() {
        // Issue rust-works/jiraiya#639. The text differs, so the value is
        // converted, and gives what the field holds.
        let held = || Some(notes_body());
        assert_eq!(notes_sent(held(), "", &notes_section(TITLED)).await, None);
        let entry = notes_entry(&serde_json::json!(TITLED));
        assert_eq!(notes_sent(held(), &entry, "").await, None);
        // A raw ADF value that spells the held one another way.
        let mut raw = notes_body();
        raw["content"][0]["attrs"] = serde_json::json!({"localId": ""});
        assert_eq!(notes_sent(held(), &notes_entry(&raw), "").await, None);
        // A real change is sent.
        let sent = notes_sent(held(), "", &notes_section("Other notes")).await;
        assert_eq!(sent, Some(adf("Other notes")));
    }

    #[tokio::test]
    async fn a_value_giving_what_a_read_gives_is_not_sent_over_what_a_read_does_not_show() {
        let held = || Some(notes_jfm_does_not_carry());
        assert_eq!(notes_sent(held(), "", &notes_section(TITLED)).await, None);
        let entry = notes_entry(&serde_json::json!(TITLED));
        assert_eq!(notes_sent(held(), &entry, "").await, None);
        // A respelling that drops nothing is a value like any other.
        let respelt = NOTES.replace("\n\n", "\n\n\n");
        let sent = notes_sent(held(), "", &notes_section(&respelt)).await;
        assert!(sent.is_some());
        // A raw ADF value says exactly what it holds, so it is sent, whether
        // written as a mapping or as text.
        for raw in [notes_body(), serde_json::json!(notes_body().to_string())] {
            let sent = notes_sent(held(), &notes_entry(&raw), "").await;
            assert!(
                sent.as_ref()
                    .is_some_and(|sent| same_document(Some(sent), Some(&notes_body()))),
                "{raw}: {sent:?}"
            );
        }
        let sent = notes_sent(held(), "", &notes_section("Other notes")).await;
        assert_eq!(sent, Some(adf("Other notes")));
    }

    #[test]
    fn only_a_new_warning_beside_all_the_held_ones_leaves_a_value_unsent() {
        // A value a read does not show whole, whose markdown conversion warns
        // about too: a table without cells.
        let mut held = notes_jfm_does_not_carry();
        held["content"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"type": "table",
                "content": [{"type": "tableRow", "content": []}]}));
        let shown = rich_text_markdown(&held).unwrap();
        let (converted, own) = warnings::probe(|| markdown_to_adf(&shown));
        let payload = serde_json::to_value(converted.unwrap()).unwrap();
        // Not what the field holds, so the warnings decide.
        assert!(!same_document(Some(&held), Some(&payload)), "{payload}");
        assert!(!own.is_empty(), "{shown:?}");
        let current = issue_with_notes(Some(held));
        let unsent =
            |warned: &[String]| says_what_is_held(&payload, &current, "customfield_3", warned);
        let typed = "something typed".to_string();
        assert!(unsent(&[own.clone(), vec![typed.clone()]].concat()));
        // Nothing typed was dropped.
        assert!(!unsent(&own));
        assert!(!unsent(&[]));
        // Something the held value warns about was removed.
        assert!(!unsent(&[typed]));
    }

    #[tokio::test]
    async fn clearing_an_unset_rich_text_field_sends_nothing() {
        for value in [serde_json::Value::Null, serde_json::json!("")] {
            let entry = notes_entry(&value);
            assert_eq!(notes_sent(None, &entry, "").await, None, "{value}");
            assert_eq!(
                notes_sent(Some(adf("Some notes")), &entry, "").await,
                Some(serde_json::Value::Null),
                "{value}"
            );
        }
        assert_eq!(notes_sent(None, "", &notes_section("")).await, None);
    }

    #[tokio::test]
    async fn a_declined_value_is_recorded_as_not_applied() {
        // Issue rust-works/jiraiya#616. The issue is not on another site, so
        // every warning here declines something.
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        let doc = document(
            "key: PROJ-1\nsummary: ''\nstatus: Done\nproject: OTHER\nreporter: Someone Else\n\
             parent: PROJ-2\ncustom_fields:\n  Created: '2026-02-02'\n",
            "Body\n",
        );
        let plan = plan(&server, &doc).await.unwrap();
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert_eq!(plan.warnings.len(), 6, "{:?}", plan.warnings);
        assert_eq!(plan.not_applied, plan.warnings);
    }

    #[tokio::test]
    async fn a_warning_that_only_informs_is_not_recorded_as_not_applied() {
        // Another site without a `key`, and names not looked up because their
        // account IDs changed too.
        let server = MockServer::start().await;
        mount_reporter_editmeta(&server).await;
        let doc = JiraDocument::parse(&format!(
            "---\ntype: jira\ninstance: https://other.example.com\nsummary: Old summary\n\
             assignee: Bob\nassignee_account_id: {BOB_ID}\nreporter: Bob\n\
             reporter_account_id: {BOB_ID}\n---\n\nBody\n"
        ))
        .unwrap();
        let plan = plan(&server, &doc).await.unwrap();
        assert_eq!(plan.warnings.len(), 3, "{:?}", plan.warnings);
        assert!(plan.not_applied.is_empty(), "{:?}", plan.not_applied);
    }

    #[test]
    fn only_a_warning_the_held_value_does_not_give_is_new_to_a_field() {
        let titled = "![a](https://example.com/a.png \"one\")\n";
        let warned = warnings::probe(|| markdown_to_adf(titled)).1;
        assert_eq!(warned.len(), 1, "{warned:?}");
        // What the held value reads as no longer has the title ADF dropped,
        // and a value that is not rich text gives nothing.
        let image = warnings::discard(|| markdown_to_adf(titled)).unwrap();
        let held = [serde_json::to_value(image).unwrap(), serde_json::json!(8.0)];
        let ((), reported) = warnings::collect_sync(|| {
            assert_eq!(newly_warned(warned.clone(), &held), warned);
            assert!(newly_warned(Vec::new(), &held).is_empty());
        });
        assert!(reported.is_empty(), "{reported:?}");
        // One the held value's own markdown gives is not new.
        let linked = serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "table", "content": [{"type": "tableRow", "content": []}]}]});
        let shown = rich_text_markdown(&linked).unwrap();
        let again = warnings::probe(|| markdown_to_adf(&shown)).1;
        assert!(!again.is_empty(), "{shown:?}");
        assert!(newly_warned(again, &[linked]).is_empty());
    }

    #[tokio::test]
    async fn a_document_cannot_give_the_description_twice() {
        // Issue #187: the body is the description, so a custom field entry or
        // a body section for it would silently replace the body.
        let server = MockServer::start().await;
        let mut editmeta = editmeta_body();
        editmeta["fields"]["description"] = serde_json::json!({
            "name": "Description",
            "schema": {"type": "string", "system": "description"}
        });
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(editmeta))
            .mount(&server)
            .await;

        for (doc, wanted) in [
            (
                document(
                    "summary: Old summary\ncustom_fields:\n  Description: Other\n",
                    "Body\n",
                ),
                "`Description` is the description",
            ),
            (
                document(
                    "summary: Old summary\n",
                    "Body\n\n---\n<!-- field: Description (description) -->\n\nOther\n",
                ),
                "The body section for `Description` is the description",
            ),
        ] {
            let err = plan(&server, &doc).await.unwrap_err().to_string();
            assert!(err.contains(wanted), "{err}");
        }
    }

    const UNCHANGED: &str = "key: PROJ-1\nsummary: Old summary\nstatus: To Do\nissue_type: Task\n\
        assignee: Alice Example\nassignee_account_id: 123456:00000000-0000-0000-0000-00000000000a\n\
        reporter: Rita Example\nreporter_account_id: 123456:00000000-0000-0000-0000-00000000000c\n\
        priority: Medium\nlabels:\n- beta\n- alpha\n";

    #[tokio::test]
    async fn an_unedited_document_changes_nothing_and_needs_no_request() {
        let server = MockServer::start().await;
        let doc = document(
            &format!(
                "{UNCHANGED}custom_fields:\n  Points: 8\n  Severity: Low\n  Created: '2026-01-01'\n"
            ),
            "Body\n\n---\n<!-- field: Notes (customfield_3) -->\n\nSome notes\n",
        );
        let plan = plan(&server, &doc).await.unwrap();
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    // ── user-valued custom fields (issue #361) ────────────────

    const CAROL_ID: &str = "123456:00000000-0000-0000-0000-00000000000d";
    const DAN_ID: &str = "123456:00000000-0000-0000-0000-00000000000e";
    /// An older, all-digit account ID.
    const ERIN_ID: &str = "123456789012345678901234";

    fn user(account_id: &str, name: &str) -> serde_json::Value {
        serde_json::json!({
            "accountId": account_id,
            "displayName": name,
            "active": true,
            "accountType": "atlassian"
        })
    }

    /// The test issue with a user picker (`Reviewer`), a multi-user picker
    /// (`Approvers`) and a user picker holding a Server-style user with no
    /// account ID (`Owner`).
    fn issue_with_users() -> JiraIssue {
        let mut issue = issue();
        issue.custom_fields.extend([
            custom(
                "customfield_20",
                "Reviewer",
                user(CAROL_ID, "Carol Example"),
            ),
            custom(
                "customfield_21",
                "Approvers",
                serde_json::json!([user(DAN_ID, "Dan Example"), user(ERIN_ID, "Erin Example")]),
            ),
            custom(
                "customfield_22",
                "Owner",
                serde_json::json!({"name": "frank", "displayName": "Frank Example"}),
            ),
        ]);
        issue
    }

    async fn plan_against(
        server: &MockServer,
        doc: &JiraDocument,
        current: &JiraIssue,
    ) -> FieldPlan {
        plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(doc, server),
            current,
            &BTreeMap::new(),
            &mut None,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_read_document_with_user_fields_writes_back_unchanged() {
        let server = MockServer::start().await;
        let current = issue_with_users();
        let rendered = crate::atlassian::document::issue_to_jfm_document(&current, SITE)
            .unwrap()
            .render()
            .unwrap();
        assert!(
            rendered.contains(&format!("account_id: {CAROL_ID}")),
            "{rendered}"
        );
        assert!(rendered.contains("Owner: Frank Example"), "{rendered}");
        let doc = JiraDocument::parse(&rendered).unwrap();
        let plan = plan_against(&server, &doc, &current).await;
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn user_fields_written_by_name_or_with_a_stale_name_are_unchanged() {
        let server = MockServer::start().await;
        let current = issue_with_users();
        let bare_ids =
            format!("  Reviewer: {CAROL_ID}\n  Approvers:\n  - {DAN_ID}\n  - '{ERIN_ID}'\n");
        let ids_as_text = format!(
            "  Reviewer: '{{account_id: \"{CAROL_ID}\"}}'\n  Approvers: '{DAN_ID}, {ERIN_ID}'\n"
        );
        // A display name changed since the read: the ID decides.
        let renamed = format!(
            "  Reviewer:\n    name: Carol Old Name\n    account_id: {CAROL_ID}\n  \
             Approvers:\n  - name: Dan Example\n    account_id: ' {DAN_ID} '\n  \
             - account_id: '{ERIN_ID}'\n"
        );
        for custom_fields in [
            // As a read wrote them before account IDs were given.
            "  Reviewer: Carol Example\n  Approvers:\n  - Dan Example\n  - Erin Example\n",
            renamed.as_str(),
            // Jira's own user objects, as `--format adf` gives them.
            "  Reviewer:\n    accountId: 123456:00000000-0000-0000-0000-00000000000d\n    \
             displayName: Carol Old Name\n  Approvers:\n  - displayName: Dan Example\n  \
             - accountId: '123456789012345678901234'\n",
            // A mapping without an ID, or with an emptied one, goes by name.
            "  Reviewer:\n    name: Carol Example\n    account_id: ''\n  \
             Approvers:\n  - name: Dan Example\n  - name: Erin Example\n",
            // The IDs alone, as a write takes them (issue #374).
            &bare_ids,
            &ids_as_text,
        ] {
            let doc = document(
                &format!("{UNCHANGED}custom_fields:\n{custom_fields}"),
                "Body\n",
            );
            let plan = plan_against(&server, &doc, &current).await;
            assert!(plan.fields.is_empty(), "{custom_fields}: {:?}", plan.fields);
            assert!(
                plan.warnings.is_empty(),
                "{custom_fields}: {:?}",
                plan.warnings
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn an_all_digit_account_id_matches_written_as_a_number() {
        // A read quotes it; one typed without quotes reads as a number.
        let raw = user("5570581234", "Erin Example");
        let wanted: serde_norway::Value = serde_norway::from_str("account_id: 5570581234").unwrap();
        assert!(wanted["account_id"].is_number());
        assert!(same_value(&wanted, &raw));
        // The ID alone, written the same way (issue #374).
        assert!(same_value(&wanted["account_id"], &raw));
        assert!(!same_value(
            &serde_norway::Value::Number(5_570_581_235_u64.into()),
            &raw
        ));
    }

    #[test]
    fn user_values_that_name_someone_else_are_changes() {
        let reviewer = user(CAROL_ID, "Carol Example");
        let approvers = serde_json::json!([user(DAN_ID, "Dan Example"), user(ERIN_ID, "Erin")]);
        let yaml = |text: &str| serde_norway::from_str::<serde_norway::Value>(text).unwrap();
        for (wanted, raw) in [
            (
                yaml(&format!("{{name: Carol Example, account_id: '{DAN_ID}'}}")),
                &reviewer,
            ),
            (yaml("Somebody Else"), &reviewer),
            (yaml("{name: Somebody Else}"), &reviewer),
            (yaml("{}"), &reviewer),
            (yaml("~"), &reviewer),
            (yaml("[Carol Example]"), &reviewer),
            // Reordered, shortened, or not a list.
            (
                yaml(&format!(
                    "[{{account_id: '{ERIN_ID}'}}, {{account_id: '{DAN_ID}'}}]"
                )),
                &approvers,
            ),
            (yaml(&format!("[{{account_id: '{DAN_ID}'}}]")), &approvers),
            (yaml("Dan Example"), &approvers),
        ] {
            assert!(!same_value(&wanted, raw), "{wanted:?} vs {raw}");
        }
        // An empty list and a list holding other things are not users.
        assert_eq!(same_user_value(&yaml("[]"), &serde_json::json!([])), None);
        assert_eq!(
            same_user_value(&yaml("[a]"), &serde_json::json!([user(DAN_ID, "Dan"), "a"])),
            None
        );
    }

    #[tokio::test]
    async fn a_changed_user_field_without_a_custom_type_is_skipped_with_a_warning() {
        // A user field with no custom type is a system one, such as the
        // assignee's, which has frontmatter of its own: a changed value is
        // reported, not sent.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {
                    "customfield_20": {"name": "Reviewer", "schema": {"type": "user"}}
                }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let doc = document(
            &format!(
                "{UNCHANGED}custom_fields:\n  Reviewer:\n    name: Dan Example\n    \
                 account_id: {DAN_ID}\n"
            ),
            "Body\n",
        );
        let plan = plan_against(&server, &doc, &issue_with_users()).await;
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert_eq!(
            plan.warnings,
            [
                "`Reviewer` cannot be written from a document (field type `user`); the \
              document's value was skipped"
            ]
        );
    }

    // ── version pickers (issue #404) ──────────────────────────

    /// The test issue with the version picker `Target version` at `1.0`.
    fn issue_with_version() -> JiraIssue {
        let mut issue = issue();
        issue.custom_fields.push(custom(
            "customfield_30",
            "Target version",
            serde_json::json!({
                "self": "https://example.atlassian.net/rest/api/3/version/10200",
                "id": "10200",
                "name": "1.0",
                "archived": false,
                "released": false
            }),
        ));
        issue
    }

    #[tokio::test]
    async fn a_read_document_with_a_version_picker_writes_back_unchanged() {
        let server = MockServer::start().await;
        let current = issue_with_version();
        let rendered = crate::atlassian::document::issue_to_jfm_document(&current, SITE)
            .unwrap()
            .render()
            .unwrap();
        let doc = JiraDocument::parse(&rendered).unwrap();
        let plan = plan_against(&server, &doc, &current).await;
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_changed_version_picker_is_sent_by_id() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {
                    "customfield_30": {"name": "Target version", "schema": {"type": "version",
                        "custom": "com.atlassian.jira.plugin.system.customfieldtypes:version"},
                        "allowedValues": [
                            {"id": "10200", "name": "1.0"},
                            {"id": "10201", "name": "2.0"}
                        ]}
                }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let doc = document(
            &format!("{UNCHANGED}custom_fields:\n  Target version: '2.0'\n"),
            "Body\n",
        );
        let plan = plan_against(&server, &doc, &issue_with_version()).await;
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        assert_eq!(
            plan.fields,
            BTreeMap::from([(
                "customfield_30".to_string(),
                serde_json::json!({"id": "10201"})
            )])
        );
    }

    // ── lists of components and versions (issue #525) ─────────

    /// A component or version as a read of `PROJ-1` gives it.
    fn named(kind: &str, id: &str, name: &str, archived: bool) -> serde_json::Value {
        let mut item = serde_json::json!({
            "self": format!("{SITE}/rest/api/3/{kind}/{id}"),
            "id": id,
            "name": name,
        });
        if kind == "version" {
            item["archived"] = archived.into();
        }
        item
    }

    /// The test issue with two components, and fix versions of which one is
    /// archived.
    fn issue_with_components() -> JiraIssue {
        let mut issue = issue();
        issue.custom_fields.extend([
            custom(
                "components",
                "Components",
                serde_json::json!([
                    named("component", "20", "Backend", false),
                    named("component", "21", "API", false),
                ]),
            ),
            custom(
                "fixVersions",
                "Fix versions",
                serde_json::json!([
                    named("version", "10", "0.9", true),
                    named("version", "11", "1.0", false),
                ]),
            ),
        ]);
        issue
    }

    /// Mounts an edit screen with the two lists of [`issue_with_components`].
    /// As Jira may, it leaves the archived version out.
    async fn mount_component_editmeta(server: &MockServer, reads: u64) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {
                    "components": {"name": "Components",
                        "schema": {"type": "array", "items": "component", "system": "components"},
                        "allowedValues": [
                            {"id": "20", "name": "Backend"},
                            {"id": "21", "name": "API"},
                            {"id": "22", "name": "Web"}
                        ]},
                    "fixVersions": {"name": "Fix versions",
                        "schema": {"type": "array", "items": "version", "system": "fixVersions"},
                        "allowedValues": [
                            {"id": "11", "name": "1.0"},
                            {"id": "12", "name": "2.0"}
                        ]}
                }
            })))
            .expect(reads)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_document_naming_an_archived_version_the_issue_lacks_is_told_so() {
        // rust-works/jiraiya#760: with and without a held one offered besides.
        for screen_reads in [
            "  Fix versions:\n  - '0.8'\n",
            "  Components:\n  - Web\n  Fix versions:\n  - '0.9'\n  - '0.8'\n",
        ] {
            let server = MockServer::start().await;
            mount_component_editmeta(&server, 1).await;
            Mock::given(method("GET"))
                .and(path("/rest/api/3/issue/PROJ-1"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "1", "key": "PROJ-1", "fields": {"project": {"key": "PROJ"}}
                })))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/rest/api/3/project/PROJ/versions"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"id": "9", "name": "0.8", "released": true, "archived": true},
                    {"id": "10", "name": "0.9", "released": true, "archived": true}
                ])))
                .expect(1)
                .mount(&server)
                .await;

            let err = plan_components(&server, screen_reads).await.unwrap_err();

            let err = format!("{err:#}");
            assert!(
                err.starts_with(
                    "Field 'Fix versions' (fixVersions): the version \"0.8\" (ID 9) is archived"
                ),
                "{err}"
            );
        }
    }

    /// Plans `custom_fields` (YAML, indented) written to
    /// [`issue_with_components`].
    async fn plan_components(server: &MockServer, custom_fields: &str) -> Result<FieldPlan> {
        let doc = document(
            &format!("{UNCHANGED}custom_fields:\n{custom_fields}"),
            "Body\n",
        );
        plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(&doc, server),
            &issue_with_components(),
            &BTreeMap::new(),
            &mut None,
        )
        .await
    }

    #[tokio::test]
    async fn a_read_document_with_components_and_versions_writes_back_unchanged() {
        let server = MockServer::start().await;
        let current = issue_with_components();
        let rendered = crate::atlassian::document::issue_to_jfm_document(&current, SITE)
            .unwrap()
            .render()
            .unwrap();
        assert!(
            rendered.contains("  Components:\n  - Backend\n  - API\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("  Fix versions:\n  - name: '0.9'\n    id: '10'\n  - '1.0'\n"),
            "{rendered}"
        );
        let doc = JiraDocument::parse(&rendered).unwrap();
        let plan = plan_against(&server, &doc, &current).await;
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_older_read_of_components_writes_back_unchanged() {
        // A read before issue #525 wrote the whole objects. Written back, they
        // are not sent, and nothing needs to be read for them.
        let server = MockServer::start().await;
        let current = issue_with_components();
        let mut custom_fields = String::new();
        for field in current.custom_fields.iter().skip(4) {
            let whole = serde_norway::to_string(&field.value).unwrap();
            custom_fields.push_str(&format!("  {}:\n", field.name));
            for line in whole.lines() {
                custom_fields.push_str(&format!("  {line}\n"));
            }
        }
        assert!(custom_fields.contains("self: "), "{custom_fields}");
        let plan = plan_components(&server, &custom_fields).await.unwrap();
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_same_components_written_another_way_are_not_sent() {
        for custom_fields in [
            // Text, IDs and short mappings need no request.
            "  Components: Backend, API\n",
            "  Components: ['20', 21]\n",
            "  Components: [{id: 20}, {name: API}]\n",
        ] {
            let server = MockServer::start().await;
            let plan = plan_components(&server, custom_fields).await.unwrap();
            assert!(plan.fields.is_empty(), "{custom_fields}: {:?}", plan.fields);
            assert!(server.received_requests().await.unwrap().is_empty());
        }
        for custom_fields in [
            // Another order, another case, a component renamed since an older
            // read, and the archived version by its ID: looked up, and found to
            // be what the issue holds.
            "  Components: [API, Backend]\n",
            "  Components: [backend, api]\n",
            "  Components: [{id: '20', name: Server}, API]\n",
            "  Fix versions: ['1.0', '10']\n",
        ] {
            let server = MockServer::start().await;
            mount_component_editmeta(&server, 1).await;
            let plan = plan_components(&server, custom_fields).await.unwrap();
            assert!(plan.fields.is_empty(), "{custom_fields}: {:?}", plan.fields);
            assert!(plan.changes.is_empty(), "{custom_fields}");
        }
    }

    #[tokio::test]
    async fn changed_components_and_versions_are_sent_by_id() {
        let server = MockServer::start().await;
        mount_component_editmeta(&server, 1).await;
        // A component swapped, and a version added beside the archived one.
        let plan = plan_components(
            &server,
            "  Components: [Backend, Web]\n  Fix versions:\n  - name: '0.9'\n    id: '10'\n  \
             - '1.0'\n  - '2.0'\n",
        )
        .await
        .unwrap();
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        assert_eq!(
            plan.fields,
            BTreeMap::from([
                (
                    "components".to_string(),
                    serde_json::json!([{"id": "20"}, {"id": "22"}])
                ),
                (
                    "fixVersions".to_string(),
                    serde_json::json!([{"id": "10"}, {"id": "11"}, {"id": "12"}])
                ),
            ])
        );
        assert_eq!(plan.changes["components"].from, r#"["Backend","API"]"#);
        assert_eq!(plan.changes["components"].to, r#"["Backend","Web"]"#);
    }

    #[tokio::test]
    async fn a_component_list_is_shortened_or_emptied() {
        for (custom_fields, payload) in [
            ("  Components: [API]\n", serde_json::json!([{"id": "21"}])),
            ("  Components: []\n", serde_json::json!([])),
            ("  Components: ''\n", serde_json::json!([])),
            ("  Components:\n", serde_json::json!([])),
        ] {
            let server = MockServer::start().await;
            mount_component_editmeta(&server, 1).await;
            let plan = plan_components(&server, custom_fields).await.unwrap();
            assert_eq!(plan.fields["components"], payload, "{custom_fields}");
        }
    }

    #[tokio::test]
    async fn an_unknown_component_is_refused() {
        let server = MockServer::start().await;
        mount_component_editmeta(&server, 1).await;
        let err = plan_components(&server, "  Components: [Backend, Frontend]\n")
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("\"Frontend\" is not one of its options"),
            "{err:#}"
        );
    }

    #[test]
    fn only_the_same_names_or_ids_name_the_held_components() {
        let held = serde_json::json!([
            named("component", "20", "Backend", false),
            named("component", "21", "API", false),
        ]);
        let yaml = |text: &str| serde_norway::from_str::<serde_norway::Value>(text).unwrap();
        for wanted in [
            "[Backend, API]",
            "[' Backend ', '21']",
            "[{name: Backend, id: '999'}, {id: '21'}]",
        ] {
            assert!(same_value(&yaml(wanted), &held), "{wanted}");
        }
        for wanted in [
            "[Backend]",
            "[API, Backend]",
            "[Backend, Web]",
            "[Backend, true]",
            "[Backend, {}]",
            // The mapping's name decides over its ID.
            "[{name: Web, id: '20'}, API]",
            "{name: Backend}",
            "[]",
            "~",
        ] {
            assert!(!same_value(&yaml(wanted), &held), "{wanted}");
        }
        // Only a list of components or versions is compared this way.
        for other in [
            serde_json::json!([]),
            serde_json::json!(["a"]),
            serde_json::json!({"id": "20"}),
        ] {
            assert_eq!(same_named_list(&yaml("[a]"), &other), None, "{other}");
        }
        // A payload that is not all IDs, or a value that holds none, is sent.
        assert!(sends_held_items(
            &serde_json::json!([{"id": "21"}, {"id": "20"}]),
            &held
        ));
        for payload in [
            serde_json::json!([{"id": "20"}]),
            serde_json::json!([{"id": "20"}, {"value": "21"}]),
            serde_json::json!({"id": "20"}),
        ] {
            assert!(!sends_held_items(&payload, &held), "{payload}");
        }
        assert!(!sends_held_items(
            &serde_json::json!([]),
            &serde_json::json!([])
        ));
    }

    // ── numbers given for text or names (issue #575) ──────────

    /// Mounts the screen of the number-like names as `PROJ-1`'s edit screen.
    async fn mount_number_like_editmeta(server: &MockServer, reads: u64) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": crate::test_support::number_like_names_screen()
            })))
            .expect(reads)
            .mount(server)
            .await;
    }

    /// The read of [`mount_issue_with_number_like_names`] and its document.
    ///
    /// [`mount_issue_with_number_like_names`]: crate::test_support::mount_issue_with_number_like_names
    async fn read_number_like_names(server: &MockServer) -> (JiraIssue, String) {
        crate::test_support::mount_issue_with_number_like_names(server).await;
        let issue = client(&server.uri())
            .get_issue_with_fields("PROJ-1", crate::atlassian::jira_types::FieldSelection::All)
            .await
            .unwrap();
        let rendered = crate::atlassian::document::issue_to_jfm_document(&issue, &server.uri())
            .unwrap()
            .render()
            .unwrap();
        (issue, rendered)
    }

    async fn plan_read(
        server: &MockServer,
        current: &JiraIssue,
        document: &str,
    ) -> Result<FieldPlan> {
        plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &JiraDocument::parse(document).unwrap(),
            current,
            &BTreeMap::new(),
            &mut None,
        )
        .await
    }

    #[tokio::test]
    async fn a_read_quotes_number_like_names_so_it_writes_back_unchanged() {
        let server = MockServer::start().await;
        let (current, rendered) = read_number_like_names(&server).await;
        for quoted in [
            "summary: '2.10'",
            "labels:\n- '2.10'\n- '0x10'\n",
            "  Components:\n  - '1.0'\n  - '1e5'\n",
            "  Fix versions:\n  - '2.10'\n",
            "name: '2.10'",
            "  Flags:\n  - '1.50'\n  - 'True'\n",
            "  Code: '0o17'\n",
            "  Tags:\n  - '.5'\n  - '+5'\n  - 'null'\n",
        ] {
            assert!(rendered.contains(quoted), "{quoted:?} in {rendered}");
        }
        // Every value reads back as the text Jira holds.
        let document = JiraDocument::parse(&rendered).unwrap();
        assert_eq!(document.frontmatter.labels, ["2.10", "0x10"]);
        let fields = &document.frontmatter.custom_fields;
        let json = |name: &str| serde_json::to_value(&fields[name]).unwrap();
        assert_eq!(json("Components"), serde_json::json!(["1.0", "1e5"]));
        assert_eq!(json("Fix versions"), serde_json::json!(["2.10"]));
        assert_eq!(json("Target version")["name"], "2.10");
        assert_eq!(json("Code"), "0o17");
        assert_eq!(json("Tags"), serde_json::json!([".5", "+5", "null"]));

        // Written back, nothing differs: only the single version picker, which
        // reads as a whole object, needs no request either.
        let plan = plan_read(&server, &current, &rendered).await.unwrap();
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        // The issue was read once, by this test.
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_edited_read_sends_the_number_like_names_written() {
        let server = MockServer::start().await;
        let (current, rendered) = read_number_like_names(&server).await;
        mount_number_like_editmeta(&server, 1).await;
        let edited = rendered
            .replace(
                "  Fix versions:\n  - '2.10'\n",
                "  Fix versions:\n  - '2.1'\n",
            )
            .replace("  - '1.0'\n  - '1e5'\n", "  - '1e5'\n  - '100000.0'\n")
            .replace("  Code: '0o17'\n", "  Code: '15'\n");
        let plan = plan_read(&server, &current, &edited).await.unwrap();
        assert_eq!(
            plan.fields,
            BTreeMap::from([
                (
                    "components".to_string(),
                    serde_json::json!([{"id": "31"}, {"id": "32"}])
                ),
                ("customfield_32".to_string(), serde_json::json!("15")),
                ("fixVersions".to_string(), serde_json::json!([{"id": "21"}])),
            ])
        );
    }

    #[tokio::test]
    async fn an_unquoted_decimal_is_refused_even_where_the_issue_holds_what_it_reads_as() {
        // Each issue value is what YAML reads the document's spelling as, so a
        // comparison that took the number's text would find no change, or send
        // that value in place of the one written.
        let held = |name: &str, id: &str| named("version", id, name, false);
        for (current, custom_fields) in [
            (
                serde_json::json!([held("2.1", "21")]),
                "  Fix versions: [2.10]\n",
            ),
            (
                serde_json::json!([held("2.1", "21")]),
                "  Fix versions: [2.1]\n",
            ),
            (
                serde_json::json!([held("2.1", "21")]),
                "  Fix versions: 2.10\n",
            ),
            (
                serde_json::json!([held("2.1", "21")]),
                "  Fix versions: [{name: 2.10, id: '21'}]\n",
            ),
            (
                serde_json::json!([held("2.1", "21")]),
                "  Fix versions: [{name: '2.1', id: 2.10}]\n",
            ),
            (held("2.1", "21"), "  Target version: 2.10\n"),
            (serde_json::json!([{"value": "1.5"}]), "  Flags: [1.50]\n"),
            (serde_json::json!("2.1"), "  Code: 2.10\n"),
            (serde_json::json!(["2.1"]), "  Tags: [2.10]\n"),
        ] {
            let name = custom_fields.trim().split(':').next().unwrap();
            let id = match name {
                "Fix versions" => "fixVersions",
                "Target version" => "customfield_30",
                "Flags" => "customfield_31",
                "Code" => "customfield_32",
                _ => "customfield_33",
            };
            let server = MockServer::start().await;
            mount_number_like_editmeta(&server, 1).await;
            let mut issue = issue();
            issue.custom_fields.push(custom(id, name, current));
            let document = document(
                &format!("{UNCHANGED}custom_fields:\n{custom_fields}"),
                "Body\n",
            );
            let err = plan_document_fields(
                &client(&server.uri()),
                "PROJ-1",
                &on_site(&document, &server),
                &issue,
                &BTreeMap::new(),
                &mut None,
            )
            .await
            .unwrap_err();
            let err = format!("{err:#}");
            assert!(
                err.contains(&format!("for field '{name}' must be written in quotes")),
                "{custom_fields}: {err}"
            );
        }
    }

    #[test]
    fn a_decimal_names_no_held_component_or_version() {
        let held = serde_json::json!([named("version", "21", "2.1", false)]);
        let yaml = |text: &str| serde_norway::from_str::<serde_norway::Value>(text).unwrap();
        for wanted in [
            "['2.1']",
            "'2.1'",
            "[21]",
            "[{id: 21}]",
            "[{name: '2.1', id: '999'}]",
            "[{name: '', id: '21'}]",
        ] {
            assert!(same_value(&yaml(wanted), &held), "{wanted}");
        }
        for wanted in [
            "[2.1]",
            "[2.10]",
            "2.1",
            "[21.0]",
            "[{name: 2.1}]",
            "[{name: 2.10, id: '21'}]",
            "[{name: '2.1', id: 21.0}]",
            "[{name: true, id: '21'}]",
            "[{id: 21.0}]",
            "[{}]",
        ] {
            assert!(!same_value(&yaml(wanted), &held), "{wanted}");
        }
    }

    // ── setting user-valued custom fields (issue #374) ────────

    /// Mounts an edit screen with the user picker `Reviewer` and the
    /// multi-user picker `Approvers` of [`issue_with_users`].
    async fn mount_user_editmeta(server: &MockServer) {
        let customfieldtypes = "com.atlassian.jira.plugin.system.customfieldtypes";
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {
                    "customfield_20": {"name": "Reviewer", "schema": {"type": "user",
                        "custom": format!("{customfieldtypes}:userpicker")}},
                    "customfield_21": {"name": "Approvers", "schema": {"type": "array",
                        "items": "user",
                        "custom": format!("{customfieldtypes}:multiuserpicker")}}
                }
            })))
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_changed_user_field_is_sent_by_account_id() {
        let server = MockServer::start().await;
        mount_user_editmeta(&server).await;
        let doc = document(
            &format!(
                "{UNCHANGED}custom_fields:\n  Reviewer:\n    name: Dan Example\n    \
                 account_id: {DAN_ID}\n  Approvers:\n  - name: Carol Example\n    \
                 account_id: {CAROL_ID}\n"
            ),
            "Body\n",
        );
        let plan = plan_against(&server, &doc, &issue_with_users()).await;
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        assert_eq!(
            plan.fields,
            BTreeMap::from([
                (
                    "customfield_20".to_string(),
                    serde_json::json!({"accountId": DAN_ID})
                ),
                (
                    "customfield_21".to_string(),
                    serde_json::json!([{"accountId": CAROL_ID}])
                ),
            ])
        );
        let reviewer = &plan.changes["customfield_20"];
        // The preview leads with the ID, which is what changes.
        assert!(reviewer.from.contains(CAROL_ID), "{}", reviewer.from);
        assert!(reviewer.to.contains(DAN_ID), "{}", reviewer.to);
    }

    #[tokio::test]
    async fn an_emptied_user_field_is_cleared() {
        let server = MockServer::start().await;
        mount_user_editmeta(&server).await;
        let doc = document(
            &format!("{UNCHANGED}custom_fields:\n  Reviewer: ~\n  Approvers: []\n"),
            "Body\n",
        );
        let plan = plan_against(&server, &doc, &issue_with_users()).await;
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        assert_eq!(
            plan.fields,
            BTreeMap::from([
                ("customfield_20".to_string(), serde_json::Value::Null),
                ("customfield_21".to_string(), serde_json::json!([])),
            ])
        );
    }

    #[tokio::test]
    async fn a_changed_user_named_without_an_account_id_is_skipped_with_a_warning() {
        // A display name is never looked up. A document read before account
        // IDs were given, whose name went stale, keeps writing.
        let server = MockServer::start().await;
        mount_user_editmeta(&server).await;
        let doc = document(
            &format!(
                "{UNCHANGED}custom_fields:\n  Reviewer: Carol New Name\n  Approvers:\n  \
                 - name: Dan Example\n  - name: Someone Else\n"
            ),
            "Body\n",
        );
        let plan = plan_against(&server, &doc, &issue_with_users()).await;
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert_eq!(
            plan.warnings,
            ["Approvers", "Reviewer"].map(user_without_account_id_warning)
        );
    }

    #[tokio::test]
    async fn a_malformed_user_value_in_a_document_is_an_error() {
        let server = MockServer::start().await;
        mount_user_editmeta(&server).await;
        let doc = document(
            &format!("{UNCHANGED}custom_fields:\n  Reviewer: [a, b]\n"),
            "Body\n",
        );
        let err = plan(&server, &doc).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("expected an account ID, or a mapping with `account_id`"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn every_writable_standard_field_is_planned() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/assignable/search"))
            .and(query_param("issueKey", "PROJ-1"))
            .and(query_param("query", "Bob Example"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"accountId": "bob-id", "displayName": "Bob Example", "active": true},
                {"accountId": "old-id", "displayName": "Bob Example", "active": false},
                {"accountId": "bobby", "displayName": "Bob Example Jr", "active": true}
            ])))
            .mount(&server)
            .await;
        mount_editmeta(&server).await;
        crate::test_support::mount_project_priorities(&server, "PROJ", &PRIORITIES).await;
        let doc = document(
            "key: PROJ-1\nsummary: New summary\nissue_type: Bug\nassignee: Bob Example\n\
             priority: High\nlabels:\n- gamma\n",
            "Body\n",
        );
        let plan = plan(&server, &doc).await.unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({
                "summary": "New summary",
                "issuetype": {"name": "Bug"},
                "assignee": {"accountId": "bob-id"},
                "priority": {"name": "High"},
                "labels": ["gamma"]
            })
        );
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        assert_eq!(
            plan.changes["labels"].to_string(),
            r#"labels: ["alpha","beta"] -> ["gamma"]"#
        );
    }

    #[tokio::test]
    async fn priority_and_issue_type_are_sent_as_the_site_spells_them() {
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        crate::test_support::mount_project_priorities(&server, "PROJ", &PRIORITIES).await;
        let doc = document(
            "summary: Old summary\nissue_type: bug\npriority: HIGH\n",
            "Body\n",
        );
        let plan = plan(&server, &doc).await.unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({"issuetype": {"name": "Bug"}, "priority": {"name": "High"}})
        );
        assert_eq!(
            plan.changes["priority"].to_string(),
            r#"priority: "Medium" -> "High""#
        );
        assert_eq!(
            plan.changes["issuetype"].to_string(),
            r#"issue_type: "Task" -> "Bug""#
        );
        let requests = server.received_requests().await.unwrap();
        let mut paths: Vec<_> = requests.iter().map(|r| r.url.path().to_string()).collect();
        paths.sort();
        assert_eq!(
            paths,
            [
                "/rest/api/3/issue/PROJ-1/editmeta",
                "/rest/api/3/priority/search",
                // For the project's ID, and for its issue types.
                "/rest/api/3/project/PROJ",
                "/rest/api/3/project/PROJ"
            ]
        );
    }

    #[tokio::test]
    async fn an_unknown_priority_or_issue_type_is_rejected() {
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        crate::test_support::mount_project_priorities(&server, "PROJ", &PRIORITIES).await;

        let doc = document("summary: Old summary\npriority: Blocker\n", "Body\n");
        let err = plan(&server, &doc).await.unwrap_err().to_string();
        assert_eq!(
            err,
            "`priority: Blocker` is not a priority of project PROJ; use one of: Highest, High, \
             Medium, Low"
        );

        let doc = document("summary: Old summary\nissue_type: Nonexistent\n", "Body\n");
        let err = plan(&server, &doc).await.unwrap_err().to_string();
        assert_eq!(
            err,
            "`issue_type: Nonexistent` is not an issue type PROJ-1 can be changed to; use one \
             of: Task, Bug, Story"
        );
    }

    #[tokio::test]
    async fn an_issue_type_the_edit_screen_lacks_is_reported_not_sent() {
        let server = MockServer::start().await;
        let mut editmeta = editmeta_body();
        editmeta["fields"]
            .as_object_mut()
            .unwrap()
            .remove("issuetype");
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(editmeta))
            .mount(&server)
            .await;
        let doc = document("summary: New summary\nissue_type: Bug\n", "Body\n");
        let plan = plan(&server, &doc).await.unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({"summary": "New summary"})
        );
        assert!(!plan.changes.contains_key("issuetype"));
        assert_eq!(plan.warnings, [read_only_warning("issue_type")]);
    }

    #[tokio::test]
    async fn an_issue_type_without_listed_values_is_sent_unchecked() {
        let server = MockServer::start().await;
        let mut editmeta = editmeta_body();
        editmeta["fields"]["issuetype"] =
            serde_json::json!({"name": "Issue Type", "schema": {"type": "issuetype"}});
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(editmeta))
            .mount(&server)
            .await;
        crate::test_support::mount_project_types(&server, "PROJ").await;
        let doc = document("summary: Old summary\nissue_type: Bug\n", "Body\n");
        let plan = plan(&server, &doc).await.unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({"issuetype": {"name": "Bug"}})
        );
    }

    /// Plans `doc` against `PROJ-1` held as an issue of type `held`, in a
    /// project whose types are those of `HIERARCHY_TYPES`.
    async fn plan_as(server: &MockServer, held: &str, doc: &JiraDocument) -> Result<FieldPlan> {
        crate::test_support::mount_project_types(server, "PROJ").await;
        let mut current = issue();
        current.issue_type = Some(held.to_string());
        plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(doc, server),
            &current,
            &BTreeMap::new(),
            &mut None,
        )
        .await
    }

    #[tokio::test]
    async fn a_type_change_of_an_issue_read_without_a_type_reads_no_project() {
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        let doc = document("summary: Old summary\nissue_type: bug\n", "Body\n");
        let mut current = issue();
        current.issue_type = None;
        let plan = plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(&doc, &server),
            &current,
            &BTreeMap::new(),
            &mut None,
        )
        .await
        .unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({"issuetype": {"name": "Bug"}})
        );
        assert_eq!(request_paths(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn an_edit_between_a_subtask_and_a_standard_issue_is_refused() {
        // Issue #654.
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        for (held, requested, command) in [
            (
                "Sub-task",
                "task",
                "jira move PROJ-1 --project PROJ --type Task`",
            ),
            (
                "Task",
                "Sub-task",
                "jira move PROJ-1 --project PROJ --type Sub-task --parent <KEY>`",
            ),
        ] {
            let doc = document(
                &format!("summary: Old summary\nissue_type: {requested}\n"),
                "Body\n",
            );
            let err = plan_as(&server, held, &doc).await.unwrap_err().to_string();
            assert!(err.contains(command), "{held} to {requested}: {err}");
        }
    }

    #[tokio::test]
    async fn an_unknown_type_for_a_subtask_offers_only_what_an_edit_can_make_it() {
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        let doc = document("summary: Old summary\nissue_type: Nonexistent\n", "Body\n");
        // The screen offers Task, Bug and Story; the project says Task and
        // Story are standard types, and nothing of Bug.
        let err = plan_as(&server, "Sub-task", &doc)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "`issue_type: Nonexistent` is not an issue type PROJ-1 can be changed to; use one \
             of: Bug. It is a sub-task, which an edit cannot make a standard issue: convert it \
             with `jira move` (MCP: `jira_move`)"
        );
    }

    #[tokio::test]
    async fn a_subtask_offered_nothing_it_can_become_is_told_to_move() {
        let server = MockServer::start().await;
        let mut editmeta = editmeta_body();
        editmeta["fields"]["issuetype"]["allowedValues"] =
            serde_json::json!([{"name": "Task"}, {"name": "Story"}]);
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(editmeta))
            .mount(&server)
            .await;
        let doc = document("summary: Old summary\nissue_type: Nonexistent\n", "Body\n");
        let err = plan_as(&server, "Sub-task", &doc)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with(
                "`issue_type: Nonexistent` is not an issue type PROJ-1 can be changed to. It is \
                 a sub-task"
            ),
            "{err}"
        );
    }

    #[tokio::test]
    async fn an_explicit_priority_is_not_checked_against_the_document() {
        // The document's priority is overridden, so nothing is read for it.
        let server = MockServer::start().await;
        let doc = document("summary: Old summary\npriority: Nonexistent\n", "Body\n");
        let explicit = BTreeMap::from([("priority".to_string(), serde_json::json!({"id": "1"}))]);
        let plan = plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(&doc, &server),
            &issue(),
            &explicit,
            &mut None,
        )
        .await
        .unwrap();
        assert_eq!(plan.fields["priority"], serde_json::json!({"id": "1"}));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn labels_with_spaces_or_empty_labels_are_rejected() {
        for labels in ["[a, two words]", "[a, '']"] {
            let input = format!(
                "---\ntype: jira\ninstance: {SITE}\nsummary: S\nlabels: {labels}\n---\n\nBody\n"
            );
            let err = format!("{:#}", JiraDocument::parse(&input).unwrap_err());
            assert!(err.contains("Invalid frontmatter `labels`"), "{err}");
        }
    }

    #[test]
    fn site_spelling_prefers_an_exact_match() {
        let names = ["High".to_string(), "HIGH".to_string()];
        assert_eq!(site_spelling("HIGH", &names).as_deref(), Some("HIGH"));
        assert_eq!(site_spelling("high", &names).as_deref(), Some("High"));
        assert_eq!(site_spelling("Low", &names), None);
    }

    #[tokio::test]
    async fn omitted_fields_are_left_alone() {
        let server = MockServer::start().await;
        let doc = document("summary: Old summary\n", "Body\n");
        let plan = plan(&server, &doc).await.unwrap();
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
    }

    #[test]
    fn a_numeric_summary_is_written_as_written() {
        // Issue #291: also when an emptied list makes the frontmatter be read
        // again from its values.
        for extra in ["", "labels:\n", "custom_fields:\n"] {
            let doc = document(&format!("summary: 0x10\n{extra}"), "Body\n");
            assert_eq!(doc.frontmatter.summary, "0x10", "{extra:?}");
        }
        // A Confluence document is still refused there.
        let err = JiraDocument::parse("---\ntype: confluence\nlabels:\n---\n\nB\n").unwrap_err();
        assert_eq!(
            err.to_string(),
            "Expected a `type: jira` document, got `type: confluence`"
        );
    }

    #[test]
    fn numeric_text_fields_and_labels_are_written_as_written() {
        // Issue #299: also when an emptied list makes the frontmatter be read
        // again from its values.
        for extra in ["", "custom_fields:\n"] {
            let doc = document(
                &format!(
                    "summary: S\nlabels: [2024, 0x10]\nissue_type: 10001\npriority: 1\n\
                     assignee: 2024\nparent: 0x10\n{extra}"
                ),
                "Body\n",
            );
            let fm = &doc.frontmatter;
            assert_eq!(fm.labels, ["2024", "0x10"], "{extra:?}");
            assert_eq!(fm.issue_type.as_deref(), Some("10001"), "{extra:?}");
            assert_eq!(fm.priority.as_deref(), Some("1"), "{extra:?}");
            assert_eq!(fm.assignee.as_deref(), Some("2024"), "{extra:?}");
            assert_eq!(fm.parent.as_deref(), Some("0x10"), "{extra:?}");
        }
        // An emptied `labels:` stays empty beside the other fields.
        let doc = document("summary: S\nlabels:\npriority: 0x10\n", "Body\n");
        assert!(doc.frontmatter.labels.is_empty());
        assert_eq!(doc.frontmatter.priority.as_deref(), Some("0x10"));
    }

    #[tokio::test]
    async fn emptied_fields_clear_labels_and_assignee() {
        let server = MockServer::start().await;
        for labels in ["labels: []\n", "labels:\n"] {
            let doc = document(
                &format!("summary: Old summary\nassignee: ''\n{labels}"),
                "Body\n",
            );
            let plan = plan(&server, &doc).await.unwrap();
            assert_eq!(
                serde_json::to_value(&plan.fields).unwrap(),
                serde_json::json!({"assignee": null, "labels": []})
            );
        }
    }

    #[tokio::test]
    async fn a_changed_account_id_assigns_by_id_without_a_lookup() {
        let server = MockServer::start().await;
        let doc = document(
            &format!(
                "summary: Old summary\nassignee: Alice Example\nassignee_account_id: {BOB_ID}\n"
            ),
            "Body\n",
        );
        let plan = plan(&server, &doc).await.unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({"assignee": {"accountId": BOB_ID}})
        );
        assert_eq!(
            plan.changes["assignee"].to_string(),
            format!(r#"assignee_account_id: "{ALICE_ID}" -> "{BOB_ID}""#)
        );
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_changed_account_id_wins_over_a_changed_name_with_a_warning() {
        let server = MockServer::start().await;
        let doc = document(
            &format!("summary: Old summary\nassignee: Carol\nassignee_account_id: {BOB_ID}\n"),
            "Body\n",
        );
        let plan = plan(&server, &doc).await.unwrap();
        assert_eq!(
            plan.fields["assignee"],
            serde_json::json!({"accountId": BOB_ID})
        );
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
        assert!(
            plan.warnings[0].contains("`assignee` was not looked up"),
            "{:?}",
            plan.warnings
        );
        // The name is not looked up.
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_emptied_account_id_leaves_the_name_to_decide() {
        // As on a create, an empty value is an absent one: the name stays
        // Alice, so nothing changes, and an emptied name unassigns.
        let server = MockServer::start().await;
        for line in ["assignee_account_id: ''\n", "assignee_account_id:\n"] {
            for (name, wanted) in [
                ("Alice Example", serde_json::json!({})),
                ("''", serde_json::json!({"assignee": null})),
            ] {
                let doc = document(
                    &format!("summary: Old summary\nassignee: {name}\n{line}"),
                    "Body\n",
                );
                let plan = plan(&server, &doc).await.unwrap();
                assert_eq!(
                    serde_json::to_value(&plan.fields).unwrap(),
                    wanted,
                    "{name:?} {line:?}"
                );
            }
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_unassigned_issue_is_assigned_by_account_id() {
        let server = MockServer::start().await;
        let mut unassigned = issue();
        unassigned.assignee = None;
        unassigned.assignee_account_id = None;
        let doc = document(
            &format!("summary: Old summary\nassignee_account_id: {BOB_ID}\n"),
            "Body\n",
        );
        let plan = plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(&doc, &server),
            &unassigned,
            &BTreeMap::new(),
            &mut None,
        )
        .await
        .unwrap();
        assert_eq!(
            plan.changes["assignee"].to_string(),
            format!(r#"assignee_account_id: (none) -> "{BOB_ID}""#)
        );
    }

    #[tokio::test]
    async fn an_unchanged_account_id_lets_a_changed_name_be_looked_up() {
        // A person who edits only the name of a read document is still heard.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/assignable/search"))
            .and(query_param("issueKey", "PROJ-1"))
            .and(query_param("query", "Bob Example"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"accountId": BOB_ID, "displayName": "Bob Example", "active": true}
            ])))
            .mount(&server)
            .await;
        let doc = document(
            &format!(
                "summary: Old summary\nassignee: Bob Example\nassignee_account_id: {ALICE_ID}\n"
            ),
            "Body\n",
        );
        let plan = plan(&server, &doc).await.unwrap();
        assert_eq!(
            plan.fields["assignee"],
            serde_json::json!({"accountId": BOB_ID})
        );
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    }

    #[tokio::test]
    async fn an_explicit_assignee_overrides_the_account_id() {
        let server = MockServer::start().await;
        let doc = document(
            &format!("summary: Old summary\nassignee_account_id: {BOB_ID}\n"),
            "Body\n",
        );
        let explicit = BTreeMap::from([(
            "assignee".to_string(),
            serde_json::json!({"accountId": RITA_ID}),
        )]);
        let plan = plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(&doc, &server),
            &issue(),
            &explicit,
            &mut None,
        )
        .await
        .unwrap();
        assert_eq!(
            plan.fields["assignee"],
            serde_json::json!({"accountId": RITA_ID})
        );
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains("`assignee_account_id` was not applied")),
            "{:?}",
            plan.warnings
        );
    }

    #[tokio::test]
    async fn an_account_id_that_is_not_one_is_refused_before_any_request() {
        let server = MockServer::start().await;
        for id in ["Bob Example", "Bob", "bob@example.com"] {
            let doc = document(
                &format!("summary: Old summary\nassignee_account_id: {id}\n"),
                "Body\n",
            );
            let err = plan(&server, &doc).await.unwrap_err().to_string();
            assert!(
                err.contains(&format!(
                    "`assignee_account_id` {id:?} is not an account ID"
                )),
                "{err}"
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn account_ids_of_both_forms_are_accepted() {
        for id in [
            ALICE_ID,
            "5b10ac8d82e05b22cc7d4ef5",
            "qm:0000-1111:2222-3333",
        ] {
            check_account_id("assignee_account_id", id).unwrap();
        }
    }

    #[tokio::test]
    async fn a_changed_reporter_account_id_sets_the_reporter_without_a_lookup() {
        let server = MockServer::start().await;
        mount_reporter_editmeta(&server).await;
        // A read document with only the account ID edited.
        let doc = document(
            &format!(
                "summary: Old summary\nreporter: Rita Example\nreporter_account_id: {BOB_ID}\n"
            ),
            "Body\n",
        );
        let plan = plan(&server, &doc).await.unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({"reporter": {"accountId": BOB_ID}})
        );
        assert_eq!(
            plan.changes["reporter"].to_string(),
            format!(r#"reporter_account_id: "{RITA_ID}" -> "{BOB_ID}""#)
        );
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        // Only the edit screen is read.
        assert_eq!(
            request_paths(&server).await,
            ["/rest/api/3/issue/PROJ-1/editmeta"]
        );
    }

    #[tokio::test]
    async fn a_changed_reporter_account_id_wins_over_a_changed_name_with_a_warning() {
        let server = MockServer::start().await;
        mount_reporter_editmeta(&server).await;
        let doc = document(
            &format!("summary: Old summary\nreporter: Carol\nreporter_account_id: {BOB_ID}\n"),
            "Body\n",
        );
        let plan = plan(&server, &doc).await.unwrap();
        assert_eq!(
            plan.fields["reporter"],
            serde_json::json!({"accountId": BOB_ID})
        );
        assert_eq!(
            plan.warnings,
            [
                "the document's `reporter` was not looked up: its `reporter_account_id` changed \
              too, and the reporter is set to that account ID"
            ]
        );
        assert_eq!(
            request_paths(&server).await,
            ["/rest/api/3/issue/PROJ-1/editmeta"]
        );
    }

    #[tokio::test]
    async fn a_reporter_change_the_edit_screen_lacks_is_refused_before_it_is_sent() {
        // Jira lists the Reporter field only to a user who may change it.
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        let doc = document(
            &format!("summary: New summary\nreporter_account_id: {BOB_ID}\n"),
            "Body\n",
        );
        let err = plan(&server, &doc).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "`reporter_account_id` cannot be applied: the Reporter field is not on PROJ-1's edit \
             screen for you. Changing the reporter needs the Modify Reporter project permission \
             and the field on the screen; ask a Jira administrator for them, or leave \
             `reporter_account_id` as it is"
        );
    }

    #[tokio::test]
    async fn an_edit_screen_already_read_is_not_read_again_for_the_reporter() {
        use crate::atlassian::jira_types::{EditMetaField, EditMetaSchema};
        let server = MockServer::start().await;
        let doc = document(
            &format!("summary: Old summary\nreporter_account_id: {BOB_ID}\n"),
            "Body\n",
        );
        let reporter = EditMetaField {
            name: "Reporter".to_string(),
            schema: EditMetaSchema {
                kind: "user".to_string(),
                ..EditMetaSchema::default()
            },
            allowed_values: Vec::new(),
            allowed_options: Vec::new(),
            cascading_options: Vec::new(),
            required: false,
            has_default: false,
        };
        let mut editmeta = Some(EditMeta {
            fields: BTreeMap::from([("reporter".to_string(), reporter)]),
        });
        let plan = plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(&doc, &server),
            &issue(),
            &BTreeMap::new(),
            &mut editmeta,
        )
        .await
        .unwrap();
        assert_eq!(
            plan.fields["reporter"],
            serde_json::json!({"accountId": BOB_ID})
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_issue_without_a_reporter_gets_one_by_account_id() {
        let server = MockServer::start().await;
        mount_reporter_editmeta(&server).await;
        let mut no_reporter = issue();
        no_reporter.reporter = None;
        no_reporter.reporter_account_id = None;
        let doc = document(
            &format!("summary: Old summary\nreporter_account_id: {BOB_ID}\n"),
            "Body\n",
        );
        let plan = plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(&doc, &server),
            &no_reporter,
            &BTreeMap::new(),
            &mut None,
        )
        .await
        .unwrap();
        assert_eq!(
            plan.changes["reporter"].to_string(),
            format!(r#"reporter_account_id: (none) -> "{BOB_ID}""#)
        );
    }

    #[tokio::test]
    async fn a_changed_reporter_name_alone_is_reported_and_not_sent() {
        let server = MockServer::start().await;
        for id in [format!("reporter_account_id: {RITA_ID}\n"), String::new()] {
            let doc = document(
                &format!("summary: Old summary\nreporter: Bob Example\n{id}"),
                "Body\n",
            );
            let plan = plan(&server, &doc).await.unwrap();
            assert!(plan.fields.is_empty(), "{:?}", plan.fields);
            assert_eq!(
                plan.warnings,
                [
                    "`reporter` is not looked up by name, so the reporter stays \"Rita Example\"; \
                  give the new reporter's account ID in `reporter_account_id` (find it with \
                  `jira user search`, MCP: `jira_user_search`)"
                ]
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_unchanged_reporter_or_emptied_reporter_id_is_not_a_change() {
        let server = MockServer::start().await;
        for lines in [
            format!("reporter: Rita Example\nreporter_account_id: {RITA_ID}\n"),
            "reporter_account_id: ''\n".to_string(),
            "reporter: Rita Example\nreporter_account_id:\n".to_string(),
            format!("reporter_account_id: '  {RITA_ID}  '\n"),
        ] {
            let doc = document(&format!("summary: Old summary\n{lines}"), "Body\n");
            let plan = plan(&server, &doc).await.unwrap();
            assert!(plan.fields.is_empty(), "{lines:?}: {:?}", plan.fields);
            assert!(plan.warnings.is_empty(), "{lines:?}: {:?}", plan.warnings);
        }
    }

    #[tokio::test]
    async fn an_explicit_reporter_overrides_the_document() {
        let server = MockServer::start().await;
        let explicit = BTreeMap::from([(
            "reporter".to_string(),
            serde_json::json!({"accountId": ALICE_ID}),
        )]);
        for (lines, overridden) in [
            (
                format!("reporter: Carol\nreporter_account_id: {BOB_ID}\n"),
                "reporter_account_id",
            ),
            ("reporter: Carol\n".to_string(), "reporter"),
        ] {
            let doc = document(&format!("summary: Old summary\n{lines}"), "Body\n");
            let plan = plan_document_fields(
                &client(&server.uri()),
                "PROJ-1",
                &on_site(&doc, &server),
                &issue(),
                &explicit,
                &mut None,
            )
            .await
            .unwrap();
            assert_eq!(
                plan.fields["reporter"],
                serde_json::json!({"accountId": ALICE_ID})
            );
            assert_eq!(
                plan.warnings,
                [format!(
                    "the document's `{overridden}` was not applied: an explicitly supplied value \
                     overrides it"
                )]
            );
        }
    }

    #[tokio::test]
    async fn a_reporter_account_id_that_is_not_one_is_refused_before_any_request() {
        let server = MockServer::start().await;
        for id in ["Bob Example", "Bob", "bob@example.com"] {
            let doc = document(
                &format!("summary: Old summary\nreporter_account_id: {id}\n"),
                "Body\n",
            );
            let err = plan(&server, &doc).await.unwrap_err().to_string();
            assert_eq!(
                err,
                format!(
                    "`reporter_account_id` {id:?} is not an account ID: {ACCOUNT_ID_FORMS}. \
                     Find the account ID with `jira user search` (MCP: `jira_user_search`)"
                )
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn unwritable_standard_changes_are_reported() {
        let server = MockServer::start().await;
        let doc = document(
            "summary: ''\nstatus: Done\nproject: OTHER\npriority: ''\nissue_type:\n",
            "Body\n",
        );
        let plan = plan(&server, &doc).await.unwrap();
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        let warnings = plan.warnings.join("\n");
        for name in ["summary", "status", "project", "priority", "issue_type"] {
            assert!(warnings.contains(&format!("`{name}`")), "{warnings}");
        }
    }

    #[tokio::test]
    async fn an_assignee_that_matches_no_single_user_is_rejected() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/assignable/search"))
            .and(query_param("issueKey", "PROJ-1"))
            .and(query_param("query", "Nobody"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(10)
            .mount(&server)
            .await;
        mount_site_users(&server, "Nobody", serde_json::json!([])).await;
        let doc = document("summary: Old summary\nassignee: Nobody\n", "Body\n");
        let err = plan(&server, &doc).await.unwrap_err().to_string();
        assert!(
            err.contains("matches 0 active users who can be assigned PROJ-1"),
            "{err}"
        );
        assert!(
            err.contains("`jira user assignable --issue PROJ-1`"),
            "{err}"
        );
        assert!(err.contains("`jira_user_assignable`"), "{err}");
        assert!(err.contains("lists them. Give"), "{err}");
    }

    #[tokio::test]
    async fn an_email_jira_does_not_show_is_refused_pointing_to_the_account_id() {
        // Jira finds the user by the address but shows none. It answers the
        // address cut short the same way, so the lone hit confirms nothing.
        for email in ["alice@example.com", "alice@example.co"] {
            let server = MockServer::start().await;
            let hidden = serde_json::json!([
                {"accountId": ALICE_ID, "displayName": "Alice Example", "active": true}
            ]);
            Mock::given(method("GET"))
                .and(path("/rest/api/3/user/assignable/search"))
                .and(query_param("issueKey", "PROJ-1"))
                .and(query_param("query", email))
                .respond_with(ResponseTemplate::new(200).set_body_json(hidden.clone()))
                .mount(&server)
                .await;
            mount_site_users(&server, email, hidden).await;
            let doc = document(
                &format!("summary: Old summary\nassignee: {email}\n"),
                "Body\n",
            );
            let err = plan(&server, &doc).await.unwrap_err().to_string();
            assert_eq!(
                err,
                format!(
                    "assignee `{email}` matches 0 active users who can be assigned PROJ-1, so \
                     it cannot be applied; `jira user assignable --issue PROJ-1` \
                     (`jira_user_assignable`) lists them. Give their account ID instead, in \
                     `assignee_account_id:` or as `jira write --assignee` (the `assignee` \
                     parameter of `jira_write`; `jira user search`, MCP `jira_user_search`, \
                     finds it): {MATCH_RULE}"
                )
            );
        }
    }

    /// Mounts the site-wide user search for `query`, expected once.
    async fn mount_site_users(server: &MockServer, query: &str, users: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/search"))
            .and(query_param("query", query))
            .respond_with(ResponseTemplate::new(200).set_body_json(users))
            .expect(1)
            .mount(server)
            .await;
    }

    /// Mounts the assignable search of `PROJ-1` by name, which lists no app
    /// account: every page up to the thousandth user is read.
    async fn mount_no_assignable_match(server: &MockServer, query: &str) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/assignable/search"))
            .and(query_param("issueKey", "PROJ-1"))
            .and(query_param("query", query))
            .and(wiremock::matchers::query_param_is_missing("accountId"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"accountId": "human", "displayName": "Deploy Bot Fan", "active": true}
            ])))
            .expect(10)
            .mount(server)
            .await;
    }

    /// Mounts the account-ID check of `account_id` on `PROJ-1`, answering
    /// `users`, expected `times` times.
    async fn mount_account_check(
        server: &MockServer,
        account_id: &str,
        users: serde_json::Value,
        times: u64,
    ) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/assignable/search"))
            .and(query_param("issueKey", "PROJ-1"))
            .and(query_param("accountId", account_id))
            .and(wiremock::matchers::query_param_is_missing("query"))
            .and(query_param("startAt", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(users))
            .expect(times)
            .mount(server)
            .await;
    }

    /// The site's users named like the app account `Deploy Bot`: the app
    /// itself, a deactivated namesake and a longer name.
    fn deploy_bot_site_users() -> serde_json::Value {
        serde_json::json!([
            {"accountId": "app-id", "displayName": "Deploy Bot", "active": true,
             "accountType": "app"},
            {"accountId": "old-app", "displayName": "Deploy Bot", "active": false,
             "accountType": "app"},
            {"accountId": "human", "displayName": "Deploy Bot Fan", "active": true,
             "accountType": "atlassian"}
        ])
    }

    #[tokio::test]
    async fn an_assignable_app_account_is_found_by_name() {
        // Issue #346: the assignable search lists no app account by name, so
        // the site-wide search finds it and an account-ID check confirms it.
        let server = MockServer::start().await;
        mount_no_assignable_match(&server, "deploy bot").await;
        mount_site_users(&server, "deploy bot", deploy_bot_site_users()).await;
        mount_account_check(
            &server,
            "app-id",
            serde_json::json!([
                {"accountId": "app-id", "displayName": "Deploy Bot", "active": true,
                 "accountType": "app"}
            ]),
            1,
        )
        .await;
        let doc = document("summary: Old summary\nassignee: deploy bot\n", "Body\n");
        let plan = plan(&server, &doc).await.unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({"assignee": {"accountId": "app-id"}})
        );
    }

    #[tokio::test]
    async fn an_app_account_that_cannot_be_assigned_is_refused() {
        let server = MockServer::start().await;
        mount_no_assignable_match(&server, "Deploy Bot").await;
        mount_site_users(&server, "Deploy Bot", deploy_bot_site_users()).await;
        mount_account_check(&server, "app-id", serde_json::json!([]), 1).await;
        let doc = document("summary: Old summary\nassignee: Deploy Bot\n", "Body\n");
        let err = plan(&server, &doc).await.unwrap_err().to_string();
        assert!(
            err.contains("matches 0 active users who can be assigned PROJ-1"),
            "{err}"
        );
        assert!(
            err.contains("1 active account of that name on the site cannot be assigned PROJ-1"),
            "{err}"
        );
        assert!(err.contains("`jira write --assignee`"), "{err}");
    }

    #[tokio::test]
    async fn an_account_check_answering_for_someone_else_is_not_taken() {
        let server = MockServer::start().await;
        mount_no_assignable_match(&server, "Deploy Bot").await;
        mount_site_users(&server, "Deploy Bot", deploy_bot_site_users()).await;
        mount_account_check(
            &server,
            "app-id",
            serde_json::json!([{"accountId": "other", "displayName": "Other", "active": true}]),
            1,
        )
        .await;
        let doc = document("summary: Old summary\nassignee: Deploy Bot\n", "Body\n");
        let err = plan(&server, &doc).await.unwrap_err().to_string();
        assert!(err.contains("matches 0 active users"), "{err}");
    }

    /// The site's two active accounts named `Deploy Bot`.
    fn two_deploy_bots() -> serde_json::Value {
        serde_json::json!([
            {"accountId": "app-1", "displayName": "Deploy Bot", "active": true},
            {"accountId": "human-1", "displayName": "deploy bot", "active": true}
        ])
    }

    #[tokio::test]
    async fn a_name_shared_on_the_site_resolves_to_the_one_that_can_be_assigned() {
        let server = MockServer::start().await;
        mount_no_assignable_match(&server, "Deploy Bot").await;
        mount_site_users(&server, "Deploy Bot", two_deploy_bots()).await;
        mount_account_check(
            &server,
            "app-1",
            serde_json::json!([{"accountId": "app-1", "displayName": "Deploy Bot", "active": true}]),
            1,
        )
        .await;
        mount_account_check(&server, "human-1", serde_json::json!([]), 1).await;
        let doc = document("summary: Old summary\nassignee: Deploy Bot\n", "Body\n");
        let plan = plan(&server, &doc).await.unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({"assignee": {"accountId": "app-1"}})
        );
    }

    #[tokio::test]
    async fn a_name_two_site_accounts_can_be_assigned_by_is_ambiguous() {
        let server = MockServer::start().await;
        mount_no_assignable_match(&server, "Deploy Bot").await;
        mount_site_users(&server, "Deploy Bot", two_deploy_bots()).await;
        for id in ["app-1", "human-1"] {
            mount_account_check(
                &server,
                id,
                serde_json::json!([{"accountId": id, "displayName": "Deploy Bot", "active": true}]),
                1,
            )
            .await;
        }
        let doc = document("summary: Old summary\nassignee: Deploy Bot\n", "Body\n");
        let err = plan(&server, &doc).await.unwrap_err().to_string();
        assert!(
            err.contains(
                "matches 2 active users who can be assigned PROJ-1, so it cannot be applied. \
                 The matches: Deploy Bot (account ID app-1); deploy bot (account ID human-1). \
                 Give"
            ),
            "{err}"
        );
        assert!(!err.contains("either"), "{err}");
        assert!(!err.contains("lists them"), "{err}");
    }

    #[tokio::test]
    async fn site_accounts_that_cannot_be_assigned_are_counted() {
        let server = MockServer::start().await;
        mount_no_assignable_match(&server, "Deploy Bot").await;
        mount_site_users(&server, "Deploy Bot", two_deploy_bots()).await;
        mount_account_check(&server, "app-1", serde_json::json!([]), 1).await;
        mount_account_check(&server, "human-1", serde_json::json!([]), 1).await;
        let doc = document("summary: Old summary\nassignee: Deploy Bot\n", "Body\n");
        let err = plan(&server, &doc).await.unwrap_err().to_string();
        assert!(
            err.contains(
                "lists them. 2 active accounts of that name on the site cannot be assigned \
                 PROJ-1 either. Give"
            ),
            "{err}"
        );
    }

    #[tokio::test]
    async fn an_ambiguous_assignable_name_is_not_looked_up_on_the_site() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/assignable/search"))
            .and(query_param("issueKey", "PROJ-1"))
            .and(query_param("query", "Sam"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"accountId": "sam-1", "displayName": "Sam", "active": true},
                {"accountId": "sam-2", "displayName": "Sam", "active": true}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(0)
            .mount(&server)
            .await;
        let doc = document("summary: Old summary\nassignee: Sam\n", "Body\n");
        let err = plan(&server, &doc).await.unwrap_err().to_string();
        assert!(
            err.contains("matches 2 active users who can be assigned PROJ-1"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_failed_site_search_names_the_assignee_lookup() {
        let server = MockServer::start().await;
        mount_no_assignable_match(&server, "Deploy Bot").await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/search"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let doc = document("summary: Old summary\nassignee: Deploy Bot\n", "Body\n");
        let err = plan(&server, &doc).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("Failed to look up assignee `Deploy Bot`"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn a_document_for_another_issue_is_rejected() {
        let server = MockServer::start().await;
        let doc = document("key: PROJ-2\nsummary: Old summary\n", "Body\n");
        let err = plan(&server, &doc).await.unwrap_err();
        assert!(err.to_string().contains("is for issue PROJ-2"), "{err}");
    }

    #[tokio::test]
    async fn a_document_from_another_site_is_rejected() {
        let server = MockServer::start().await;
        let mut doc = document("key: PROJ-1\nsummary: New summary\n", "Body\n");
        doc.frontmatter.instance = "https://other.atlassian.net".to_string();

        let err = plan(&server, &doc).await.unwrap_err().to_string();

        assert!(
            err.contains("PROJ-1 on https://other.atlassian.net"),
            "{err}"
        );
        assert!(err.contains("`instance:`"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn another_site_is_only_mentioned_when_the_document_names_no_issue() {
        let server = MockServer::start().await;
        let mut doc = document("summary: New summary\n", "Body\n");
        doc.frontmatter.instance = "https://other.atlassian.net".to_string();

        let plan = plan(&server, &doc).await.unwrap();

        assert!(plan.fields.contains_key("summary"));
        assert!(
            plan.warnings[0].contains("https://other.atlassian.net"),
            "{:?}",
            plan.warnings
        );
    }

    #[test]
    fn the_same_site_spelled_differently_is_accepted() {
        let mut doc = document("key: PROJ-1\nsummary: S\n", "");
        for instance in [
            "HTTPS://Example.atlassian.net/",
            "example.atlassian.net",
            "",
        ] {
            doc.frontmatter.instance = instance.to_string();
            doc.check_target("PROJ-1", "PROJ-1", SITE).unwrap();
        }
    }

    #[test]
    fn a_moved_issue_accepts_either_key() {
        let doc = document("key: NEW-9\nsummary: S\n", "");
        doc.check_target("OLD-1", "NEW-9", SITE).unwrap();
        doc.check_target("new-9", "NEW-9", SITE).unwrap();
        assert!(doc.check_target("OLD-1", "OTHER-2", SITE).is_err());
    }

    #[test]
    fn unknown_frontmatter_keys_are_rejected() {
        let err = JiraDocument::parse(
            "---\ntype: jira\ninstance: x\nsummary: S\nlables:\n- a\nduedate: 2026-01-01\n---\n",
        )
        .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("lables, duedate"), "{message}");
        assert!(message.contains("custom_fields"), "{message}");
    }

    #[test]
    fn a_confluence_document_is_rejected() {
        let err = JiraDocument::parse(
            "---\ntype: confluence\ninstance: x\ntitle: T\nspace_key: ENG\n---\n",
        )
        .unwrap_err();
        assert!(err.to_string().contains("type: jira"), "{err}");
    }

    #[test]
    fn parse_errors_survive() {
        assert!(JiraDocument::parse("no frontmatter").is_err());
        assert!(JiraDocument::parse("---\n: [\n---\n").is_err());
    }

    #[tokio::test]
    async fn changed_custom_values_and_sections_are_resolved() {
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        let doc = document(
            "summary: Old summary\ncustom_fields:\n  Points: 13\n  Severity: High\n",
            "Body\n\n---\n<!-- field: Notes (customfield_3) -->\n\nNew notes\n",
        );
        let plan = plan(&server, &doc).await.unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({
                "customfield_1": 13,
                "customfield_2": {"value": "High"},
                "customfield_3": adf("New notes")
            })
        );
        assert_eq!(
            plan.changes["customfield_2"].to_string(),
            r#"Severity: "Low" -> "High""#
        );
    }

    #[tokio::test]
    async fn an_issue_type_change_reuses_the_edit_screen_read_for_custom_fields() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(editmeta_body()))
            .expect(1)
            .mount(&server)
            .await;
        crate::test_support::mount_project_types(&server, "PROJ").await;
        let doc = document(
            "summary: Old summary\nissue_type: story\ncustom_fields:\n  Points: 13\n",
            "Body\n",
        );
        let plan = plan(&server, &doc).await.unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({"customfield_1": 13, "issuetype": {"name": "Story"}})
        );
    }

    #[tokio::test]
    async fn null_clears_an_editable_custom_field() {
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        let doc = document(
            "summary: Old summary\ncustom_fields:\n  Severity:\n",
            "Body\n",
        );
        let plan = plan(&server, &doc).await.unwrap();
        assert_eq!(plan.fields["customfield_2"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn a_changed_read_only_field_is_reported_not_sent() {
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        let doc = document(
            "summary: Old summary\ncustom_fields:\n  Created: '2030-01-01'\n",
            "Body\n",
        );
        let plan = plan(&server, &doc).await.unwrap();
        assert!(plan.fields.is_empty());
        assert!(plan.warnings[0].contains("`Created` is not editable"));
    }

    #[tokio::test]
    async fn changed_fields_a_document_cannot_express_are_skipped_with_a_warning() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {
                    "comment": {"name": "Comment", "schema": {"type": "comments-page"}},
                    "reporter": {"name": "Reporter", "schema": {"type": "user"}},
                    "attachment": {"name": "Attachment",
                        "schema": {"type": "array", "items": "attachment"}}
                }
            })))
            .mount(&server)
            .await;
        // A comment added since the document was read, and fields set to
        // something the document format cannot express.
        let mut current = issue();
        current.custom_fields = vec![custom(
            "comment",
            "Comment",
            serde_json::json!({"total": 1, "comments": [{"id": "1"}]}),
        )];
        let doc = document(
            "summary: Old summary\ncustom_fields:\n  Comment:\n    total: 0\n    comments: []\n  Reporter: Someone\n  Attachment:\n",
            "Body\n",
        );
        let plan = plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(&doc, &server),
            &current,
            &BTreeMap::new(),
            &mut None,
        )
        .await
        .unwrap();
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert_eq!(plan.warnings.len(), 3, "{:?}", plan.warnings);
        assert!(plan.warnings.iter().all(|w| w.contains("was skipped")));
    }

    #[tokio::test]
    async fn a_custom_field_sharing_a_standard_name_writes_back_unchanged() {
        let server = MockServer::start().await;
        let mut current = issue();
        current.custom_fields = vec![custom(
            "customfield_9",
            "Priority",
            serde_json::json!("custom"),
        )];
        let doc = document(
            "summary: Old summary\ncustom_fields:\n  Priority: custom\n",
            "Body\n",
        );
        let plan = plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(&doc, &server),
            &current,
            &BTreeMap::new(),
            &mut None,
        )
        .await
        .unwrap();
        assert!(plan.fields.is_empty() && plan.warnings.is_empty());
    }

    #[tokio::test]
    async fn an_unknown_custom_field_is_rejected() {
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        let doc = document(
            "summary: Old summary\ncustom_fields:\n  Nonsense: 1\n",
            "Body\n",
        );
        let err = plan(&server, &doc).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("Unknown custom field 'Nonsense'. Fields on the edit screen:"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn conflicting_entries_for_one_field_are_rejected() {
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        let doc = document(
            "summary: Old summary\npriority: High\ncustom_fields:\n  priority: Low\n",
            "Body\n",
        );
        let err = plan(&server, &doc).await.unwrap_err();
        assert!(err.to_string().contains("keep one"), "{err}");
    }

    #[tokio::test]
    async fn explicit_values_override_the_document_and_say_so() {
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        let doc = document(
            "summary: Old summary\nassignee: Nobody\nlabels:\n- doc\ncustom_fields:\n  Points: 1\n",
            "Body\n",
        );
        let explicit = BTreeMap::from([
            (
                "assignee".to_string(),
                serde_json::json!({"accountId": "a"}),
            ),
            ("labels".to_string(), serde_json::json!(["flag"])),
            ("customfield_1".to_string(), serde_json::json!(2)),
        ]);
        let plan = plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(&doc, &server),
            &issue(),
            &explicit,
            &mut None,
        )
        .await
        .unwrap();
        assert_eq!(plan.fields, explicit);
        assert_eq!(plan.warnings.len(), 3, "{:?}", plan.warnings);
    }

    // ── the parent (issues #182 and #142) ─────────────────────────────

    /// Plans `doc` against an issue whose parent is `PROJ-37`.
    async fn plan_under_parent(
        server: &MockServer,
        doc: &JiraDocument,
        explicit: &BTreeMap<String, serde_json::Value>,
    ) -> Result<FieldPlan> {
        let mut current = issue();
        current.parent = Some("PROJ-37".to_string());
        plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(doc, server),
            &current,
            explicit,
            &mut None,
        )
        .await
    }

    /// Mounts an edit screen that has the parent field.
    async fn mount_parent_editmeta(server: &MockServer) {
        let mut editmeta = editmeta_body();
        editmeta["fields"]["parent"] = serde_json::json!({
            "name": "Parent",
            "schema": {"type": "issuelink", "system": "parent"}
        });
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(editmeta))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_changed_parent_is_sent_as_its_key() {
        let server = MockServer::start().await;
        mount_parent_editmeta(&server).await;
        let doc = document("summary: Old summary\nparent: PROJ-38\n", "Body\n");
        let moved = plan_under_parent(&server, &doc, &BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&moved.fields).unwrap(),
            serde_json::json!({"parent": {"key": "PROJ-38"}})
        );
        assert_eq!(
            moved.changes["parent"].to_string(),
            r#"parent: "PROJ-37" -> "PROJ-38""#
        );
        assert!(moved.warnings.is_empty(), "{:?}", moved.warnings);
        // Only the edit screen is read, to check that the parent is on it.
        let requests = server.received_requests().await.unwrap();
        let paths: Vec<_> = requests.iter().map(|r| r.url.path()).collect();
        assert_eq!(paths, ["/rest/api/3/issue/PROJ-1/editmeta"]);

        // An issue without a parent gets one.
        let orphan = plan(&server, &doc).await.unwrap();
        assert_eq!(
            orphan.changes["parent"].to_string(),
            r#"parent: (none) -> "PROJ-38""#
        );
    }

    #[tokio::test]
    async fn a_parent_url_is_refused_before_the_edit_screen_is_read() {
        // Issue #654.
        let server = MockServer::start().await;
        let doc = document(
            "summary: Old summary\nparent: https://example.atlassian.net/browse/PROJ-38\n",
            "Body\n",
        );
        let err = plan_under_parent(&server, &doc, &BTreeMap::new())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("`parent` takes an issue key, not a URL"),
            "{err}"
        );
        assert!(request_paths(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_parent_the_edit_screen_lacks_is_reported_not_sent() {
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        let doc = document("summary: New summary\nparent: PROJ-38\n", "Body\n");
        let plan = plan_under_parent(&server, &doc, &BTreeMap::new())
            .await
            .unwrap();
        // The rest of the document is still written.
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({"summary": "New summary"})
        );
        assert_eq!(plan.warnings, [read_only_warning("parent")]);
    }

    #[tokio::test]
    async fn an_unchanged_or_removed_parent_is_left_alone() {
        let server = MockServer::start().await;
        for frontmatter in [
            "summary: Old summary\nparent: PROJ-37\n",
            "summary: Old summary\nparent: proj-37\n",
            "summary: Old summary\n",
        ] {
            let doc = document(frontmatter, "Body\n");
            let plan = plan_under_parent(&server, &doc, &BTreeMap::new())
                .await
                .unwrap();
            assert!(plan.fields.is_empty(), "{frontmatter}: {:?}", plan.fields);
            assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        }
    }

    #[tokio::test]
    async fn an_emptied_parent_removes_it() {
        // Issue #215: an emptied `parent:` used to be reported and kept.
        let server = MockServer::start().await;
        mount_parent_editmeta(&server).await;
        for parent in ["parent: ''\n", "parent:\n", "parent: ' '\n"] {
            let doc = document(&format!("summary: Old summary\n{parent}"), "Body\n");
            let plan = plan_under_parent(&server, &doc, &BTreeMap::new())
                .await
                .unwrap();
            assert_eq!(
                serde_json::to_value(&plan.fields).unwrap(),
                serde_json::json!({"parent": null}),
                "{parent}"
            );
            assert_eq!(
                plan.changes["parent"].to_string(),
                r#"parent: "PROJ-37" -> (none)"#
            );
            assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        }

        // An issue without a parent has nothing to remove, and nothing is read.
        let quiet = MockServer::start().await;
        let doc = document("summary: Old summary\nparent: ''\n", "Body\n");
        let plan = plan(&quiet, &doc).await.unwrap();
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        assert!(quiet.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_required_parent_is_reported_not_removed() {
        // A sub-task's edit screen marks the parent required, and Jira refuses
        // to remove it.
        let server = MockServer::start().await;
        let mut editmeta = editmeta_body();
        editmeta["fields"]["parent"] = serde_json::json!({
            "name": "Parent",
            "required": true,
            "schema": {"type": "issuelink", "system": "parent"}
        });
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(editmeta))
            .mount(&server)
            .await;
        let doc = document("summary: New summary\nparent: ''\n", "Body\n");
        let plan = plan_under_parent(&server, &doc, &BTreeMap::new())
            .await
            .unwrap();
        // The rest of the document is still written.
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({"summary": "New summary"})
        );
        assert_eq!(
            plan.warnings,
            [
                r#"`parent` is required on PROJ-1's edit screen (as a sub-task's is) and cannot be removed; kept "PROJ-37""#
            ]
        );

        // A required parent can still be changed.
        let doc = document("summary: Old summary\nparent: PROJ-38\n", "Body\n");
        let moved = plan_under_parent(&server, &doc, &BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&moved.fields).unwrap(),
            serde_json::json!({"parent": {"key": "PROJ-38"}})
        );
    }

    #[tokio::test]
    async fn an_emptied_parent_the_edit_screen_lacks_is_reported_not_sent() {
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        let doc = document("summary: Old summary\nparent:\n", "Body\n");
        let plan = plan_under_parent(&server, &doc, &BTreeMap::new())
            .await
            .unwrap();
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert_eq!(plan.warnings, [read_only_warning("parent")]);
    }

    #[tokio::test]
    async fn an_explicit_parent_overrides_the_document() {
        let server = MockServer::start().await;
        let doc = document("summary: Old summary\nparent: PROJ-38\n", "Body\n");
        let explicit =
            BTreeMap::from([("parent".to_string(), serde_json::json!({"key": "PROJ-39"}))]);
        let plan = plan_under_parent(&server, &doc, &explicit).await.unwrap();
        assert_eq!(plan.fields, explicit);
        assert_eq!(
            plan.changes["parent"].to_string(),
            r#"parent: "PROJ-37" -> {"key":"PROJ-39"}"#
        );
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
    }

    #[tokio::test]
    async fn a_parent_and_a_parent_custom_field_cannot_both_change_it() {
        let server = MockServer::start().await;
        mount_parent_editmeta(&server).await;
        let doc = document(
            "summary: Old summary\nparent: PROJ-38\ncustom_fields:\n  Parent: PROJ-39\n",
            "Body\n",
        );
        let err = plan_under_parent(&server, &doc, &BTreeMap::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("keep one"), "{err}");
    }

    /// The `custom_fields:` entry an older `jira read --fields Parent` wrote.
    fn old_parent_entry(key: &str) -> String {
        format!(
            "summary: Old summary\ncustom_fields:\n  Parent:\n    fields:\n      summary: Old epic\n\
             \x20   id: '10043'\n    key: {key}\n\
             \x20   self: https://example.atlassian.net/rest/api/3/issue/10043\n"
        )
    }

    #[tokio::test]
    async fn an_edited_key_in_an_old_parent_entry_is_sent_and_shown_as_the_key() {
        // Issue #142: the whole object used to be sent, and Jira took its
        // stale `id`.
        let server = MockServer::start().await;
        mount_parent_editmeta(&server).await;
        let doc = document(&old_parent_entry("PROJ-38"), "Body\n");
        let plan = plan_under_parent(&server, &doc, &BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({"parent": {"key": "PROJ-38"}})
        );
        assert_eq!(
            plan.changes["parent"].to_string(),
            r#"Parent: "PROJ-37" -> "PROJ-38""#
        );
    }

    #[tokio::test]
    async fn an_old_parent_entry_under_a_localized_name_is_compared_with_the_parent() {
        let server = MockServer::start().await;
        let doc = document(
            "summary: Old summary\ncustom_fields:\n  Übergeordnet: PROJ-37\n",
            "Body\n",
        );
        let mut current = issue();
        current.parent = Some("PROJ-37".to_string());
        current.custom_fields.push(custom(
            "parent",
            "Übergeordnet",
            serde_json::json!({"id": "10043", "key": "PROJ-37", "fields": {}}),
        ));
        let plan = plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(&doc, &server),
            &current,
            &BTreeMap::new(),
            &mut None,
        )
        .await
        .unwrap();
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn a_mapping_json_cannot_hold_is_compared_as_it_is() {
        let wanted: serde_norway::Value = serde_norway::from_str("? [a]\n: b\n").unwrap();
        assert_eq!(as_read(&wanted), wanted);
        assert!(!same_value(&wanted, &serde_json::json!("b")));
    }

    #[tokio::test]
    async fn a_parent_is_checked_against_an_edit_screen_already_read() {
        let server = MockServer::start().await;
        mount_parent_editmeta(&server).await;
        let editmeta = client(&server.uri()).get_editmeta("PROJ-1").await.unwrap();
        let doc = document("summary: Old summary\nparent: PROJ-38\n", "Body\n");
        let mut current = issue();
        current.parent = Some("PROJ-37".to_string());
        let plan = plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(&doc, &server),
            &current,
            &BTreeMap::new(),
            &mut Some(editmeta),
        )
        .await
        .unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({"parent": {"key": "PROJ-38"}})
        );
        // The edit screen was read once, above, and not again.
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_unedited_old_parent_entry_changes_nothing() {
        let server = MockServer::start().await;
        let doc = document(&old_parent_entry("PROJ-37"), "Body\n");
        let plan = plan_under_parent(&server, &doc, &BTreeMap::new())
            .await
            .unwrap();
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn long_values_are_truncated_in_previews() {
        let preview = preview_str(&"x".repeat(500));
        assert!(preview.ends_with("..."));
        assert!(preview.len() < 100);
    }

    // ── the description (issue #486) ──────────────────────────────────

    fn body(markdown: &str) -> AdfDocument {
        crate::atlassian::convert::markdown_to_adf(markdown).unwrap()
    }

    #[test]
    fn description_effect_compares_content() {
        let current = issue();
        assert_eq!(
            DescriptionEffect::of(&current, &body("Body\n")).unwrap(),
            DescriptionEffect::Unchanged
        );
        assert_eq!(
            DescriptionEffect::of(&current, &body("New body")).unwrap(),
            DescriptionEffect::Overwrite
        );
        assert_eq!(
            DescriptionEffect::of(&current, &body("")).unwrap(),
            DescriptionEffect::Clear
        );
    }

    #[test]
    fn description_effect_keeps_a_missing_description_missing() {
        let mut current = issue();
        current.description_adf = None;
        assert_eq!(
            DescriptionEffect::of(&current, &body("")).unwrap(),
            DescriptionEffect::Unchanged
        );
        assert_eq!(
            DescriptionEffect::of(&current, &body("Body")).unwrap(),
            DescriptionEffect::Overwrite
        );
    }

    #[test]
    fn description_effect_says_what_it_does() {
        let effects = [
            DescriptionEffect::Unchanged,
            DescriptionEffect::Overwrite,
            DescriptionEffect::Clear,
        ];
        let labels: Vec<_> = effects.iter().map(|e| e.label()).collect();
        assert_eq!(labels, ["unchanged", "will overwrite", "will clear"]);
        let sends: Vec<_> = effects.iter().map(|e| e.sends()).collect();
        assert_eq!(sends, [false, true, true]);
        assert_eq!(DescriptionEffect::default(), DescriptionEffect::Unchanged);
    }

    #[test]
    fn set_description_lists_a_sent_description_apart_from_the_fields() {
        let current = issue();
        let mut plan = FieldPlan::default();
        plan.set(
            "labels",
            "labels",
            serde_json::json!(["x"]),
            "a".into(),
            "x".into(),
        );
        plan.set_description(DescriptionEffect::Overwrite, &current);
        assert_eq!(plan.description, DescriptionEffect::Overwrite);
        assert_eq!(
            plan.changes["description"].to_string(),
            "description: (rich text) -> (rewritten from the body)"
        );
        assert!(!plan.fields.contains_key("description"));
        let fields: Vec<_> = plan.field_changes().map(|c| c.field.as_str()).collect();
        assert_eq!(fields, ["labels"]);

        let mut plan = FieldPlan::default();
        plan.set_description(DescriptionEffect::Clear, &current);
        assert_eq!(
            plan.changes["description"].to_string(),
            "description: (rich text) -> (none)"
        );

        let mut none = issue();
        none.description_adf = None;
        let mut plan = FieldPlan::default();
        plan.set_description(DescriptionEffect::Overwrite, &none);
        assert_eq!(
            plan.changes["description"].to_string(),
            "description: (none) -> (rewritten from the body)"
        );

        let mut plan = FieldPlan::default();
        plan.set_description(DescriptionEffect::Unchanged, &current);
        assert!(plan.changes.is_empty());
    }

    // ── values as written (issues #593 and #594) ──────────────

    /// An issue holding text that reads like numbers and booleans, and a
    /// number, with an edit screen that offers those fields.
    async fn plan_spellings(server: &MockServer, frontmatter: &str) -> Result<FieldPlan> {
        let textfield = "com.atlassian.jira.plugin.system.customfieldtypes:textfield";
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {
                    "customfield_1": {"name": "Points", "schema": {"type": "number"}},
                    "customfield_10": {"name": "Code",
                        "schema": {"type": "string", "custom": textfield}},
                    "customfield_11": {"name": "Tags",
                        "schema": {"type": "array", "items": "string"}},
                    "customfield_12": {"name": "Flag",
                        "schema": {"type": "string", "custom": textfield}},
                    "fixVersions": {"name": "Fix versions",
                        "schema": {"type": "array", "items": "version"},
                        "allowedValues": [{"id": "16", "name": "16"}]}
                }
            })))
            .mount(server)
            .await;
        let mut current = issue();
        current.custom_fields = vec![
            custom("customfield_1", "Points", serde_json::json!(5.0)),
            custom("customfield_10", "Code", serde_json::json!("16")),
            custom(
                "customfield_11",
                "Tags",
                serde_json::json!(["2024", "true"]),
            ),
            custom("customfield_12", "Flag", serde_json::json!("false")),
            custom(
                "fixVersions",
                "Fix versions",
                serde_json::json!([named("version", "16", "16", false)]),
            ),
        ];
        let document = document(&format!("summary: Old summary\n{frontmatter}"), "Body\n");
        plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(&document, server),
            &current,
            &BTreeMap::new(),
            &mut None,
        )
        .await
    }

    #[tokio::test]
    async fn an_unchanged_whole_number_written_for_text_is_not_sent() {
        let server = MockServer::start().await;
        let plan = plan_spellings(
            &server,
            "custom_fields:\n  Code: 16\n  Tags: [2024, 'true']\n  Points: +5\n",
        )
        .await
        .unwrap();
        // `Tags` and `Code` hold what is written; `+5` is the number held.
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    }

    #[tokio::test]
    async fn an_unchanged_boolean_written_for_text_is_not_sent() {
        // Issue #627: unquoted, in a list too, it is the text held.
        let server = MockServer::start().await;
        let plan = plan_spellings(
            &server,
            "custom_fields:\n  Flag: false\n  Tags: [2024, true]\n",
        )
        .await
        .unwrap();
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    }

    #[tokio::test]
    async fn a_changed_boolean_for_a_text_field_is_sent_as_text() {
        // As written, where YAML would read it as the text held.
        for (written, sent) in [("true", "true"), ("False", "False")] {
            let server = MockServer::start().await;
            let plan = plan_spellings(&server, &format!("custom_fields:\n  Flag: {written}\n"))
                .await
                .unwrap();
            assert_eq!(
                plan.fields,
                BTreeMap::from([("customfield_12".to_string(), serde_json::json!(sent))])
            );
        }
    }

    #[tokio::test]
    async fn a_changed_whole_number_for_a_text_field_is_sent_as_text() {
        let server = MockServer::start().await;
        let plan = plan_spellings(&server, "custom_fields:\n  Code: 2024\n  Points: 7\n")
            .await
            .unwrap();
        assert_eq!(
            plan.fields,
            BTreeMap::from([
                ("customfield_1".to_string(), serde_json::json!(7)),
                ("customfield_10".to_string(), serde_json::json!("2024")),
            ])
        );
    }

    #[tokio::test]
    async fn a_value_read_by_value_is_a_change_to_what_was_written() {
        // The issue holds what YAML reads each spelling as, or the same text
        // in another case. The emptied `labels:` takes the other parse.
        for (frontmatter, id, sent) in [
            (
                "custom_fields:\n  Code: 0x10\n",
                "customfield_10",
                serde_json::json!("0x10"),
            ),
            (
                "labels:\ncustom_fields:\n  Code: +16\n",
                "customfield_10",
                serde_json::json!("+16"),
            ),
            (
                "custom_fields:\n  Tags:\n  - 2024\n  - True\n",
                "customfield_11",
                serde_json::json!(["2024", "True"]),
            ),
            (
                "custom_fields:\n  Tags: '[0x7E8, true]'\n",
                "customfield_11",
                serde_json::json!(["0x7E8", "true"]),
            ),
        ] {
            let server = MockServer::start().await;
            let plan = plan_spellings(&server, frontmatter).await.unwrap();
            assert_eq!(plan.fields[id], sent, "{frontmatter}");
        }
    }

    #[tokio::test]
    async fn a_value_read_by_value_selects_nothing_else() {
        for (frontmatter, refusal) in [
            (
                "custom_fields:\n  Fix versions: [0x10]\n",
                "takes one of its versions",
            ),
            (
                "custom_fields:\n  Fix versions: [{name: 0x10}]\n",
                "takes one of its versions",
            ),
            ("custom_fields:\n  Points: 0x10\n", "got '0x10'"),
        ] {
            let server = MockServer::start().await;
            let err = plan_spellings(&server, frontmatter).await.unwrap_err();
            let err = format!("{err:#}");
            assert!(err.contains(refusal), "{frontmatter}: {err}");
        }
    }

    #[test]
    fn an_emptied_custom_fields_key_still_parses() {
        let doc = document("summary: 0x10\ncustom_fields:\n", "Body\n");
        assert_eq!(doc.frontmatter.summary, "0x10");
        assert!(doc.frontmatter.custom_fields.is_empty());
    }

    // ── two values for one field (issue #599) ─────────────────

    const NOTES_SECTION: &str =
        "Body\n\n---\n<!-- field: Notes (customfield_3) -->\n\nSome notes\n";

    #[tokio::test]
    async fn a_document_naming_one_field_twice_is_refused() {
        // The issue holds 8 points: an entry that matches it counts too, as
        // the other would be sent in its place.
        for (custom_fields, body, first, second, field) in [
            (
                "  Points: 5\n  customfield_1: 6\n",
                "Body\n",
                "`Points`",
                "`customfield_1`",
                "'Points' (customfield_1)",
            ),
            (
                "  Points: 8\n  customfield_1: 5\n",
                "Body\n",
                "`Points`",
                "`customfield_1`",
                "'Points' (customfield_1)",
            ),
            (
                "  Points: 5\n  customfield_1: 8\n",
                "Body\n",
                "`Points`",
                "`customfield_1`",
                "'Points' (customfield_1)",
            ),
            (
                "  customfield_3: Other notes\n",
                NOTES_SECTION,
                "`customfield_3`",
                "the body section `Notes`",
                "'Notes' (customfield_3)",
            ),
        ] {
            let server = MockServer::start().await;
            mount_editmeta(&server).await;
            let doc = document(
                &format!("summary: Old summary\ncustom_fields:\n{custom_fields}"),
                body,
            );
            let err = plan(&server, &doc).await.unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("{first} and {second} both set field {field}; give it only once")
            );
        }
    }

    /// A write replacing a body section that could not be sent: invalid
    /// nesting, or a tag for a field that does not take rich text (issue #600).
    #[tokio::test]
    async fn a_replaced_body_section_is_not_converted() {
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        let invalid = ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::";
        for (name, id, body, error) in [
            (
                "Notes",
                "customfield_3",
                invalid,
                "failed ADF nesting validation",
            ),
            (
                "Points",
                "customfield_1",
                "Theirs",
                "is not a rich-text field",
            ),
        ] {
            let doc = document(
                "summary: Old summary\n",
                &format!("Body\n\n---\n<!-- field: {name} ({id}) -->\n\n{body}\n"),
            );
            let err = plan(&server, &doc).await.unwrap_err();
            assert!(format!("{err:#}").contains(error), "{err:#}");

            let explicit = BTreeMap::from([(id.to_string(), adf("Mine"))]);
            let plan = plan_document_fields(
                &client(&server.uri()),
                "PROJ-1",
                &on_site(&doc, &server),
                &issue(),
                &explicit,
                &mut None,
            )
            .await
            .unwrap();
            assert_eq!(plan.fields, explicit, "{name}");
            assert_eq!(plan.warnings, [overridden_warning(name)], "{name}");
        }
    }

    #[tokio::test]
    async fn an_explicit_value_replaces_both_of_a_documents_entries() {
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        let doc = document(
            "summary: Old summary\ncustom_fields:\n  Points: 5\n  customfield_1: 6\n",
            "Body\n",
        );
        let explicit = BTreeMap::from([("customfield_1".to_string(), serde_json::json!(13))]);
        let plan = plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(&doc, &server),
            &issue(),
            &explicit,
            &mut None,
        )
        .await
        .unwrap();
        assert_eq!(plan.fields["customfield_1"], serde_json::json!(13));
        for name in ["`Points`", "`customfield_1`"] {
            assert!(
                plan.warnings.iter().any(|w| w.contains(name)),
                "{:?}",
                plan.warnings
            );
        }
    }

    #[tokio::test]
    async fn two_entries_that_match_the_issue_send_nothing() {
        let server = MockServer::start().await;
        let doc = document(
            "summary: Old summary\ncustom_fields:\n  Points: 8\n  customfield_1: 8\n",
            "Body\n",
        );
        let plan = plan(&server, &doc).await.unwrap();
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert!(request_paths(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_section_of_a_field_off_the_screen_names_no_field_of_that_name() {
        // Two rich-text fields called `Notes`, as a read gives them; only
        // `customfield_3` is on the edit screen.
        let sections = |on: &str, off: &str| {
            format!(
                "Body\n\n---\n<!-- field: Notes (customfield_3) -->\n\n{on}\n\n---\n\
                 <!-- field: Notes (customfield_4) -->\n\n{off}\n"
            )
        };
        let mut current = issue();
        current
            .custom_fields
            .push(custom("customfield_4", "Notes", adf("Other notes")));
        for (body, warned) in [
            (sections("Some notes", "Other notes"), false),
            // Edited, it is not written over the field on the screen.
            (sections("Some notes", "Edited notes"), true),
        ] {
            let server = MockServer::start().await;
            mount_editmeta(&server).await;
            let doc = document("summary: Old summary\ncustom_fields:\n  Points: 5\n", &body);
            let plan = plan_document_fields(
                &client(&server.uri()),
                "PROJ-1",
                &on_site(&doc, &server),
                &current,
                &BTreeMap::new(),
                &mut None,
            )
            .await
            .unwrap();
            assert_eq!(
                plan.fields,
                BTreeMap::from([("customfield_1".to_string(), serde_json::json!(5))])
            );
            let expected = if warned {
                vec![read_only_warning("Notes")]
            } else {
                Vec::new()
            };
            assert_eq!(plan.warnings, expected);
        }
    }

    #[tokio::test]
    async fn a_section_with_an_id_the_issue_lacks_is_found_by_its_name() {
        // As a section copied from another issue can be: `customfield_99` is
        // no field of this one.
        let body = "Body\n\n---\n<!-- field: Notes (customfield_99) -->\n\nNew notes\n";
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        mount_namesake_fields(&server).await;
        let alone = document("summary: Old summary\n", body);
        let planned = plan(&server, &alone).await.unwrap();
        assert_eq!(planned.fields["customfield_3"], adf("New notes"));

        let twice = document(
            "summary: Old summary\ncustom_fields:\n  customfield_3: Other\n",
            body,
        );
        assert_eq!(
            plan(&server, &twice).await.unwrap_err().to_string(),
            "`customfield_3` and the body section `Notes` both set field 'Notes' \
             (customfield_3); give it only once"
        );
    }

    #[tokio::test]
    async fn a_section_named_after_a_field_held_only_off_the_screen_is_not_written() {
        // As above, but the issue holds a `Background` that the edit screen
        // lacks, and the screen has no field of the name.
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        let mut current = issue();
        current
            .custom_fields
            .push(custom("customfield_7", "Background", adf("Held")));
        let doc = document(
            "summary: Old summary\n",
            "Body\n\n---\n<!-- field: Background (customfield_99) -->\n\nNew\n",
        );
        let planned = plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(&doc, &server),
            &current,
            &BTreeMap::new(),
            &mut None,
        )
        .await
        .unwrap();
        assert!(planned.fields.is_empty(), "{:?}", planned.fields);
        assert_eq!(planned.not_applied, [read_only_warning("Background")]);
    }

    /// Mounts the site's field list: [`editmeta_body`]'s fields, and others
    /// that share a name with one of them.
    async fn mount_namesake_fields(server: &MockServer) {
        let site: Vec<_> = [
            ("customfield_1", "Points", None),
            ("customfield_3", "Notes", None),
            ("customfield_4", "Notes", None),
            ("customfield_5", "Notes", Some("10002")),
            ("customfield_6", "Points", None),
        ]
        .into_iter()
        .map(|(id, name, project)| {
            let mut field = serde_json::json!({"id": id, "name": name, "custom": true});
            if let Some(project) = project {
                field["scope"] = serde_json::json!({"type": "PROJECT", "project": {"id": project}});
            }
            field
        })
        .collect();
        Mock::given(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(200).set_body_json(site))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_section_of_a_namesake_that_holds_nothing_is_not_written() {
        // Issue #729: `customfield_4` is off the edit screen, cleared since
        // the read or added by hand, so the issue holds no value under it.
        let tagged = |id: &str| format!("\n\n---\n<!-- field: Notes ({id}) -->\n\nMine\n");
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        mount_namesake_fields(&server).await;
        let alone = tagged("customfield_4");
        // Beside the screen field's own section, which it used to clash with.
        let beside = format!("\n\n---\n<!-- field: Notes (customfield_3) -->\n\nTheirs{alone}");
        for (body, sent) in [(&alone, None), (&beside, Some("Theirs"))] {
            let doc = document("summary: Old summary\n", &format!("Body{body}"));
            let planned = plan(&server, &doc).await.unwrap();
            assert_eq!(
                planned.fields.get("customfield_3"),
                sent.map(adf).as_ref(),
                "{body}"
            );
            assert_eq!(planned.fields.len(), usize::from(sent.is_some()));
            let warned = read_only_warning("Notes (customfield_4)");
            assert_eq!(planned.warnings, std::slice::from_ref(&warned));
            assert_eq!(planned.not_applied, [warned]);
        }
        // A field of a team-managed project is not told apart from the
        // screen's, as on a create (issue #626).
        let doc = document(
            "summary: Old summary\n",
            &format!("Body{}", tagged("customfield_5")),
        );
        let planned = plan(&server, &doc).await.unwrap();
        assert_eq!(planned.fields["customfield_3"], adf("Mine"));
        assert!(planned.warnings.is_empty(), "{:?}", planned.warnings);
    }

    #[tokio::test]
    async fn an_entry_read_from_a_field_off_the_screen_is_not_written_into_its_namesake() {
        // Issue #729: the issue holds `Points` only in `customfield_6`, which
        // the edit screen lacks.
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        let mut current = issue();
        current.custom_fields[0] = custom("customfield_6", "Points", serde_json::json!(8.0));
        let plan_of = |frontmatter: &str| {
            let doc = on_site(&document(frontmatter, "Body\n"), &server);
            let (client, current) = (client(&server.uri()), current.clone());
            async move {
                plan_document_fields(
                    &client,
                    "PROJ-1",
                    &doc,
                    &current,
                    &BTreeMap::new(),
                    &mut None,
                )
                .await
            }
        };
        let planned = plan_of("summary: Old summary\ncustom_fields:\n  Points: 13\n")
            .await
            .unwrap();
        assert!(planned.fields.is_empty(), "{:?}", planned.fields);
        assert_eq!(
            planned.not_applied,
            [read_from_another_warning(
                "Points",
                "customfield_6",
                "customfield_1"
            )]
        );
        // An explicit value of the screen's field replaces the entry.
        let explicit = BTreeMap::from([("customfield_1".to_string(), serde_json::json!(5))]);
        let doc = document(
            "summary: Old summary\ncustom_fields:\n  Points: 13\n",
            "Body\n",
        );
        let planned = plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(&doc, &server),
            &current,
            &explicit,
            &mut None,
        )
        .await
        .unwrap();
        assert_eq!(planned.fields, explicit);
        assert_eq!(planned.not_applied, [overridden_warning("Points")]);
        // The screen's field is set by its ID, beside the other's entry.
        let planned =
            plan_of("summary: Old summary\ncustom_fields:\n  Points: 8\n  customfield_1: 13\n")
                .await
                .unwrap();
        assert_eq!(
            planned.fields,
            BTreeMap::from([("customfield_1".to_string(), serde_json::json!(13))])
        );
        assert!(planned.warnings.is_empty(), "{:?}", planned.warnings);
    }

    #[tokio::test]
    async fn another_sites_field_ids_are_not_written() {
        // Issue #729: a document without a `key` can be written here from
        // another site, where the IDs may name other fields.
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        let other = |frontmatter: &str, body: &str| {
            JiraDocument::parse(&format!(
                "---\ntype: jira\ninstance: https://other.atlassian.net\nsummary: Old summary\n\
                 {frontmatter}---\n\nBody\n{body}"
            ))
            .unwrap()
        };
        let section = |tag: &str, text: &str| format!("\n---\n<!-- field: {tag} -->\n\n{text}\n");
        // Entries and sections given only by an ID. `customfield_1` here
        // holds 8: even a value that matches it is reported, not compared.
        let doc = other(
            "custom_fields:\n  customfield_1: 8\n  customfield_2: High\n",
            &section("customfield_3 (customfield_3)", "Theirs"),
        );
        let planned = plan(&server, &doc).await.unwrap();
        assert!(planned.fields.is_empty(), "{:?}", planned.fields);
        assert_eq!(
            planned.not_applied,
            ["customfield_1", "customfield_2", "customfield_3"].map(other_sites_id_warning)
        );
        // An explicit value of the field is its own.
        let explicit = BTreeMap::from([("customfield_2".to_string(), serde_json::json!(null))]);
        for doc in [
            other("custom_fields:\n  customfield_2: High\n", ""),
            other("", &section("customfield_2 (customfield_2)", "Theirs")),
        ] {
            let planned = plan_document_fields(
                &client(&server.uri()),
                "PROJ-1",
                &doc,
                &issue(),
                &explicit,
                &mut None,
            )
            .await
            .unwrap();
            assert_eq!(planned.not_applied, [overridden_warning("customfield_2")]);
        }
        // An entry given by an ID is no second value of the screen's field of
        // that ID, beside one that names it.
        let doc = other(
            "custom_fields:\n  customfield_1: 8\n  Points: 13\n",
            &section("customfield_3 (customfield_3)", "Theirs").replace(
                "Theirs",
                "Theirs\n\n---\n<!-- field: Notes (customfield_3) -->\n\nMine",
            ),
        );
        let planned = plan(&server, &doc).await.unwrap();
        assert_eq!(
            planned.fields,
            BTreeMap::from([
                ("customfield_1".to_string(), serde_json::json!(13)),
                ("customfield_3".to_string(), adf("Mine")),
            ])
        );

        // A section tagged with the ID of an unrelated field here is found by
        // its name. This one's text is what `Severity`'s ID would compare.
        let doc = other("", &section("Notes (customfield_2)", "Mine"));
        let planned = plan(&server, &doc).await.unwrap();
        assert_eq!(
            planned.fields,
            BTreeMap::from([("customfield_3".to_string(), adf("Mine"))])
        );
        // The tag's ID is used when the field of it has the tag's name, and
        // the name alone compares what the issue holds.
        for id in ["customfield_3", "customfield_77"] {
            let tag = format!("Notes ({id})");
            let doc = other("", &section(&tag, "Some notes"));
            let planned = plan(&server, &doc).await.unwrap();
            assert!(planned.fields.is_empty(), "{:?}", planned.fields);
            assert!(planned.not_applied.is_empty(), "{:?}", planned.not_applied);
        }
        // A name no field of the screen has is refused, though the ID is one.
        let doc = other("", &section("Elsewhere (customfield_3)", "Mine"));
        let err = plan(&server, &doc).await.unwrap_err();
        assert!(
            err.to_string().contains("Unknown custom field 'Elsewhere'"),
            "{err}"
        );
    }

    #[test]
    fn same_value_compares_timetracking_cascading_and_sprint() {
        // Time tracking: camel/snake, ignoring read-only keys, detecting edits & clears.
        let tt_raw = serde_json::json!({
            "originalEstimate": "2h",
            "remainingEstimate": "1h",
            "timeSpent": "1h",
            "originalEstimateSeconds": 7200,
            "remainingEstimateSeconds": 3600,
            "timeSpentSeconds": 3600
        });
        assert!(same_value(
            &serde_norway::from_str("originalEstimate: 2h\nremainingEstimate: 1h\n").unwrap(),
            &tt_raw
        ));
        assert!(same_value(
            &serde_norway::from_str("original_estimate: 2h\nremaining_estimate: 1h\n").unwrap(),
            &tt_raw
        ));
        assert!(same_value(
            &serde_norway::from_str(
                "originalEstimate: 2h\noriginalEstimateSeconds: 7200\ntimeSpent: 1h\n"
            )
            .unwrap(),
            &tt_raw
        ));
        assert!(!same_value(
            &serde_norway::from_str("originalEstimate: 4h\noriginalEstimateSeconds: 7200\n")
                .unwrap(),
            &tt_raw
        ));
        assert!(same_value(
            &serde_norway::Value::from("{originalEstimate: 2h, remainingEstimate: 1h}"),
            &tt_raw
        ));
        assert!(!same_value(&serde_norway::Value::from("2h"), &tt_raw));
        assert!(!same_value(
            &serde_norway::from_str("unknownKey: 2h\n").unwrap(),
            &tt_raw
        ));
        assert!(!same_value(&serde_norway::Value::Null, &tt_raw));

        // Time tracking with only timeSpent (no estimates): clearing or keeping timeSpent is no-op.
        let spent_only = serde_json::json!({"timeSpent": "1h", "timeSpentSeconds": 3600});
        assert!(same_value(&serde_norway::Value::Null, &spent_only));
        assert!(same_value(
            &serde_norway::from_str("timeSpent: 1h\ntimeSpentSeconds: 3600\n").unwrap(),
            &spent_only
        ));
        assert!(!same_value(
            &serde_norway::from_str("originalEstimate: 2h\n").unwrap(),
            &spent_only
        ));

        // Cascading select: flat, nested, ID-based, parent-only, child removal.
        let casc_raw = serde_json::json!({
            "self": "https://example.atlassian.net/rest/api/3/customFieldOption/10100",
            "id": "10100",
            "value": "Europe",
            "child": {
                "self": "https://example.atlassian.net/rest/api/3/customFieldOption/10101",
                "id": "10101",
                "value": "France"
            }
        });
        assert!(same_value(
            &serde_norway::from_str("value: Europe\nchild: France\n").unwrap(),
            &casc_raw
        ));
        assert!(same_value(
            &serde_norway::from_str("value: Europe\nchild:\n  value: France\n").unwrap(),
            &casc_raw
        ));
        assert!(same_value(
            &serde_norway::from_str("id: '10100'\nchild:\n  id: '10101'\n").unwrap(),
            &casc_raw
        ));
        assert!(!same_value(
            &serde_norway::from_str("id: '10100'\nchild:\n  id: '99999'\n").unwrap(),
            &casc_raw
        ));
        assert!(!same_value(
            &serde_norway::from_str("unknownKey: Europe\n").unwrap(),
            &casc_raw
        ));
        assert!(!same_value(&serde_norway::Value::from("Europe"), &casc_raw));
        assert!(!same_value(
            &serde_norway::from_str("value: Europe\nchild: Germany\n").unwrap(),
            &casc_raw
        ));
        assert!(!same_value(&serde_norway::Value::Null, &casc_raw));

        let casc_parent_only = serde_json::json!({
            "self": "https://example.atlassian.net/rest/api/3/customFieldOption/10100",
            "id": "10100",
            "value": "Europe"
        });
        assert!(same_value(
            &serde_norway::Value::from("Europe"),
            &casc_parent_only
        ));
        assert!(same_value(
            &serde_norway::from_str("value: Europe\nchild: null\n").unwrap(),
            &casc_parent_only
        ));
        assert!(same_value(
            &serde_norway::from_str("id: '10100'\n").unwrap(),
            &casc_parent_only
        ));

        // Sprint list: untouched read list, matching active ID, changed ID, clear.
        let sprint_raw = serde_json::json!([
            {"id": 12, "name": "Sprint 1", "state": "closed", "boardId": 5},
            {"id": 15, "name": "Sprint 2", "state": "active", "boardId": 5}
        ]);
        assert!(same_value(
            &extract_custom_field_scalar(&sprint_raw).unwrap(),
            &sprint_raw
        ));
        assert!(same_value(&serde_norway::Value::from(15), &sprint_raw));
        assert!(same_value(&serde_norway::Value::from("15"), &sprint_raw));
        assert!(!same_value(&serde_norway::Value::from(16), &sprint_raw));
        assert!(!same_value(
            &serde_norway::Value::from("Sprint 2"),
            &sprint_raw
        ));
        assert!(!same_value(&serde_norway::Value::from("[]"), &sprint_raw));
        assert!(!same_value(&serde_norway::Value::Null, &sprint_raw));
        assert!(!same_value(
            &serde_norway::Value::Sequence(vec![]),
            &sprint_raw
        ));

        let future_sprint = serde_json::json!([
            {"id": 20, "name": "Sprint 3", "state": "future", "boardId": 5}
        ]);
        assert!(same_value(&serde_norway::Value::from(20), &future_sprint));

        // Non-sprint array with another state falls through to normal comparison.
        let other_array = serde_json::json!([
            {"id": 1, "name": "X", "state": "unknown"}
        ]);
        assert!(same_value(
            &extract_custom_field_scalar(&other_array).unwrap(),
            &other_array
        ));

        // Closed-only sprint history: untouched read list or clear is no-op.
        let closed_only = serde_json::json!([
            {"id": 12, "name": "Sprint 1", "state": "closed", "boardId": 5}
        ]);
        assert!(same_value(
            &extract_custom_field_scalar(&closed_only).unwrap(),
            &closed_only
        ));
        assert!(same_value(&serde_norway::Value::Null, &closed_only));
        assert!(same_value(&serde_norway::Value::from("[]"), &closed_only));
        assert!(!same_value(&serde_norway::Value::from(15), &closed_only));
    }

    #[tokio::test]
    async fn document_write_sets_and_clears_timetracking_cascading_and_sprint() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": {
                    "timetracking": {
                        "name": "Time tracking",
                        "schema": {"type": "timetracking", "system": "timetracking"}
                    },
                    "customfield_10055": {
                        "name": "Region",
                        "schema": {
                            "type": "option-with-child",
                            "custom": "com.atlassian.jira.plugin.system.customfieldtypes:cascadingselect"
                        },
                        "allowedValues": [{
                            "id": "10100",
                            "value": "Europe",
                            "children": [{"id": "10101", "value": "France"}]
                        }]
                    },
                    "customfield_10020": {
                        "name": "Sprint",
                        "schema": {
                            "type": "array",
                            "items": "json",
                            "custom": "com.pyxis.greenhopper.jira:gh-sprint"
                        }
                    }
                }
            })))
            .mount(&server)
            .await;

        let current = JiraIssue {
            key: "PROJ-1".to_string(),
            summary: "Old summary".to_string(),
            status: Some("To Do".to_string()),
            issue_type: Some("Task".to_string()),
            parent: None,
            assignee: None,
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: None,
            labels: Vec::new(),
            description_adf: None,
            custom_fields: vec![
                JiraCustomField {
                    id: "timetracking".to_string(),
                    name: "Time tracking".to_string(),
                    value: serde_json::json!({"originalEstimate": "1h", "remainingEstimate": "1h"}),
                },
                JiraCustomField {
                    id: "customfield_10055".to_string(),
                    name: "Region".to_string(),
                    value: serde_json::json!({"id": "10100", "value": "Europe"}),
                },
                JiraCustomField {
                    id: "customfield_10020".to_string(),
                    name: "Sprint".to_string(),
                    value: serde_json::json!([{"id": 15, "name": "Sprint 2", "state": "active"}]),
                },
            ],
        };

        // Update all three.
        let doc = document(
            "summary: Old summary\ncustom_fields:\n  Time tracking:\n    originalEstimate: 3h\n    remainingEstimate: 2h\n  Region:\n    value: Europe\n    child: France\n  Sprint: 16\n",
            "",
        );
        let mut meta = None;
        let planned = plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &doc,
            &current,
            &BTreeMap::new(),
            &mut meta,
        )
        .await
        .unwrap();
        assert_eq!(
            planned.fields,
            BTreeMap::from([
                (
                    "timetracking".to_string(),
                    serde_json::json!({"originalEstimate": "3h", "remainingEstimate": "2h"}),
                ),
                (
                    "customfield_10055".to_string(),
                    serde_json::json!({"value": "Europe", "child": {"value": "France"}}),
                ),
                ("customfield_10020".to_string(), serde_json::json!(16)),
            ])
        );

        // Clearing all three via `null`: Sprint must emit `null` (not `[]`),
        // Time tracking must emit empty estimates, Region must emit `null`.
        let cleared_doc = document(
            "summary: Old summary\ncustom_fields:\n  Time tracking: null\n  Region: null\n  Sprint: null\n",
            "",
        );
        let planned = plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &cleared_doc,
            &current,
            &BTreeMap::new(),
            &mut meta,
        )
        .await
        .unwrap();
        assert_eq!(
            planned.fields,
            BTreeMap::from([
                (
                    "timetracking".to_string(),
                    serde_json::json!({"originalEstimate": "", "remainingEstimate": ""}),
                ),
                ("customfield_10055".to_string(), serde_json::Value::Null),
                ("customfield_10020".to_string(), serde_json::Value::Null),
            ])
        );
    }

    #[tokio::test]
    async fn a_changed_field_keeps_the_attachment_image_it_holds_and_adds_none() {
        // Issue rust-works/jiraiya#915.
        const IMAGE: &str = "![a](attachment:a.png)";
        let server = MockServer::start().await;
        mount_editmeta(&server).await;
        let held = serde_json::to_value(markdown_to_adf(IMAGE).unwrap()).unwrap();
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "PROJ-1",
                "fields": {"summary": "Old summary", "customfield_3": held},
                "names": {"customfield_3": "Notes"},
                "schema": {"customfield_3": {"type": "string"}}
            })))
            .mount(&server)
            .await;
        let kept = format!("{IMAGE}\n\nNew text.");
        let added = format!("{IMAGE}\n\n{IMAGE}");
        for (markdown, sent) in [(&kept, true), (&added, false)] {
            for (frontmatter, sections) in [
                (String::new(), notes_section(markdown)),
                (notes_entry(&serde_json::json!(markdown)), String::new()),
            ] {
                let doc = document(
                    &format!("summary: Old summary\n{frontmatter}"),
                    &format!("Body\n{sections}"),
                );
                let planned = plan_document_fields(
                    &client(&server.uri()),
                    "PROJ-1",
                    &on_site(&doc, &server),
                    &issue_with_notes(Some(held.clone())),
                    &BTreeMap::new(),
                    &mut None,
                )
                .await;
                match planned {
                    Ok(plan) => {
                        assert!(sent, "{:?}", plan.fields);
                        assert!(plan.fields.contains_key("customfield_3"));
                    }
                    Err(err) => {
                        assert!(!sent, "{err:#}");
                        assert!(format!("{err:#}").contains("`attachment:a.png`"), "{err:#}");
                    }
                }
            }
        }
    }

    // ── Team field (rust-works/jiraiya#516) ──────────────────

    use crate::atlassian::jira_team::test_support::{team_meta, team_read, OTHER_ID, TEAM_ID};
    use crate::atlassian::jql_reference::test_support::mount_suggestions;

    /// Plans `value` for the Team of `PROJ-1`, which holds `Platform`.
    async fn plan_team(server: &MockServer, value: &str) -> Result<FieldPlan> {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"fields": {"customfield_10500": team_meta()}}),
                ),
            )
            .mount(server)
            .await;
        let mut current = issue();
        current.custom_fields.push(custom(
            "customfield_10500",
            "Team",
            team_read(TEAM_ID, "Platform"),
        ));
        let doc = document(
            &format!("summary: Old summary\ncustom_fields:\n  Team: {value}\n"),
            "Body\n",
        );
        plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(&doc, server),
            &current,
            &BTreeMap::new(),
            &mut None,
        )
        .await
    }

    #[tokio::test]
    async fn the_held_team_is_no_change_however_it_is_given() {
        for value in [TEAM_ID, "Platform", &format!("{{id: {TEAM_ID}}}")] {
            let server = MockServer::start().await;
            let plan = plan_team(&server, value).await.unwrap();
            assert!(plan.fields.is_empty(), "{value}");
            assert!(plan.not_applied.is_empty(), "{value}");
            // Nothing is looked up.
            assert!(!request_paths(&server)
                .await
                .iter()
                .any(|p| p.contains("suggestions")));
        }
    }

    #[tokio::test]
    async fn a_name_edited_beside_the_held_teams_id_is_declined() {
        let server = MockServer::start().await;
        let plan = plan_team(&server, &format!("{{id: {TEAM_ID}, name: Ops}}"))
            .await
            .unwrap();
        assert!(plan.fields.is_empty());
        assert!(
            format!("{:?}", plan.not_applied).contains("was not applied"),
            "{:?}",
            plan.not_applied
        );
    }

    #[tokio::test]
    async fn a_document_changes_the_team_by_name() {
        let server = MockServer::start().await;
        mount_suggestions(
            &server,
            serde_json::json!([{"value": OTHER_ID, "displayName": "Ops"}]),
        )
        .await;
        let plan = plan_team(&server, "Ops").await.unwrap();
        assert_eq!(plan.fields["customfield_10500"], OTHER_ID);
        let change = plan.changes["customfield_10500"].to_string();
        assert!(change.contains("Platform"), "{change}");
        assert!(change.contains("Ops"), "{change}");
        assert!(change.contains(OTHER_ID), "{change}");
    }

    #[tokio::test]
    async fn another_field_naming_the_held_id_is_still_written() {
        // Only a team is left alone for naming what the issue holds by ID: a
        // cascading select whose child alone changes keeps its parent's ID.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"fields": {
                "customfield_6": {
                    "name": "Region",
                    "schema": {
                        "type": "option-with-child",
                        "custom": "com.atlassian.jira.plugin.system.customfieldtypes:cascadingselect"
                    },
                    "allowedValues": [{"id": "10100", "value": "Europe", "children": [
                        {"id": "10101", "value": "France"},
                        {"id": "10102", "value": "Spain"}
                    ]}]
                }
            }})))
            .mount(&server)
            .await;
        let mut current = issue();
        current.custom_fields.push(custom(
            "customfield_6",
            "Region",
            serde_json::json!({
                "self": "https://example.atlassian.net/rest/api/3/customFieldOption/10100",
                "id": "10100",
                "value": "Europe",
                "child": {"id": "10101", "value": "France"}
            }),
        ));
        let doc = document(
            "summary: Old summary\ncustom_fields:\n  Region: {id: '10100', child: {id: '10102'}}\n",
            "Body\n",
        );
        let plan = plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &on_site(&doc, &server),
            &current,
            &BTreeMap::new(),
            &mut None,
        )
        .await
        .unwrap();
        assert_eq!(
            plan.fields["customfield_6"],
            serde_json::json!({"id": "10100", "child": {"id": "10102"}})
        );
    }

    #[tokio::test]
    async fn an_explicit_team_is_previewed_beside_the_held_teams_name_and_id() {
        // `--set-field Team=` and the MCP `fields` map, with no edit screen
        // read for them.
        for (sent, to) in [
            (serde_json::Value::Null, "(none)".to_string()),
            (serde_json::json!(OTHER_ID), format!("\"{OTHER_ID}\"")),
        ] {
            let server = MockServer::start().await;
            let mut current = issue();
            current.custom_fields.push(custom(
                "customfield_10500",
                "Team",
                team_read(TEAM_ID, "Platform"),
            ));
            let plan = plan_document_fields(
                &client(&server.uri()),
                "PROJ-1",
                &on_site(&document("summary: Old summary\n", "Body\n"), &server),
                &current,
                &BTreeMap::from([("customfield_10500".to_string(), sent)]),
                &mut None,
            )
            .await
            .unwrap();
            let change = &plan.changes["customfield_10500"];
            assert_eq!(change.from, format!("\"Platform\" (id: {TEAM_ID})"));
            assert_eq!(change.to, to);
        }
    }

    /// Plans `value` for the empty Team of `PROJ-1` from a document of another
    /// site, which names no issue.
    async fn plan_other_sites_team(server: &MockServer, value: &str) -> FieldPlan {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"fields": {"customfield_10500": team_meta()}}),
                ),
            )
            .mount(server)
            .await;
        let doc = JiraDocument::parse(&format!(
            "---\ntype: jira\ninstance: https://other.atlassian.net\nsummary: Old summary\n\
             custom_fields:\n  Team: {value}\n---\n\nBody\n"
        ))
        .unwrap();
        plan_document_fields(
            &client(&server.uri()),
            "PROJ-1",
            &doc,
            &issue(),
            &BTreeMap::new(),
            &mut None,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_team_id_of_another_sites_document_is_not_written() {
        for value in [TEAM_ID.to_string(), format!("{{id: {TEAM_ID}, name: Ops}}")] {
            let server = MockServer::start().await;
            let plan = plan_other_sites_team(&server, &value).await;
            assert!(plan.fields.is_empty(), "{value}");
            assert!(
                format!("{:?}", plan.not_applied).contains("another site"),
                "{:?}",
                plan.not_applied
            );
        }
        // A name is looked up on the site written to.
        let server = MockServer::start().await;
        mount_suggestions(
            &server,
            serde_json::json!([{"value": OTHER_ID, "displayName": "Ops"}]),
        )
        .await;
        let plan = plan_other_sites_team(&server, "Ops").await;
        assert_eq!(plan.fields["customfield_10500"], OTHER_ID);
    }

    // ── a document's assignee on Server and Data Center (issue #986) ──

    fn pat(server: &MockServer) -> AtlassianClient {
        AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    /// The issue as Server and Data Center give it: no account IDs.
    fn dc_issue() -> JiraIssue {
        JiraIssue {
            assignee_account_id: None,
            reporter_account_id: None,
            ..issue()
        }
    }

    fn dc_user(name: &str, display_name: &str, email: &str) -> serde_json::Value {
        serde_json::json!({
            "name": name, "key": format!("JIRAUSER-{name}"), "displayName": display_name,
            "emailAddress": email, "active": true
        })
    }

    async fn mount_dc_assignable(server: &MockServer, query: &str, users: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path("/rest/api/2/user/assignable/search"))
            .and(query_param("issueKey", "PROJ-1"))
            .and(query_param("username", query))
            .respond_with(ResponseTemplate::new(200).set_body_json(users))
            .mount(server)
            .await;
    }

    async fn dc_plan(server: &MockServer, doc: &JiraDocument) -> Result<FieldPlan> {
        plan_document_fields(
            &pat(server),
            "PROJ-1",
            &on_site(doc, server),
            &dc_issue(),
            &BTreeMap::new(),
            &mut None,
        )
        .await
    }

    async fn paths_sent(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_string())
            .collect()
    }

    #[tokio::test]
    async fn on_server_an_assignee_is_looked_up_and_sent_by_user_name() {
        for requested in ["Bob Example", "bob@example.com", "BOB"] {
            let server = MockServer::start().await;
            mount_dc_assignable(
                &server,
                requested,
                serde_json::json!([
                    dc_user("bob", "Bob Example", "bob@example.com"),
                    dc_user("bobby", "Bob Example Jr", "bobby@example.com")
                ]),
            )
            .await;
            let doc = document(
                &format!("summary: Old summary\nassignee: {requested}\n"),
                "Body\n",
            );
            let plan = dc_plan(&server, &doc).await.unwrap();
            assert_eq!(
                plan.fields["assignee"],
                serde_json::json!({"name": "bob"}),
                "{requested}"
            );
            assert_eq!(
                plan.changes["assignee"].to_string(),
                format!(r#"assignee: "Alice Example" -> "{requested}""#)
            );
            assert_eq!(
                paths_sent(&server).await,
                ["/rest/api/2/user/assignable/search"],
                "{requested}"
            );
        }
    }

    #[tokio::test]
    async fn on_server_an_ambiguous_assignee_is_refused_with_user_names_listed() {
        let server = MockServer::start().await;
        mount_dc_assignable(
            &server,
            "Sam Example",
            serde_json::json!([
                dc_user("sam1", "Sam Example", "sam1@example.com"),
                dc_user("sam2", "Sam Example", "sam2@example.com")
            ]),
        )
        .await;
        let doc = document("summary: Old summary\nassignee: Sam Example\n", "Body\n");
        let err = dc_plan(&server, &doc).await.unwrap_err().to_string();
        assert!(
            err.contains(
                "assignee `Sam Example` matches 2 active users who can be assigned PROJ-1"
            ),
            "{err}"
        );
        assert!(err.contains("sam1") && err.contains("sam2"), "{err}");
        assert!(!err.contains("accountId"), "{err}");
        assert!(
            err.contains("Give their user name in `assignee:` instead"),
            "{err}"
        );
        assert!(!err.contains("account ID instead"), "{err}");
    }

    #[tokio::test]
    async fn on_server_a_user_name_given_as_the_assignee_wins_over_display_names() {
        let server = MockServer::start().await;
        mount_dc_assignable(
            &server,
            "jdoe",
            serde_json::json!([
                dc_user("jdoe", "John Doe", "jdoe@example.com"),
                dc_user("jdoe2", "jdoe", "other@example.com")
            ]),
        )
        .await;
        let doc = document("summary: Old summary\nassignee: jdoe\n", "Body\n");
        let plan = dc_plan(&server, &doc).await.unwrap();
        assert_eq!(plan.fields["assignee"], serde_json::json!({"name": "jdoe"}));
    }

    #[tokio::test]
    async fn on_server_an_emptied_assignee_unassigns_without_a_lookup() {
        let server = MockServer::start().await;
        let doc = document("summary: Old summary\nassignee: ''\n", "Body\n");
        let plan = dc_plan(&server, &doc).await.unwrap();
        assert_eq!(plan.fields["assignee"], serde_json::Value::Null);
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn on_server_a_user_without_a_user_name_is_refused_not_sent_empty() {
        let server = MockServer::start().await;
        mount_dc_assignable(
            &server,
            "Ghost",
            serde_json::json!([{"displayName": "Ghost", "active": true}]),
        )
        .await;
        let doc = document("summary: Old summary\nassignee: Ghost\n", "Body\n");
        let err = dc_plan(&server, &doc).await.unwrap_err().to_string();
        assert!(err.contains("with no user name"), "{err}");
    }

    #[tokio::test]
    async fn on_server_an_account_id_in_the_document_is_refused_before_any_request() {
        // Server and Data Center have no account IDs, and no shape tells a
        // user name from a display name, so a name is never sent as written:
        // it goes in `assignee`, which is looked up.
        let server = MockServer::start().await;
        for id in [BOB_ID, "bob"] {
            let doc = document(
                &format!("summary: Old summary\nassignee_account_id: {id}\n"),
                "Body\n",
            );
            let err = dc_plan(&server, &doc).await.unwrap_err().to_string();
            assert_eq!(err, NO_ACCOUNT_IDS_ON_SERVER);
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn on_server_an_explicit_assignee_still_overrides_the_document() {
        let server = MockServer::start().await;
        let doc = document(
            "summary: Old summary\nassignee: Bob Example\nassignee_account_id: bob\n",
            "Body\n",
        );
        let explicit =
            BTreeMap::from([("assignee".to_string(), serde_json::json!({"name": "rita"}))]);
        let plan = plan_document_fields(
            &pat(&server),
            "PROJ-1",
            &on_site(&doc, &server),
            &dc_issue(),
            &explicit,
            &mut None,
        )
        .await
        .unwrap();
        assert_eq!(plan.fields["assignee"], serde_json::json!({"name": "rita"}));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_cloud_assignee_is_still_looked_up_in_account_ids() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user/assignable/search"))
            .and(query_param("issueKey", "PROJ-1"))
            .and(query_param("query", "Bob Example"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"accountId": BOB_ID, "displayName": "Bob Example", "active": true}
            ])))
            .mount(&server)
            .await;
        let doc = document("summary: Old summary\nassignee: Bob Example\n", "Body\n");
        let plan = plan(&server, &doc).await.unwrap();
        assert_eq!(
            plan.fields["assignee"],
            serde_json::json!({"accountId": BOB_ID})
        );
    }

    #[tokio::test]
    async fn on_server_a_reporter_account_id_is_refused_before_any_request() {
        let server = MockServer::start().await;
        let doc = document(
            &format!("summary: Old summary\nreporter_account_id: {BOB_ID}\n"),
            "Body\n",
        );
        let err = dc_plan(&server, &doc).await.unwrap_err().to_string();
        assert_eq!(err, NO_REPORTER_ACCOUNT_IDS_ON_SERVER);
        assert!(server.received_requests().await.unwrap().is_empty());
        // An explicit reporter replaces the document's, as on Cloud.
        let explicit =
            BTreeMap::from([("reporter".to_string(), serde_json::json!({"name": "rita"}))]);
        let plan = plan_document_fields(
            &pat(&server),
            "PROJ-1",
            &on_site(&doc, &server),
            &dc_issue(),
            &explicit,
            &mut None,
        )
        .await
        .unwrap();
        assert_eq!(plan.fields["reporter"], serde_json::json!({"name": "rita"}));
    }
}
