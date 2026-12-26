//! Shared helpers for JIRA and Confluence CLI commands.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_compare::same_body;
use crate::atlassian::adf_validated::{
    fill_missing_local_ids, validate_with_source, ValidatedAdfDocument,
};
use crate::atlassian::api::{AtlassianApi, ContentItem, ContentMetadata};
use crate::atlassian::attachment_refs::AttachmentRefs;
use crate::atlassian::auth;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_api::{ConfluenceApi, EDIT_CLI};
use crate::atlassian::confluence_links::{body_losses, LinkWrite};
use crate::atlassian::confluence_media::{
    check_unknown_media, has_unknown_media, resolve_write_media, BodyWrite, OnUnknownMedia,
};
use crate::atlassian::confluence_types::{ConfluenceContentType, PageStatus};
use crate::atlassian::confluence_write::{
    draft_message_warning, no_new_version_message, plan_page_write, unchanged_edit_message,
    unrecorded_message_note, written_message, OnMismatch, OnStaleVersion, PageContent,
};
use crate::atlassian::convert::markdown_to_adf;
use crate::atlassian::custom_fields::ids_to_key_by;
use crate::atlassian::document::{
    content_item_to_document, custom_section_ranges, issue_to_jfm_document,
    issue_to_jfm_document_keyed, split_delimited, CustomFieldSection, JfmDocument, JfmFrontmatter,
};
use crate::atlassian::editor_draft::{check_write_draft, OnEditorDraft};
use crate::atlassian::inline_comment::{check_write_anchors_after, KeptHighlights, OnDetach};
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_digest::{
    check_still_as_seen, custom_sent, warn_unchecked, IssueChangedSinceRead,
};
use crate::atlassian::jira_marks::check_marks;
use crate::atlassian::jira_types::{FieldSelection, JiraIssue};
use crate::atlassian::jira_write::unwritten_sections;
use crate::atlassian::jira_write::{
    check_field_values, compare_description_field, plan_document_fields, DescriptionEffect,
    FieldPlan, JiraDocument,
};
use crate::atlassian::media_embed::{
    embed_body, embed_body_over, has_embeddable_images, has_embeddable_images_outside,
    ApproveUploads, AttachmentStore, ConfluenceAttachmentStore, EmbeddedBody, JiraAttachmentStore,
    LeftAsIs,
};
use crate::atlassian::recheck::{reread_for_write, Replaced};
use crate::atlassian::warnings;
use crate::cli::confirm::ask;

use super::edit_session::{edit_and_apply, Applied, OpenEditor, ReadLine};
use super::format::ContentFormat;
use super::jira::write::check_new_parent;
use crate::utils::path::display_path;
use crate::utils::terminal::{
    self, safe_eprintln, safe_print, safe_println, safe_writeln, Document,
};

/// Fetches content and outputs it in the specified format.
pub async fn run_read(
    id: &str,
    output: Option<&str>,
    format: &ContentFormat,
    api: &dyn AtlassianApi,
    instance_url: &str,
) -> Result<()> {
    let item = api.get_content(id).await?;
    render_content_item(&item, output, format, instance_url)
}

/// Renders an already-fetched [`ContentItem`] to the requested format and writes
/// it to `output` (or stdout).
///
/// Split out of [`run_read`] so callers that fetch through a Confluence-specific
/// path (e.g. a versioned read via `get_page_at_version`, which is not on the
/// shared [`AtlassianApi`] trait) can reuse identical rendering.
pub fn render_content_item(
    item: &ContentItem,
    output: Option<&str>,
    format: &ContentFormat,
    instance_url: &str,
) -> Result<()> {
    match format {
        ContentFormat::Adf => {
            let json = serde_json::to_string_pretty(
                item.body_adf.as_ref().unwrap_or(&serde_json::Value::Null),
            )
            .context("Failed to serialize ADF JSON")?;
            output_text(&json, Document::Json, output)?;
        }
        ContentFormat::Jfm => {
            let doc = content_item_to_document(item, instance_url)?;
            let rendered = doc.render()?;
            output_text(&rendered, Document::Text, output)?;

            if let Some(path) = output {
                safe_eprintln!("Saved to: {path}");
            }
        }
    }

    Ok(())
}

/// Fetches a JIRA issue with the given field selection and outputs it.
///
/// JIRA-specific path used when `--fields` or `--all-fields` is set. Calls
/// [`AtlassianClient::get_issue_with_fields`] directly rather than the
/// generic [`AtlassianApi`] trait, since `ContentItem` does not carry
/// custom field data.
pub async fn run_read_jira_with_fields(
    key: &str,
    output: Option<&str>,
    format: &ContentFormat,
    selection: FieldSelection,
    client: &AtlassianClient,
    instance_url: &str,
) -> Result<()> {
    let all_fields = matches!(selection, FieldSelection::All);
    let issue = client.get_issue_with_fields(key, selection).await?;

    match format {
        ContentFormat::Adf => {
            output_text(&issue_fields_json(&issue)?, Document::Json, output)?;
        }
        ContentFormat::Jfm => {
            let by_id = ids_to_key_by(client, [&issue]).await;
            let doc = issue_to_jfm_document_keyed(&issue, instance_url, &by_id, all_fields)?;
            let rendered = doc.render()?;
            output_text(&rendered, Document::Text, output)?;

            if let Some(path) = output {
                safe_eprintln!("Saved to: {path}");
            }
        }
    }

    Ok(())
}

/// Renders the ADF output of an issue read with a field selection: a JSON
/// object of the description and each selected field, keyed by field ID.
///
/// Shared by `jira read --format adf --fields` and the MCP `jira_read` tool.
pub(crate) fn issue_fields_json(issue: &JiraIssue) -> Result<String> {
    serde_json::to_string_pretty(&issue_fields_value(issue))
        .context("Failed to serialize fields as JSON")
}

/// The JSON object [`issue_fields_json`] renders.
pub(crate) fn issue_fields_value(issue: &JiraIssue) -> serde_json::Value {
    let mut fields = serde_json::Map::new();
    if let Some(desc) = &issue.description_adf {
        fields.insert("description".to_string(), desc.clone());
    }
    for cf in &issue.custom_fields {
        fields.insert(cf.id.clone(), cf.value.clone());
    }
    serde_json::Value::Object(fields)
}

/// Parses input content and converts it to ADF, returning the raw document
/// and the title. Validation is intentionally *not* performed here —
/// callers must wrap the result in [`ValidatedAdfDocument::try_new`] before
/// sending. The dry-run path bypasses that wrapping so it can show the
/// converted ADF *and* a violation diagnosis from [`print_dry_run`].
/// The third tuple element is the JFM markdown body the ADF was converted from
/// (`Some` for JFM input, `None` for ADF input), so callers can report a
/// validation failure's 1-based `line:column` in that source (issue #1087).
pub fn prepare_write(
    file: Option<&str>,
    format: &ContentFormat,
) -> Result<(AdfDocument, String, Option<String>)> {
    let input = read_input(file)?;

    match format {
        ContentFormat::Jfm => {
            let doc = JfmDocument::parse(&input)?;
            let adf = markdown_to_adf(&doc.body)?;
            let title = doc.frontmatter.title().to_string();
            Ok((adf, title, Some(doc.body)))
        }
        ContentFormat::Adf => {
            let adf = AdfDocument::from_json_str(&input)?;
            Ok((adf, String::new(), None))
        }
    }
}

/// Prints a dry-run summary without making any API calls.
///
/// Runs the ADF schema validator over `adf` after printing the JSON output and
/// reports any violations. Returns an error if violations are found, so the
/// process exits non-zero — useful as a CI pre-flight check.
///
/// Takes a raw [`AdfDocument`] (not [`ValidatedAdfDocument`]) so callers on
/// the dry-run path can show the ADF *and* the violation diagnosis even when
/// the document would otherwise be rejected by [`ValidatedAdfDocument::try_new`].
pub fn print_dry_run(
    id: &str,
    adf: &AdfDocument,
    title: &str,
    status: Option<&str>,
    message: Option<&str>,
    source: Option<&str>,
) -> Result<()> {
    safe_println!("Dry run for {id}:");
    if !title.is_empty() {
        safe_println!("  Title: {}", terminal::line(title));
    }
    if let Some(status) = status {
        safe_println!("  Status: {status}");
    }
    print_version_message(message);
    print_adf_and_validation(adf, source)
}

/// Prints, under a write's title and status, the message of the version it
/// makes, if it has one.
pub fn print_version_message(message: Option<&str>) {
    if let Some(message) = message {
        safe_println!("  Version message: {}", terminal::line(message));
    }
}

/// Prints `adf` as a write would send it, and its validation result, failing
/// on any violation.
fn print_adf_and_validation(adf: &AdfDocument, source: Option<&str>) -> Result<()> {
    // A write fills in any missing task or decision `localId`
    // (issue rust-works/jiraiya#312).
    let mut adf = adf.clone();
    fill_missing_local_ids(&mut adf);
    let json = serde_json::to_string_pretty(&adf).context("Failed to serialize ADF")?;
    safe_println!("\nADF output:\n{}", terminal::json(&json));

    match validate_with_source(&adf, source) {
        Ok(()) => {
            println!("\nValidation: OK");
            Ok(())
        }
        Err(err) => {
            let count = err.violations.len();
            let noun = if count == 1 {
                "violation"
            } else {
                "violations"
            };
            safe_println!("\nValidation: {count} {noun}");
            // The enriched error carries per-violation ADF path, hint, and —
            // when `source` is `Some` — the offending run's line:column and a
            // text excerpt (issue #1087).
            safe_println!("{err}");
            Err(anyhow!("ADF validation failed: {count} {noun}"))
        }
    }
}

/// The values a dry run shows for `--set-field` and custom fields.
#[derive(Debug, Clone, Copy)]
pub enum FieldPreview<'a> {
    /// Resolved against the site and keyed by field ID: what would be sent.
    Resolved(&'a BTreeMap<String, serde_json::Value>),
    /// As given, because the site could not be read to check them.
    Unchecked {
        /// Values keyed by the field name or ID they were given for.
        scalars: &'a BTreeMap<String, serde_norway::Value>,
        /// Rich-text custom field sections of the document body.
        sections: &'a [CustomFieldSection],
    },
}

impl FieldPreview<'_> {
    /// What the previewed fields do to the issue description, if they set it:
    /// `will clear` for an empty value, otherwise `will overwrite`.
    ///
    /// A resolved preview names it by field ID. An unchecked one can only be
    /// matched by the spellings the resolver would accept for the system
    /// field, its ID `description` or its name `Description`.
    fn description_effect(&self) -> Option<&'static str> {
        match self {
            Self::Resolved(fields) => fields
                .get("description")
                .map(|value| description_effect(value.is_null())),
            Self::Unchecked { scalars, .. } => ["description", "Description"]
                .iter()
                .find_map(|name| scalars.get(*name))
                .map(|value| description_effect(value.is_null())),
        }
    }

    /// Renders the preview; empty when there are no fields.
    fn describe(&self) -> Result<String> {
        let mut out = String::new();
        match self {
            Self::Resolved(fields) => {
                if !fields.is_empty() {
                    out.push_str("Fields to send:\n");
                    let json = serde_json::to_string_pretty(fields)
                        .context("Failed to serialize fields")?;
                    out.push_str(&terminal::json(&json));
                    out.push('\n');
                }
            }
            Self::Unchecked { scalars, sections } => {
                if !scalars.is_empty() {
                    out.push_str("Field values (not validated):\n");
                    for (name, value) in *scalars {
                        let rendered = serde_norway::to_string(value)
                            .context("Failed to serialize scalar as YAML")?;
                        out.push_str(&format!("  {name}: {}\n", rendered.trim()));
                    }
                }
                if !sections.is_empty() {
                    out.push_str("Custom field sections (not validated):\n");
                    for section in *sections {
                        out.push_str(&format!("  - {} ({})\n", section.name, section.id));
                    }
                }
            }
        }
        Ok(out)
    }

    /// Prints the preview after a blank line, when there are fields.
    fn print(&self) -> Result<()> {
        let description = self.describe()?;
        if !description.is_empty() {
            safe_print!("\n{description}");
        }
        Ok(())
    }
}

/// Prints a dry-run summary for issue creation.
pub fn print_create_dry_run(
    project: &str,
    issue_type: &str,
    summary: Option<&str>,
    adf: Option<&ValidatedAdfDocument>,
    labels: &[String],
    fields: FieldPreview<'_>,
) -> Result<()> {
    println!("Dry run — would create issue:");
    safe_println!("  Project:    {project}");
    safe_println!("  Type:       {issue_type}");
    match summary {
        Some(summary) => safe_println!("  Summary:    {}", terminal::line(summary)),
        None => println!("  Summary:    (set as a field)"),
    }
    if !labels.is_empty() {
        safe_println!("  Labels:     {}", terminal::line(&labels.join(", ")));
    }
    fields.print()?;
    match adf {
        Some(adf) => {
            let json = serde_json::to_string_pretty(adf).context("Failed to serialize ADF")?;
            safe_println!("\nADF body:\n{}", terminal::json(&json));
        }
        None => println!("\nADF body: none (the description is set as a field)"),
    }
    Ok(())
}

/// Asks whether to apply the changes just described, printing `Cancelled.` for
/// any answer but `y`. Fails when standard input holds no answer (see [`ask`]).
pub fn confirm_apply() -> Result<bool> {
    ask_on_terminal(APPLY_PROMPT)
}

/// The question a write asks before it is sent.
const APPLY_PROMPT: &str = "\nApply changes? [y/N] ";

/// Asks `prompt` on the terminal.
pub(crate) fn ask_on_terminal(prompt: &str) -> Result<bool> {
    ask(prompt, &mut io::stdin().lock(), &mut io::stdout())
}

/// The question before a write to `container` (`PROJ-1`, `page 12345`) for
/// which `uploaded` images were just uploaded: it says that they stay, since a
/// no stops the write and not the upload.
pub(crate) fn apply_prompt(uploaded: usize, container: &str) -> String {
    if uploaded == 0 {
        return APPLY_PROMPT.to_string();
    }
    format!(
        "\n{uploaded} image(s) were already uploaded to {container} and will stay there if you \
         answer no.{APPLY_PROMPT}"
    )
}

/// Confirms and pushes content (description, title, and custom fields) to a
/// JIRA issue via [`AtlassianClient::update_issue_with_custom_fields`].
///
/// `description_adf` is `None` for assignee-only, reporter-only, or
/// fields-only updates that must not overwrite the existing description.
/// A description, given as that body or among `custom_fields`, is compared
/// with the issue's and left out when it says the same (issues
/// rust-works/jiraiya#544 and #650); when that leaves nothing, nothing is
/// sent. Goes direct to the client rather than through [`AtlassianApi`] since
/// the trait does not model custom fields.
pub async fn run_write_jira_with_resolved_fields(
    key: &str,
    description_adf: Option<&ValidatedAdfDocument>,
    title: &str,
    force: bool,
    custom_fields: &std::collections::BTreeMap<String, serde_json::Value>,
    client: &AtlassianClient,
) -> Result<()> {
    let mut custom_fields = custom_fields.clone();
    let description = match description_adf {
        Some(body) => {
            // Refused here as the write would be, rather than by the read.
            client.require_jira_cloud("Editing a Jira issue", ServerDcGap::RichText)?;
            let compared = DescriptionEffect::read(client, key, body).await;
            Some(compared.unwrap_or_else(|| DescriptionEffect::unread(body)))
        }
        None => compare_description_field(client, key, &mut custom_fields).await?,
    };
    check_field_values(client, key, &custom_fields).await?;
    let description_adf =
        description_adf.filter(|_| description.is_some_and(DescriptionEffect::sends));
    if description == Some(DescriptionEffect::Unchanged)
        && title.is_empty()
        && custom_fields.is_empty()
    {
        safe_println!("No writable changes for {key}; nothing was sent.");
        return Ok(());
    }

    if !force {
        safe_print!(
            "{}",
            describe_jira_fields_write(key, title, description, &custom_fields)
        );
        print_no_notify(client);
        if !confirm_apply()? {
            return Ok(());
        }
    }

    let title_ref = if title.is_empty() { None } else { Some(title) };

    client
        .update_issue_with_custom_fields(key, description_adf, title_ref, &custom_fields)
        .await?;
    safe_println!("Updated {key} successfully.");

    Ok(())
}

/// Says that the edit `client` is about to make asks for no notification,
/// when it does.
pub(crate) fn print_no_notify(client: &AtlassianClient) {
    if client.suppresses_edit_notifications() {
        safe_println!("{NO_NOTIFY_LINE}");
    }
}

/// What a write does to a description it sets: clears it when the value is
/// empty (null), otherwise overwrites it.
fn description_effect(clears: bool) -> &'static str {
    if clears {
        "will clear"
    } else {
        "will overwrite"
    }
}

/// Renders the confirmation summary of a JIRA write with resolved fields.
/// A description set through the fields (`--set-field`) gets the same line
/// as a body, rather than being counted among the custom fields. `compared`
/// is what the write does to the description, when that is known; without it
/// the description is as `custom_fields` set it.
fn describe_jira_fields_write(
    key: &str,
    title: &str,
    compared: Option<DescriptionEffect>,
    custom_fields: &std::collections::BTreeMap<String, serde_json::Value>,
) -> String {
    let mut out = format!("About to update {key}:\n");
    if !title.is_empty() {
        out.push_str(&format!("  Title: {}\n", terminal::line(title)));
    }
    let field_description = custom_fields.get("description");
    if let Some(effect) = compared {
        out.push_str(&format!("  Description: ({})\n", effect.label()));
    } else if let Some(value) = field_description {
        out.push_str(&format!(
            "  Description: ({})\n",
            description_effect(value.is_null())
        ));
    }
    let others = custom_fields.len() - usize::from(field_description.is_some());
    if others > 0 {
        out.push_str(&format!("  Custom fields: {others}\n"));
    }
    out
}

/// Prints the dry run of a JIRA write that carries no document: the
/// description, if one was given, and the fields the flags ask for.
///
/// `adf` of `None` indicates the description will not be updated. `compared`
/// is what the write would do with `adf`, when the issue was read to find out.
/// `assignee` / `reporter` of `None` indicate the field will not be updated;
/// `Some("")` indicates it will be cleared. Fails when the description does
/// not validate, as the write would.
pub fn print_jira_fields_dry_run(
    key: &str,
    adf: Option<&AdfDocument>,
    compared: Option<DescriptionEffect>,
    assignee: Option<&str>,
    reporter: Option<&str>,
    fields: FieldPreview<'_>,
) -> Result<()> {
    safe_print!(
        "{}",
        describe_jira_fields_dry_run(key, adf.is_some(), compared, assignee, reporter, fields)?
    );
    match adf {
        Some(adf) => print_adf_and_validation(adf, None),
        None => Ok(()),
    }
}

/// Renders the dry run of a JIRA write that carries no document, up to the
/// description body: the user fields, what happens to the description, and
/// the field preview.
///
/// A body (`has_body`) is shown in full after this text; it gets a line here
/// only when it was `compared` with the issue's description. Without a body,
/// the description is overwritten when the fields set it (issue #201) and
/// unchanged when they do not.
fn describe_jira_fields_dry_run(
    key: &str,
    has_body: bool,
    compared: Option<DescriptionEffect>,
    assignee: Option<&str>,
    reporter: Option<&str>,
    fields: FieldPreview<'_>,
) -> Result<String> {
    let mut out = format!("Dry run for {key}:\n");
    for (label, value) in [("Assignee", assignee), ("Reporter", reporter)] {
        if let Some(value) = value {
            let rendered = if value.is_empty() {
                "<unassign>"
            } else {
                value
            };
            out.push_str(&format!("  {label}: {rendered}\n"));
        }
    }
    if has_body {
        if let Some(effect) = compared {
            out.push_str(&format!("  Description: ({})\n", effect.label()));
        }
    } else {
        match fields.description_effect() {
            Some(effect) => out.push_str(&format!("  Description: ({effect}, from --set-field)\n")),
            None => out.push_str("  Description: (unchanged)\n"),
        }
    }
    let preview = fields.describe()?;
    if !preview.is_empty() {
        out.push('\n');
        out.push_str(&preview);
    }
    Ok(out)
}

/// Renders the field changes and description effect of a JIRA document write.
fn describe_jira_plan(plan: &FieldPlan) -> String {
    let mut out = String::new();
    let mut changes = plan.field_changes().peekable();
    if changes.peek().is_none() {
        out.push_str("Field changes: none\n");
    } else {
        out.push_str("Field changes:\n");
        for change in changes {
            out.push_str(&format!("  {}\n", terminal::line(&change.to_string())));
        }
    }
    out.push_str(&format!("Description: ({})\n", plan.description.label()));
    out
}

/// Reports what a document asked for that will not be written.
pub fn print_write_warnings(warnings: &[String]) {
    for warning in warnings {
        safe_eprintln!("warning: {warning}");
    }
}

/// [`print_write_warnings`] of those of `warnings` not among `shown`, which
/// have been printed already.
pub fn print_new_warnings(warnings: &[String], shown: &[String]) {
    for warning in warnings.iter().filter(|warning| !shown.contains(warning)) {
        safe_eprintln!("warning: {warning}");
    }
}

/// Prints the dry run of a JIRA document write: the planned field changes,
/// what happens to the description, and the converted description and its
/// validation result, which are shown even when it is not sent.
pub fn print_jira_document_dry_run(
    key: &str,
    plan: &FieldPlan,
    adf: &AdfDocument,
    source: &str,
) -> Result<()> {
    safe_println!("Dry run for {key}:\n");
    safe_print!("{}", describe_jira_plan(plan));
    print_write_warnings(&plan.warnings);
    print_adf_and_validation(adf, Some(source))
}

/// Confirms and pushes the description and planned fields of a JIRA document.
///
/// `description_adf` is the body to send, given exactly when
/// `plan.description` sends it.
pub async fn run_write_jira_document(
    key: &str,
    description_adf: Option<&ValidatedAdfDocument>,
    plan: &FieldPlan,
    force: bool,
    client: &AtlassianClient,
) -> Result<()> {
    run_write_jira_document_asking(
        key,
        description_adf,
        plan,
        force,
        client,
        None,
        confirm_apply,
    )
    .await
}

/// What a write reads again after its question.
pub(crate) struct Recheck<'a> {
    /// The issue the plan was made against.
    pub seen: &'a JiraIssue,
    /// The values the caller asked for by name, which are not compared.
    pub explicit: &'a std::collections::BTreeMap<String, serde_json::Value>,
    /// Warn of a change rather than refuse it.
    pub overwrite: bool,
}

impl Recheck<'_> {
    async fn run(&self, client: &AtlassianClient, key: &str, plan: &FieldPlan) -> Result<()> {
        let remedy = "run the write again";
        match check_still_as_seen(client, key, self.seen, plan, self.explicit, remedy).await {
            Err(err) if self.overwrite && err.is::<IssueChangedSinceRead>() => {
                safe_eprintln!(
                    "warning: writing over what changed in {key} while the question was open"
                );
                Ok(())
            }
            checked => checked,
        }
    }
}

/// [`run_write_jira_document`], putting the question before the write to
/// `confirm`. After a yes, the fields the write sends are read again, and one
/// that is no longer as `recheck` saw it has the write refused, or warned of.
pub(crate) async fn run_write_jira_document_asking(
    key: &str,
    description_adf: Option<&ValidatedAdfDocument>,
    plan: &FieldPlan,
    force: bool,
    client: &AtlassianClient,
    recheck: Option<Recheck<'_>>,
    confirm: impl FnOnce() -> Result<bool>,
) -> Result<()> {
    print_write_warnings(&plan.warnings);
    if description_adf.is_none() && plan.fields.is_empty() {
        safe_println!("No writable changes for {key}; nothing was sent.");
        return Ok(());
    }

    if !force {
        safe_println!("About to update {key}:");
        safe_print!("{}", describe_jira_plan(plan));
        print_no_notify(client);
        if !confirm()? {
            return Ok(());
        }
        if let Some(recheck) = recheck {
            recheck.run(client, key, plan).await?;
        }
    }

    client
        .update_issue_with_custom_fields(key, description_adf, None, &plan.fields)
        .await?;
    safe_println!("Updated {key} successfully.");
    for change in plan.changes.values() {
        safe_println!("  {}", terminal::line(&change.to_string()));
    }

    Ok(())
}

/// Prints the dry run of a JIRA document write when the issue cannot be read:
/// the values the document and flags ask for, without saying which of them
/// differ from the issue.
pub fn print_jira_offline_dry_run(
    key: &str,
    adf: &AdfDocument,
    document: &JiraDocument,
    assignee: Option<&str>,
    reporter: Option<&str>,
    overrides: &std::collections::BTreeMap<String, serde_norway::Value>,
) -> Result<()> {
    safe_println!("Dry run for {key}:");
    let frontmatter = serde_norway::to_string(&JfmFrontmatter::Jira(document.frontmatter.clone()))
        .context("Failed to serialize frontmatter")?;
    safe_println!("\nDocument frontmatter:\n{frontmatter}");
    for section in &document.sections {
        safe_println!("Custom field section: {} ({})", section.name, section.id);
    }
    for (flag, value) in [("--assignee", assignee), ("--reporter", reporter)] {
        if let Some(value) = value {
            safe_println!("{flag}: {value:?}");
        }
    }
    for (name, value) in overrides {
        let rendered =
            serde_norway::to_string(value).context("Failed to serialize scalar as YAML")?;
        safe_println!("--set-field {name}: {}", rendered.trim());
    }
    print_adf_and_validation(adf, Some(&document.body))
}

/// How an interactive edit embeds the images of what was typed.
#[derive(Clone, Copy)]
pub(crate) struct EditImages<'a> {
    /// Upload the images a local path names, relative to the directory of the
    /// file being edited, and embed them.
    pub upload_images: bool,
    /// Asked before anything is uploaded.
    pub approve: ApproveUploads<'a>,
}

/// The frontmatter of the edited document `edited`, and its body. Only the
/// body's images are embedded: the frontmatter gives the title and field
/// values, and names no image.
fn split_document(edited: &str) -> Result<(&str, &str)> {
    let (_, body) = split_delimited(edited)?;
    Ok(edited.split_at(edited.len() - body.len()))
}

/// Interactive fetch-edit-push cycle for Confluence page or blog post `id`,
/// as `content_type` says. Applies the title and body, writing nothing when
/// neither changes, and rejects frontmatter changes a write cannot make. When
/// the ID is the other type's, the error names the command that edits it.
/// The write stores `message` with the version it makes. `attachment:`
/// references of a changed body are embedded, and with `upload_images` its
/// local images are uploaded and embedded.
pub async fn run_edit(
    confluence: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    message: Option<String>,
    instance_url: &str,
    upload_images: bool,
) -> Result<()> {
    safe_println!("Fetching {id}...");
    let api = confluence
        .content(content_type)
        .with_version_message(message);
    let item = confluence
        .hint_content_type(api.get_content(id).await, content_type, id, EDIT_CLI)
        .await?;
    run_edit_with(
        id,
        &api,
        confluence,
        item,
        instance_url,
        &mut read_stdin_line,
        &mut open_editor,
        EditImages {
            upload_images,
            approve: &confirm_uploads,
        },
    )
    .await
}

/// [`run_edit`] of `item`, the content already read as `id`, with the
/// terminal injected.
#[allow(clippy::too_many_arguments)]
async fn run_edit_with(
    id: &str,
    api: &dyn AtlassianApi,
    confluence: &ConfluenceApi,
    item: ContentItem,
    instance_url: &str,
    read_line: &mut ReadLine<'_>,
    editor: &mut OpenEditor<'_>,
    images: EditImages<'_>,
) -> Result<()> {
    // Refuse a page that cannot be written before any work is put into it.
    if let ContentMetadata::Confluence {
        content_type,
        status,
        ..
    } = &item.metadata
    {
        PageStatus::of_content(*content_type, id, status.as_deref())?;
    }
    // Say now that a draft keeps no message, while the edit can still be
    // left. The write says it again of the draft it then reads.
    if let Some(warning) = draft_message_warning(api.version_message(), &item) {
        print_write_warnings(&[warning]);
    }

    // Convert to a JFM document
    let doc = content_item_to_document(&item, instance_url)?;
    let original_content = doc.render()?;

    // Let the user edit it, and push what they accept
    let item = &item;
    edit_and_apply(
        id,
        original_content,
        read_line,
        editor,
        |edited, file| async move {
            let edited = embed_page_edit(
                id,
                api,
                confluence,
                instance_url,
                item,
                edited,
                &file,
                images,
            )
            .await?;
            apply_page_edit(id, api, instance_url, item, &edited).await
        },
    )
    .await
}

/// `edited`, the document the editor returned in `file`, with the
/// `attachment:` references of its body embedded from the attachments of page
/// or blog post `id`, and with `--upload-images` its local images uploaded and
/// embedded. A body left as it was is not sent, so nothing is embedded in it.
///
/// Nothing is uploaded for an edit [`apply_page_edit`] would refuse for a
/// reason known by then.
#[allow(clippy::too_many_arguments)]
async fn embed_page_edit(
    id: &str,
    api: &dyn AtlassianApi,
    confluence: &ConfluenceApi,
    instance_url: &str,
    original: &ContentItem,
    edited: String,
    file: &Path,
    images: EditImages<'_>,
) -> Result<String> {
    if !has_embeddable_images(&edited, images.upload_images) {
        return Ok(edited);
    }
    let content = PageContent::from_document(&edited)?;
    if body_untouched(&content, original, instance_url)? {
        return Ok(edited);
    }
    let content_type = content_type_of(original);
    let store = ConfluenceAttachmentStore::new(confluence, id).of_type(content_type);
    let (head, body) = split_document(&edited)?;
    let left = LeftAsIs {
        held: AttachmentRefs::of_stored(original.body_adf.as_ref()),
        ..LeftAsIs::default()
    };
    let embedded = embed_body_over(
        &store,
        body.to_string(),
        Some(file),
        images.upload_images,
        false,
        Some(images.approve),
        &left,
        |preview| {
            let preview = format!("{head}{preview}");
            async move {
                let mode = PageEdit::Check(confluence);
                page_edit(id, api, instance_url, original, &preview, mode)
                    .await
                    .map(drop)
            }
        },
    )
    .await?;
    Ok(format!("{head}{}", embedded.markdown))
}

/// The type of the Confluence content `item`.
fn content_type_of(item: &ContentItem) -> ConfluenceContentType {
    match &item.metadata {
        ContentMetadata::Confluence {
            content_type: ConfluenceContentType::BlogPost,
            ..
        } => ConfluenceContentType::BlogPost,
        _ => ConfluenceContentType::Page,
    }
}

/// Whether `content`, the document the editor returned, leaves the body of
/// `original` as the editor was given it, or only respells it: such a body is
/// sent back as it was read, as converting it again could only lose detail.
fn body_untouched(
    content: &PageContent,
    original: &ContentItem,
    instance_url: &str,
) -> Result<bool> {
    let shown = content_item_to_document(original, instance_url)?.render()?;
    let shown = JfmDocument::parse(&shown)?;
    Ok(
        content.source.as_deref().map(str::trim_end) == Some(shown.body.trim_end())
            || only_respelt(&content.adf, &shown.body),
    )
}

/// Whether `edited`, the body of the document the editor returned, converts
/// to what `shown`, the markdown the editor was given, does: it was only
/// respelt.
///
/// The comparison is with the shown markdown, not the stored body, which
/// converting to JFM and back may not give again. What converting `shown`
/// warns about is dropped, as that markdown is not what is being written.
fn only_respelt(edited: &AdfDocument, shown: &str) -> bool {
    warnings::discard(|| markdown_to_adf(shown))
        .ok()
        .and_then(|shown| serde_json::to_value(shown).ok())
        .is_some_and(|shown| same_body(edited, &shown))
}

/// The warnings that `warned` gives of `edited`, the body of the document the
/// editor returned, and not of `shown`, the markdown the editor was given:
/// what has been typed since that is dropped or not read as it was meant.
fn new_warnings(edited: &str, shown: &str, warned: fn(&str) -> Vec<String>) -> Vec<String> {
    let shown = warned(shown);
    let mut new = warned(edited);
    new.retain(|warning| !shown.contains(warning));
    new
}

/// What converting `markdown` warns about, without reporting it.
fn conversion_warnings(markdown: &str) -> Vec<String> {
    warnings::probe(|| markdown_to_adf(markdown)).1
}

/// What converting `markdown`, the body of a page or blog post, and updating
/// it with the result warns about, without reporting it: what the conversion
/// loses and what Confluence will not store as asked.
fn page_body_warnings(markdown: &str) -> Vec<String> {
    let (adf, warned) = warnings::probe(|| markdown_to_adf(markdown));
    let stored = adf
        .into_iter()
        .flat_map(|adf| body_losses(&adf, LinkWrite::Update));
    warned.into_iter().chain(stored).collect()
}

/// `adf`, the body of a page or blog post as it was read, to be sent back.
fn body_as_read(adf: &serde_json::Value) -> Result<ValidatedAdfDocument> {
    Ok(ValidatedAdfDocument::try_new_over(
        serde_json::from_value(adf.clone()).context("Failed to parse ADF description")?,
        None,
        &AttachmentRefs::of_value(adf),
    )?)
}

/// Writes the page document the editor returned, checked against `original`,
/// the page the editor was given. Part of the edit is not applied when the
/// plan declines it, or when what was typed is dropped by the conversion or
/// will be changed by Confluence. An update sent without it answers
/// [`Applied::InPart`]. Nothing is sent when the edit changes neither the
/// title nor the body, and that is an error, so that the document is kept,
/// when part of it is not applied. So is an update that Confluence accepts
/// without making a new version.
async fn apply_page_edit(
    id: &str,
    api: &dyn AtlassianApi,
    instance_url: &str,
    original: &ContentItem,
    final_content: &str,
) -> Result<Applied> {
    let mode = PageEdit::Send;
    page_edit(id, api, instance_url, original, final_content, mode).await
}

/// What [`page_edit`] does with a document that passes its checks.
enum PageEdit<'a> {
    /// Writes it.
    Send,
    /// Writes nothing: the document holds stand-ins for images still to be
    /// uploaded. The API also checks a changed title, as the update would.
    Check(&'a ConfluenceApi),
}

/// [`apply_page_edit`], or only its checks.
async fn page_edit(
    id: &str,
    api: &dyn AtlassianApi,
    instance_url: &str,
    original: &ContentItem,
    final_content: &str,
    mode: PageEdit<'_>,
) -> Result<Applied> {
    use tracing::debug;

    let content = PageContent::from_document(final_content)?;
    debug!(
        "Converted to ADF with {} top-level nodes",
        content.adf.content.len()
    );
    if tracing::enabled!(tracing::Level::TRACE) {
        let adf_json = serde_json::to_string_pretty(&content.adf)
            .unwrap_or_else(|e| format!("<serialization error: {e}>"));
        tracing::trace!("ADF payload:\n{adf_json}");
    }
    let mut plan = plan_page_write(
        &content,
        id,
        original,
        instance_url,
        OnMismatch::Refuse(None),
        OnStaleVersion::Refuse(None),
    )?;
    // A body left as it was, or only respelt, is sent back as it was read.
    let shown = content_item_to_document(original, instance_url)?.render()?;
    let shown = JfmDocument::parse(&shown)?;
    let untouched = body_untouched(&content, original, instance_url)?;
    let content_type = content_type_of(original);
    // What was asked for and will not be in the content exists only in the
    // document (issues rust-works/jiraiya#597 and #616).
    let mut lost = std::mem::take(&mut plan.not_applied);
    let edited = content.source.as_deref().unwrap_or_default();
    lost.extend(new_warnings(edited, &shown.body, page_body_warnings));
    // With nothing to write, none of the checks of a write apply.
    if plan.unchanged || (untouched && plan.title.is_none()) {
        print_write_warnings(&plan.skipped_warnings);
        if !lost.is_empty() {
            bail!(
                "Nothing was written: the edit changes neither the title nor the body of \
                 {content_type} {id}, and not all of it can be applied: {}",
                lost.join("; ")
            );
        }
        safe_println!(
            "{}{}",
            unchanged_edit_message(content_type, id),
            unrecorded_message_note(api.version_message())
        );
        return Ok(Applied::Whole);
    }
    let mut validated = match &original.body_adf {
        Some(adf) if untouched => body_as_read(adf)?,
        _ => ValidatedAdfDocument::try_new_over(
            content.adf.clone(),
            content.source.as_deref(),
            &AttachmentRefs::of_stored(original.body_adf.as_ref()),
        )?,
    };
    // An edit has no flag to detach comments, unlink media or overwrite the
    // editor's draft: the document is kept, and can be written with one.
    let (hint, media_hint, draft_hint) = match content_type {
        ConfluenceContentType::BlogPost => (
            "quit and write the kept document with `jiraiya confluence blog write <ID> <FILE> --detach-comments`",
            "quit and write the kept document with `jiraiya confluence blog write <ID> <FILE> --unlink-media`",
            "quit and write the kept document with `jiraiya confluence blog write <ID> <FILE> --overwrite-editor-draft`",
        ),
        ConfluenceContentType::Page => (
            "quit and write the kept document with `jiraiya confluence write <ID> <FILE> --detach-comments`",
            "quit and write the kept document with `jiraiya confluence write <ID> <FILE> --unlink-media`",
            "quit and write the kept document with `jiraiya confluence write <ID> <FILE> --overwrite-editor-draft`",
        ),
    };
    let original_had_unknown = original
        .body_adf
        .as_ref()
        .filter(|value| !value.is_null())
        .and_then(|value| serde_json::from_value::<AdfDocument>(value.clone()).ok())
        .is_some_and(|doc| has_unknown_media(&doc));
    if !untouched && !original_had_unknown {
        check_unknown_media(
            &validated,
            BodyWrite::Document,
            content_type,
            id,
            OnUnknownMedia::Refuse(Some(media_hint)),
        )?;
    }
    // The content is read now, as a comment may have been added, or a draft
    // saved, during the edit. What the edit leaves as it was is kept as it is
    // now, so a draft is compared only in what the edit replaces.
    let replaced = Replaced {
        title: plan.title.is_some(),
        body: !untouched,
    };
    let current = reread_for_write(api, original, replaced).await?;
    // A body left as it was is sent as it is now, with the mark of any comment
    // added since, which makes no version.
    if let Some(adf) = current.body_adf.as_ref().filter(|_| untouched) {
        validated = body_as_read(adf)?;
    }
    // A body the edit replaces keeps the highlight of a comment added since
    // the editor was given it.
    let (kept_content, kept) = if untouched {
        (Cow::Borrowed(&content), KeptHighlights::default())
    } else {
        content.keeping_added_highlights(&current, instance_url)
    };
    if let Cow::Owned(ref content) = kept_content {
        validated = ValidatedAdfDocument::try_new_over(
            content.adf.clone(),
            content.source.as_deref(),
            &AttachmentRefs::of_stored(original.body_adf.as_ref()),
        )?;
    }
    plan.warnings.extend(kept.note());
    let on_unknown = if untouched && !original_had_unknown {
        OnUnknownMedia::Refuse(Some(
            "quit, read it again, and write what you read with `--unlink-media`",
        ))
    } else {
        OnUnknownMedia::Refuse(Some(media_hint))
    };
    let (media_warnings, rebuilt) = resolve_write_media(
        api,
        &current,
        &validated,
        BodyWrite::Document,
        content_type,
        id,
        on_unknown,
    )
    .await?;
    plan.warnings.extend(media_warnings);
    plan.warnings.extend(
        check_write_anchors_after(
            api,
            id,
            &current,
            &validated,
            OnDetach::Refuse(Some(hint)),
            &kept.unkept,
        )
        .await?,
    );
    plan.warnings.extend(
        check_write_draft(api, id, &current, OnEditorDraft::Refuse(Some(draft_hint))).await?,
    );

    if let PageEdit::Check(confluence) = mode {
        confluence
            .check_title_change(content_type, id, &current, plan.title.as_deref())
            .await?;
        return Ok(Applied::Whole);
    }

    plan.warnings
        .extend(draft_message_warning(api.version_message(), &current));
    print_write_warnings(&plan.warnings);
    let outcome = match &rebuilt {
        Some(rebuilt) => {
            api.update_rebuilt_content(
                id,
                &validated,
                rebuilt,
                plan.title.as_deref(),
                plan.base_version,
            )
            .await?
        }
        None => {
            api.update_content(id, &validated, plan.title.as_deref(), plan.base_version)
                .await?
        }
    };
    // The edit said something the content did not, and Confluence stored no
    // change: the document is the only copy of it.
    if let Some(version) = outcome.kept() {
        let mut refusal = no_new_version_message(content_type.noun(), id, version);
        let unrecorded = unrecorded_message_note(api.version_message());
        if !unrecorded.is_empty() {
            refusal.push('.');
            refusal.push_str(unrecorded);
        }
        bail!("{refusal}");
    }
    safe_println!("{}", written_message(content_type, id, outcome));
    Ok(Applied::without(lost))
}

/// Interactive fetch-edit-push cycle for a JIRA issue. Applies every writable
/// frontmatter field the user changed, and the description if the body now
/// says something else.
pub async fn run_jira_edit(
    key: &str,
    client: &AtlassianClient,
    instance_url: &str,
    upload_images: bool,
    overwrite_changed_fields: bool,
) -> Result<()> {
    safe_println!("Fetching {key}...");
    let issue = client.get_issue(key).await?;
    run_jira_edit_with(
        key,
        client,
        &issue,
        instance_url,
        &mut read_stdin_line,
        &mut open_editor,
        EditImages {
            upload_images,
            approve: &confirm_uploads,
        },
        overwrite_changed_fields,
    )
    .await
}

/// [`run_jira_edit`] of `issue`, the issue already read as `key`, with the
/// terminal injected.
#[allow(clippy::too_many_arguments)]
async fn run_jira_edit_with(
    key: &str,
    client: &AtlassianClient,
    issue: &JiraIssue,
    instance_url: &str,
    read_line: &mut ReadLine<'_>,
    editor: &mut OpenEditor<'_>,
    images: EditImages<'_>,
    overwrite_changed_fields: bool,
) -> Result<()> {
    let original_content = issue_to_jfm_document(issue, instance_url)?.render()?;

    let original = original_content.as_str();
    edit_and_apply(
        key,
        original_content.clone(),
        read_line,
        editor,
        |edited, file| async move {
            let edited = embed_jira_edit(
                key,
                client,
                issue,
                original,
                edited,
                &file,
                images,
                overwrite_changed_fields,
            )
            .await?;
            let mode = JiraEdit::Send;
            let overwrite = overwrite_changed_fields;
            jira_edit(key, client, issue, original, &edited, mode, overwrite).await
        },
    )
    .await
}

/// `edited`, the document the editor returned in `file`, with the
/// `attachment:` references of its description and custom field sections
/// embedded from the attachments of issue `key`, and with `--upload-images`
/// their local images uploaded and embedded.
///
/// Nothing is embedded in, or uploaded for, what [`jira_edit`] does not write:
/// a description or section left as it was, and the section of a field the
/// edit screen lacks. Nor is anything uploaded for an edit it would refuse for
/// a reason known by then.
#[allow(clippy::too_many_arguments)]
async fn embed_jira_edit(
    key: &str,
    client: &AtlassianClient,
    original: &JiraIssue,
    original_content: &str,
    edited: String,
    file: &Path,
    images: EditImages<'_>,
    overwrite_changed_fields: bool,
) -> Result<String> {
    if !has_embeddable_images(&edited, images.upload_images) {
        return Ok(edited);
    }
    let before = JiraDocument::parse(original_content)?;
    let after = JiraDocument::parse(&edited)?;
    let (head, body) = split_document(&edited)?;
    let sections = custom_section_ranges(body);
    let mut unwritten = Vec::new();
    if !sends_description(original, &before, &after)? {
        unwritten.push(0..sections.first().map_or(body.len(), |section| section.start));
    }
    if !has_embeddable_images_outside(body, images.upload_images, &unwritten) {
        return Ok(edited);
    }
    client.require_jira_cloud("Editing a Jira issue", ServerDcGap::RichText)?;
    // What the description, and any field the document gives, hold already may
    // be written back.
    let mut held = AttachmentRefs::of_stored(original.description_adf.as_ref());
    if after.has_custom_values() {
        let current = client
            .get_issue_with_fields(key, after.field_selection())
            .await?;
        for field in &current.custom_fields {
            held.add(AttachmentRefs::of_value(&field.value));
        }
        let none = std::collections::BTreeMap::new();
        let left = unwritten_sections(client, key, &after, &current, &none, true).await?;
        unwritten.extend(
            left.into_iter()
                .filter_map(|index| sections.get(index).cloned()),
        );
    }
    let store = JiraAttachmentStore::new(client, key);
    let left = LeftAsIs { held, unwritten };
    let embedded = embed_body_over(
        &store,
        body.to_string(),
        Some(file),
        images.upload_images,
        false,
        Some(images.approve),
        &left,
        |preview| {
            let preview = format!("{head}{preview}");
            async move {
                let mode = JiraEdit::Check;
                let overwrite = overwrite_changed_fields;
                jira_edit(
                    key,
                    client,
                    original,
                    original_content,
                    &preview,
                    mode,
                    overwrite,
                )
                .await
                .map(drop)
            }
        },
    )
    .await?;
    Ok(format!("{head}{}", embedded.markdown))
}

/// Whether the write of `after`, edited from `before`, sends the description of
/// `original`: a body left as it was, only respelt, or saying what the
/// description says is not sent.
fn sends_description(
    original: &JiraIssue,
    before: &JiraDocument,
    after: &JiraDocument,
) -> Result<bool> {
    if after.body.trim_end() == before.body.trim_end() {
        return Ok(false);
    }
    // The write converts the body again, and warns then.
    let adf = warnings::discard(|| markdown_to_adf(&after.body))?;
    Ok(!only_respelt(&adf, &before.body) && DescriptionEffect::of(original, &adf)?.sends())
}

/// [`jira_edit`] of a document nothing was embedded in, writing it.
#[cfg(test)]
async fn apply_jira_edit(
    key: &str,
    client: &AtlassianClient,
    original: &JiraIssue,
    original_content: &str,
    final_content: &str,
) -> Result<Applied> {
    let mode = JiraEdit::Send;
    jira_edit(
        key,
        client,
        original,
        original_content,
        final_content,
        mode,
        false,
    )
    .await
}

/// What [`jira_edit`] does with a document that passes its checks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum JiraEdit {
    /// Writes it.
    Send,
    /// Writes nothing: the document holds stand-ins for images still to be
    /// uploaded.
    Check,
}

/// Writes the difference between the document the editor was given and the one
/// it returned. Part of the edit is not applied when the plan declines it, or
/// when what was typed is dropped by the conversion. A write sent without it
/// answers [`Applied::InPart`]. Finding nothing to send is an error, so that
/// the document is kept, when part of the edit is not applied.
///
/// With [`JiraEdit::Check`] only the checks are made.
async fn jira_edit(
    key: &str,
    client: &AtlassianClient,
    original: &JiraIssue,
    original_content: &str,
    final_content: &str,
    mode: JiraEdit,
    overwrite_changed_fields: bool,
) -> Result<Applied> {
    let before = JiraDocument::parse(original_content)?;
    let after = JiraDocument::parse(final_content)?;

    // An untouched body is not sent: converting it back could only lose detail.
    // Nor is one only respelt, or edited into the description's own content,
    // as for `jira write`.
    let unchanged = after.body.trim_end() == before.body.trim_end();
    let (description, effect) = if unchanged {
        (None, DescriptionEffect::Unchanged)
    } else {
        let adf = markdown_to_adf(&after.body)?;
        let effect = if only_respelt(&adf, &before.body) {
            DescriptionEffect::Unchanged
        } else {
            DescriptionEffect::of(original, &adf)?
        };
        let stored = AttachmentRefs::of_stored(original.description_adf.as_ref());
        let validated = effect
            .sends()
            .then(|| ValidatedAdfDocument::try_new_over(adf, Some(&after.body), &stored))
            .transpose()?;
        if let Some(adf) = &validated {
            check_marks(adf)?;
        }
        (validated, effect)
    };

    // Compare with the issue as the user saw it, so that a change someone else
    // made while the editor was open is not reverted. Custom fields were not
    // part of that view, so any the user added are compared with the current ones.
    let mut baseline = original.clone();
    if after.has_custom_values() {
        baseline.custom_fields = client
            .get_issue_with_fields(key, after.field_selection())
            .await?
            .custom_fields;
    }

    let mut plan = plan_document_fields(
        client,
        key,
        &after,
        &baseline,
        &std::collections::BTreeMap::new(),
        &mut None,
    )
    .await?;
    plan.set_description(effect, original);

    // As for a page: what was asked for and will not be in the issue exists
    // only in the document (issues rust-works/jiraiya#597 and #616).
    let mut lost = std::mem::take(&mut plan.not_applied);
    lost.extend(new_warnings(&after.body, &before.body, conversion_warnings));
    if description.is_none() && plan.fields.is_empty() && !lost.is_empty() {
        print_write_warnings(&plan.warnings);
        bail!(
            "Nothing was written: the edit changes nothing in {key} that can be written, and not \
             all of it can be applied: {}",
            lost.join("; ")
        );
    }

    // The editor showed the standard fields alone.
    let unseen = custom_sent(&plan);
    let why = "the editor did not show it";
    warn_unchecked(&mut plan, &unseen, why);

    // The plan is against the issue as the editor showed it, so what it sends
    // must still be as it was then.
    if !overwrite_changed_fields {
        let remedy = "run `jira edit --overwrite-changed-fields` to write over it";
        let none = std::collections::BTreeMap::new();
        check_still_as_seen(client, key, &baseline, &plan, &none, remedy).await?;
    }

    if mode == JiraEdit::Check {
        check_new_parent(client, &original.key, &plan.fields).await?;
    } else {
        run_write_jira_document(key, description.as_ref(), &plan, true, client).await?;
    }
    Ok(Applied::without(lost))
}

/// Reads one menu answer. Stdin is not held locked between answers because
/// [`open_editor`] reads it too.
fn read_stdin_line(buffer: &mut String) -> io::Result<usize> {
    io::stdin().read_line(buffer)
}

/// Creates an authenticated Atlassian API client, returning the client and instance URL.
///
/// Resolves credentials from the process environment / `settings.json` via
/// [`auth::load_credentials`], then delegates to [`create_client_from`]. This
/// is the production entry point used by every command's `execute()`.
pub fn create_client() -> Result<(AtlassianClient, String)> {
    create_client_from(auth::load_credentials()?)
}

/// Builds an Atlassian API client from explicitly-provided credentials,
/// bypassing all environment / `settings.json` resolution.
///
/// This is the dependency-injection seam (issue #950): tests construct an
/// [`auth::AtlassianCredentials`] pointed at a mock server and feed it straight
/// in, so they never mutate the process-global `ATLASSIAN_*` env vars and can
/// run fully in parallel.
pub fn create_client_from(
    credentials: auth::AtlassianCredentials,
) -> Result<(AtlassianClient, String)> {
    let client = AtlassianClient::from_credentials(&credentials)?;
    let instance_url = client.instance_url().to_string();
    Ok((client, instance_url))
}

/// Writes a document to a file, as it is, or prints it to stdout
/// ([`terminal::print_document`]).
pub fn output_text(text: &str, document: Document, file: Option<&str>) -> Result<()> {
    match file {
        Some(path) => {
            fs::write(path, text).with_context(|| format!("Failed to write to {path}"))?;
        }
        None => terminal::print_document(text, document),
    }
    Ok(())
}

/// Reads input from a file path or stdin.
pub fn read_input(file: Option<&str>) -> Result<String> {
    match file {
        Some("-") | None => {
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .context("Failed to read from stdin")?;
            Ok(buf)
        }
        Some(path) => {
            fs::read_to_string(path).with_context(|| format!("Failed to read file: {path}"))
        }
    }
}

/// The help of `--no-notify` on the commands that edit an issue or a comment,
/// all of which also take `--upload-images`.
pub(crate) const NO_NOTIFY_UPLOAD_HELP: &str = "Asks Jira not to email the issue's watchers \
     about this edit (`notifyUsers=false`). Jira may email them all the same, or refuse the edit: \
     for an issue edit Atlassian documents that withholding the email needs Jira or project \
     administration. It does not cover the images `--upload-images` attaches, which are added \
     first, by requests of their own that Jira may email watchers about";

/// What a prompt or dry run says of an edit made with `--no-notify`.
pub(crate) const NO_NOTIFY_LINE: &str = "Notification: Jira will be asked not to email watchers \
     (--no-notify); it may email them all the same, or refuse the edit";

/// The help of `--upload-images` on the commands that write a JFM body.
pub(crate) const UPLOAD_IMAGES_HELP: &str = "Uploads the images a local path names in the JFM \
     body (e.g. `![shot](img/shot.png)`, relative to the input file's directory) as \
     attachments and embeds them, reusing an attachment of the same name and size. Only an \
     image file (by extension) inside the input file's directory is uploaded: an absolute \
     path, a symbolic link or a path leading out of it is refused. Without it local image \
     paths are sent as they are; `![alt](attachment:<id or filename>)` is embedded either way";

/// The help of `--upload-images` on the interactive edit commands.
pub(crate) const UPLOAD_IMAGES_EDIT_HELP: &str = "Uploads the images a local path names in the \
     edited body as attachments and embeds them, reusing an attachment of the same name and \
     size, after asking. A path is relative to the directory of the document being edited, which \
     `edit` prints: copy the image there first, as that directory is deleted with everything in \
     it when the session ends. Only an image file (by extension) inside it is uploaded. Without \
     it local image paths are sent as they are; `![alt](attachment:<id or filename>)` is \
     embedded either way";

/// Embeds the `attachment:` references (and, with `upload_images`, the local
/// images) of the JFM `input` read from `file` (`None` or `-` for stdin),
/// using the attachments of `store` ([`embed_body`]). Any warning, and a note
/// of what it uploads, is printed on stderr.
///
/// `check` makes the checks of the write on the body before anything is
/// uploaded, so that a write refused for a reason known by then uploads
/// nothing. `approve`, when set, lists the files and asks before uploading
/// them: a command that confirms its write passes [`confirm_uploads`] unless
/// `--force`, as the upload comes before that question.
pub(crate) async fn embed_input_images<S, F, Fut>(
    store: &S,
    input: String,
    file: Option<&str>,
    upload_images: bool,
    dry_run: bool,
    approve: Option<ApproveUploads<'_>>,
    check: F,
) -> Result<EmbeddedBody>
where
    S: AttachmentStore,
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    embed_body(
        store,
        input,
        file.map(Path::new),
        upload_images,
        dry_run,
        approve,
        check,
    )
    .await
}

/// Lists the local images about to be uploaded to `container` and asks on
/// the terminal whether to upload them.
pub(crate) fn confirm_uploads(container: &str, files: &[PathBuf]) -> Result<bool> {
    confirm_uploads_with(container, files, &mut io::stdin().lock(), &mut io::stdout())
}

/// [`confirm_uploads`], reading the answer from `reader` and writing to
/// `writer`. A path comes from the body, so it is shown on one line without
/// control characters.
fn confirm_uploads_with(
    container: &str,
    files: &[PathBuf],
    reader: &mut dyn io::BufRead,
    writer: &mut dyn Write,
) -> Result<bool> {
    safe_writeln!(
        writer,
        "About to upload {} local image(s) to {container}:",
        files.len()
    )?;
    for file in files {
        safe_writeln!(writer, "  {}", terminal::line(&display_path(file)))?;
    }
    ask("Upload them? [y/N] ", reader, writer)
}

/// What a message calls the input [`read_input`] reads for `file`.
pub fn input_name(file: Option<&str>) -> String {
    match file {
        Some("-") | None => "standard input".to_string(),
        Some(path) => format!("file {path}"),
    }
}

/// Opens a file in the user's editor.
fn open_editor(file: &std::path::Path) -> Result<()> {
    use std::env;
    use std::process::Command;

    let editor = if let Ok(e) = env::var("JIRAIYA_EDITOR").or_else(|_| env::var("EDITOR")) {
        e
    } else {
        print!("Neither JIRAIYA_EDITOR nor EDITOR is set. Enter editor command: ");
        io::stdout().flush().context("Failed to flush stdout")?;
        let mut input = String::new();
        io::stdin()
            .read_line(&mut input)
            .context("Failed to read user input")?;
        input.trim().to_string()
    };

    if editor.is_empty() {
        println!("No editor specified. Returning to menu.");
        return Ok(());
    }

    let (editor_cmd, args) = crate::cli::editor::parse_editor_command(&editor);

    let mut command = Command::new(editor_cmd);
    command.args(args);
    command.arg(file.to_string_lossy().as_ref());

    match command.status() {
        Ok(status) => {
            if status.success() {
                println!("Editor session completed.");
            } else {
                safe_println!("Editor exited with non-zero status: {:?}", status.code());
            }
        }
        Err(e) => {
            safe_println!("Failed to execute editor '{editor}': {e}");
        }
    }

    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::api::UpdateOutcome;
    use crate::atlassian::api::{ContentItem, ContentMetadata};
    use crate::atlassian::confluence_types::{CommentKind, ConfluenceComment};
    use crate::atlassian::editor_draft::EditorDraft;
    use crate::atlassian::error::AtlassianError;

    /// An API for an edit that embeds nothing, and so sends it no request.
    fn unused_confluence() -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new("http://127.0.0.1:9", "u@t.com", "t").unwrap())
    }

    /// The images of an edit without `--upload-images`.
    fn no_uploads() -> EditImages<'static> {
        EditImages {
            upload_images: false,
            approve: &|_, _| anyhow::bail!("Nothing is uploaded"),
        }
    }

    // ── apply_prompt ───────────────────────────────────────────────

    #[test]
    fn apply_prompt_says_that_uploaded_images_stay() {
        assert_eq!(apply_prompt(0, "PROJ-1"), "\nApply changes? [y/N] ");
        assert_eq!(
            apply_prompt(2, "PROJ-1"),
            "\n2 image(s) were already uploaded to PROJ-1 and will stay there if you answer no.\n\
             Apply changes? [y/N] "
        );
    }

    // ── confirm_uploads ────────────────────────────────────────────

    #[test]
    fn confirm_uploads_lists_the_files_on_one_line_each_and_reads_the_answer() {
        let files = vec![
            PathBuf::from("/work/img/a.png"),
            PathBuf::from("/work/b\u{1b}[2J\nc.png"),
        ];
        let mut out = Vec::new();
        let yes = confirm_uploads_with("PROJ-1", &files, &mut &b"y\n"[..], &mut out).unwrap();
        assert!(yes);
        let shown = String::from_utf8(out).unwrap();
        assert_eq!(
            shown,
            "About to upload 2 local image(s) to PROJ-1:\n  /work/img/a.png\n  \
             /work/b[2J c.png\nUpload them? [y/N] "
        );

        let mut out = Vec::new();
        assert!(!confirm_uploads_with("PROJ-1", &files, &mut &b"\n"[..], &mut out).unwrap());
    }

    #[test]
    fn confirm_uploads_shows_a_windows_canonical_path_without_its_prefix() {
        let files = vec![PathBuf::from(r"\\?\C:\work\img\a.png")];
        let mut out = Vec::new();
        confirm_uploads_with("PROJ-1", &files, &mut &b"n\n"[..], &mut out).unwrap();
        let shown = String::from_utf8(out).unwrap();
        assert!(shown.contains("\n  C:\\work\\img\\a.png\n"), "{shown}");
    }

    // ── Mock AtlassianApi ──────────────────────────────────────────

    struct MockApi {
        content: ContentItem,
        update_called: std::sync::Mutex<bool>,
        update_base_version: std::sync::Mutex<Option<u32>>,
        update_body: std::sync::Mutex<Option<serde_json::Value>>,
        /// The inline comments listed.
        inline_comments: Vec<ConfluenceComment>,
        /// The editor's draft of the content.
        editor_draft: Option<EditorDraft>,
        /// The version an update is answered as having kept.
        kept_version: Option<u32>,
        /// The message each update stores with its version.
        version_message: Option<String>,
        /// Storage XML returned by `get_storage_body`.
        storage_body: Option<String>,
        /// Rebuilt `<ri:attachment>` snippets passed to `update_rebuilt_content`.
        rebuilt_attachments: std::sync::Mutex<Option<Vec<String>>>,
    }

    impl MockApi {
        fn jira_issue(body_adf: Option<serde_json::Value>) -> Self {
            Self {
                content: ContentItem {
                    id: "PROJ-1".to_string(),
                    title: "Test Issue".to_string(),
                    body_adf,
                    metadata: ContentMetadata::Jira {
                        status: Some("Open".to_string()),
                        issue_type: Some("Bug".to_string()),
                        assignee: None,
                        assignee_account_id: None,
                        reporter: None,
                        reporter_account_id: None,
                        priority: None,
                        labels: vec![],
                        parent: None,
                    },
                },
                update_called: std::sync::Mutex::new(false),
                update_base_version: std::sync::Mutex::new(None),
                update_body: std::sync::Mutex::new(None),
                inline_comments: Vec::new(),
                editor_draft: None,
                kept_version: None,
                version_message: None,
                storage_body: None,
                rebuilt_attachments: std::sync::Mutex::new(None),
            }
        }

        fn confluence_page(body_adf: Option<serde_json::Value>) -> Self {
            Self {
                content: ContentItem {
                    id: "12345".to_string(),
                    title: "Test Page".to_string(),
                    body_adf,
                    metadata: ContentMetadata::Confluence {
                        content_type:
                            crate::atlassian::confluence_types::ConfluenceContentType::Page,
                        space_key: "ENG".to_string(),
                        status: Some("current".to_string()),
                        version: Some(1),
                        parent_id: None,
                        live_doc: false,
                    },
                },
                update_called: std::sync::Mutex::new(false),
                update_base_version: std::sync::Mutex::new(None),
                update_body: std::sync::Mutex::new(None),
                inline_comments: Vec::new(),
                editor_draft: None,
                kept_version: None,
                version_message: None,
                storage_body: None,
                rebuilt_attachments: std::sync::Mutex::new(None),
            }
        }

        fn was_update_called(&self) -> bool {
            *self.update_called.lock().unwrap()
        }
    }

    impl AtlassianApi for MockApi {
        fn version_message(&self) -> Option<&str> {
            self.version_message.as_deref()
        }

        fn get_content<'a>(
            &'a self,
            _id: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ContentItem>> + Send + 'a>>
        {
            Box::pin(async { Ok(self.content.clone()) })
        }

        fn update_content<'a>(
            &'a self,
            _id: &'a str,
            body_adf: &'a ValidatedAdfDocument,
            _title: Option<&'a str>,
            base_version: Option<u32>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<UpdateOutcome>> + Send + 'a>>
        {
            *self.update_body.lock().unwrap() = serde_json::to_value(body_adf).ok();
            *self.update_called.lock().unwrap() = true;
            *self.update_base_version.lock().unwrap() = base_version;
            Box::pin(async {
                Ok(self
                    .kept_version
                    .map_or(UpdateOutcome::Unreported, UpdateOutcome::KeptVersion))
            })
        }

        fn verify_auth<'a>(
            &'a self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String>> + Send + 'a>>
        {
            Box::pin(async { Ok("Test User".to_string()) })
        }

        fn backend_name(&self) -> &'static str {
            "mock"
        }

        fn get_inline_comments<'a>(
            &'a self,
            _id: &'a str,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Vec<ConfluenceComment>>> + Send + 'a>,
        > {
            Box::pin(async { Ok(self.inline_comments.clone()) })
        }

        fn get_editor_draft<'a>(
            &'a self,
            _id: &'a str,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Option<EditorDraft>>> + Send + 'a>,
        > {
            Box::pin(async { Ok(self.editor_draft.clone()) })
        }

        fn get_storage_body<'a>(
            &'a self,
            _id: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<String>>> + Send + 'a>>
        {
            Box::pin(async { Ok(self.storage_body.clone()) })
        }

        fn update_rebuilt_content<'a>(
            &'a self,
            _id: &'a str,
            body_adf: &'a ValidatedAdfDocument,
            rebuilt: &'a crate::atlassian::confluence_media::RebuiltMedia,
            _title: Option<&'a str>,
            base_version: Option<u32>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<UpdateOutcome>> + Send + 'a>>
        {
            *self.update_body.lock().unwrap() = serde_json::to_value(body_adf).ok();
            *self.update_called.lock().unwrap() = true;
            *self.update_base_version.lock().unwrap() = base_version;
            *self.rebuilt_attachments.lock().unwrap() = Some(rebuilt.attachments().to_vec());
            Box::pin(async {
                Ok(self
                    .kept_version
                    .map_or(UpdateOutcome::Unreported, UpdateOutcome::KeptVersion))
            })
        }
    }

    // ── output_text ────────────────────────────────────────────────

    #[test]
    fn output_text_to_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("output.txt");
        let path_str = file_path.to_str().unwrap();

        output_text("hello world", Document::Text, Some(path_str)).unwrap();

        let content = fs::read_to_string(&file_path).unwrap();
        assert_eq!(content, "hello world");
    }

    #[test]
    fn output_text_to_stdout() {
        assert!(output_text("test", Document::Text, None).is_ok());
    }

    #[test]
    fn output_text_overwrites_existing_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("output.txt");
        let path_str = file_path.to_str().unwrap();

        fs::write(&file_path, "old content").unwrap();
        output_text("new content", Document::Text, Some(path_str)).unwrap();

        let content = fs::read_to_string(&file_path).unwrap();
        assert_eq!(content, "new content");
    }

    #[test]
    fn output_text_invalid_path() {
        let result = output_text("data", Document::Text, Some("/nonexistent_dir/file.txt"));
        assert!(result.is_err());
    }

    // ── read_input ─────────────────────────────────────────────────

    #[test]
    fn read_input_from_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        let content = "---\ntype: jira\ninstance: https://org.atlassian.net\nkey: PROJ-1\nsummary: Test\n---\n\nBody\n";
        fs::write(&file_path, content).unwrap();

        let result = read_input(Some(file_path.to_str().unwrap())).unwrap();
        assert_eq!(result, content);
    }

    #[test]
    fn read_input_missing_file() {
        let result = read_input(Some("/nonexistent/file.md"));
        assert!(result.is_err());
    }

    // ── open_editor ────────────────────────────────────────────────

    #[test]
    fn open_editor_with_true_command() {
        // Serialise on the one canonical env mutex (issue #950) so this
        // `JIRAIYA_EDITOR` mutation can't race other env-touching tests.
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::env::set_var("JIRAIYA_EDITOR", "true");

        let temp_dir = tempfile::tempdir().unwrap();
        let file = temp_dir.path().join("test.md");
        fs::write(&file, "content").unwrap();

        let result = open_editor(&file);

        std::env::remove_var("JIRAIYA_EDITOR");

        assert!(result.is_ok());
    }

    #[test]
    fn open_editor_with_nonexistent_command() {
        // Serialise on the one canonical env mutex (issue #950).
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::env::set_var("JIRAIYA_EDITOR", "nonexistent_editor_binary_12345");

        let temp_dir = tempfile::tempdir().unwrap();
        let file = temp_dir.path().join("test.md");
        fs::write(&file, "content").unwrap();

        let result = open_editor(&file);

        std::env::remove_var("JIRAIYA_EDITOR");

        assert!(result.is_ok());
    }

    // ── prepare_write ──────────────────────────────────────────────

    #[test]
    fn prepare_write_jfm_format() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        let content = "---\ntype: jira\ninstance: https://org.atlassian.net\nkey: PROJ-1\nsummary: My Title\n---\n\nHello world\n";
        fs::write(&file_path, content).unwrap();

        let (adf, title, source) =
            prepare_write(Some(file_path.to_str().unwrap()), &ContentFormat::Jfm).unwrap();

        assert_eq!(title, "My Title");
        assert!(!adf.content.is_empty());
        // JFM input carries its body forward for line:column reporting.
        assert!(source.is_some_and(|s| s.contains("Hello world")));
    }

    #[test]
    fn prepare_write_adf_format() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.json");
        let adf_json = r#"{"version":1,"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Hello"}]}]}"#;
        fs::write(&file_path, adf_json).unwrap();

        let (adf, title, source) =
            prepare_write(Some(file_path.to_str().unwrap()), &ContentFormat::Adf).unwrap();

        assert!(title.is_empty());
        assert_eq!(adf.content.len(), 1);
        // ADF input has no JFM source, so there is no line:column to report.
        assert!(source.is_none());
    }

    #[test]
    fn prepare_write_invalid_adf_json() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("bad.json");
        fs::write(&file_path, "not json").unwrap();

        let result = prepare_write(Some(file_path.to_str().unwrap()), &ContentFormat::Adf);
        assert!(result.is_err());
    }

    #[test]
    fn prepare_write_null_adf_input_yields_empty_doc() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("null.json");
        fs::write(&file_path, "null").unwrap();

        let (adf, title, source) =
            prepare_write(Some(file_path.to_str().unwrap()), &ContentFormat::Adf).unwrap();

        assert_eq!(adf, AdfDocument::default());
        assert!(title.is_empty());
        assert!(source.is_none());
    }

    #[test]
    fn prepare_write_missing_file() {
        let result = prepare_write(Some("/nonexistent/file.md"), &ContentFormat::Jfm);
        assert!(result.is_err());
    }

    // Note: `prepare_write` deliberately returns the raw `AdfDocument`
    // without validating, so callers on the dry-run path can show the ADF
    // *and* a violation diagnosis from `print_dry_run` (issue #718, PR #739).
    // Validation of bad ADF on the actual send path is exercised by:
    //   * `ValidatedAdfDocument::try_new` unit tests in `adf_validated.rs`,
    //   * `print_dry_run_fails_on_schema_violation` (PR #739) for the
    //     dry-run path, and
    //   * `run_jira_*` / `add_comment_result` MCP tests for the API path.

    // ── print_dry_run ──────────────────────────────────────────────

    #[test]
    fn print_dry_run_with_title() {
        let adf = AdfDocument::default();
        let result = print_dry_run("PROJ-1", &adf, "My Title", None, None, None);
        assert!(result.is_ok());
    }

    #[test]
    fn print_dry_run_pluralises_violation_count() {
        let adf_json = r#"{
            "version": 1,
            "type": "doc",
            "content": [{
                "type": "panel",
                "attrs": { "panelType": "info" },
                "content": [
                    {
                        "type": "expand",
                        "attrs": { "title": "a" },
                        "content": [{
                            "type": "paragraph",
                            "content": [{ "type": "text", "text": "x" }]
                        }]
                    },
                    {
                        "type": "expand",
                        "attrs": { "title": "b" },
                        "content": [{
                            "type": "paragraph",
                            "content": [{ "type": "text", "text": "y" }]
                        }]
                    }
                ]
            }]
        }"#;
        let adf = AdfDocument::from_json_str(adf_json).unwrap();

        let result = print_dry_run("12345", &adf, "Title", None, None, None);
        assert!(result.is_err());
        let err = format!("{}", result.unwrap_err());
        // Two `expand` children inside a `panel` produce three violations:
        // one DisallowedChild per expand plus one Arity for the panel
        // (panel needs ≥1 valid block child; disallowed children don't
        // satisfy arity). The exact count is incidental — what this test
        // pins is the plural noun.
        assert!(err.contains("violations"), "got: {err}");
        assert!(!err.contains("1 violation,"), "expected plural, got: {err}");
    }

    #[test]
    fn print_dry_run_fails_on_schema_violation() {
        let adf_json = r#"{
            "version": 1,
            "type": "doc",
            "content": [{
                "type": "panel",
                "attrs": { "panelType": "info" },
                "content": [{
                    "type": "expand",
                    "attrs": { "title": "x" },
                    "content": [{
                        "type": "paragraph",
                        "content": [{ "type": "text", "text": "hi" }]
                    }]
                }]
            }]
        }"#;
        let adf = AdfDocument::from_json_str(adf_json).unwrap();

        let result = print_dry_run("12345", &adf, "Title", None, None, None);
        assert!(result.is_err());
        let err = format!("{}", result.unwrap_err());
        assert!(err.contains("ADF validation failed"), "got: {err}");
    }

    #[test]
    fn print_dry_run_without_title() {
        let adf = AdfDocument::default();
        let result = print_dry_run("PROJ-1", &adf, "", None, None, None);
        assert!(result.is_ok());
    }

    #[test]
    fn print_dry_run_fails_on_disallowed_mark() {
        // A mention takes no `strong` mark (issue rust-works/jiraiya#141).
        let adf_json = r#"{
            "version": 1,
            "type": "doc",
            "content": [{
                "type": "paragraph",
                "content": [
                    { "type": "mention", "attrs": { "id": "abc" }, "marks": [{"type": "strong"}] }
                ]
            }]
        }"#;
        let adf = AdfDocument::from_json_str(adf_json).unwrap();
        let result = print_dry_run("12345", &adf, "Title", None, None, None);
        assert!(result.is_err());
        let err = format!("{}", result.unwrap_err());
        assert!(
            err.contains("ADF validation failed"),
            "expected validation failure, got: {err}"
        );
    }

    #[test]
    fn print_dry_run_fails_on_invalid_attribute() {
        // Per #733: panelType: "purple" is not in the allowed enum.
        let adf_json = r#"{
            "version": 1,
            "type": "doc",
            "content": [{
                "type": "panel",
                "attrs": { "panelType": "purple" },
                "content": [{
                    "type": "paragraph",
                    "content": [{ "type": "text", "text": "x" }]
                }]
            }]
        }"#;
        let adf = AdfDocument::from_json_str(adf_json).unwrap();
        let result = print_dry_run("12345", &adf, "Title", None, None, None);
        assert!(result.is_err());
        let err = format!("{}", result.unwrap_err());
        assert!(
            err.contains("ADF validation failed"),
            "expected validation failure, got: {err}"
        );
    }

    // ── run_read ───────────────────────────────────────────────

    #[tokio::test]
    async fn run_read_jfm_to_stdout() {
        let adf_body = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Hello"}]}]
        });
        let api = MockApi::jira_issue(Some(adf_body));

        let result = run_read(
            "PROJ-1",
            None,
            &ContentFormat::Jfm,
            &api,
            "https://org.atlassian.net",
        )
        .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn run_read_adf_to_stdout() {
        let adf_body = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": []
        });
        let api = MockApi::jira_issue(Some(adf_body));

        let result = run_read(
            "PROJ-1",
            None,
            &ContentFormat::Adf,
            &api,
            "https://org.atlassian.net",
        )
        .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn run_read_adf_null_body() {
        let api = MockApi::jira_issue(None);

        let result = run_read(
            "PROJ-1",
            None,
            &ContentFormat::Adf,
            &api,
            "https://org.atlassian.net",
        )
        .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn run_read_jfm_to_file() {
        let adf_body = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Hello"}]}]
        });
        let api = MockApi::jira_issue(Some(adf_body));

        let temp_dir = tempfile::tempdir().unwrap();
        let out_path = temp_dir.path().join("out.md");

        let result = run_read(
            "PROJ-1",
            Some(out_path.to_str().unwrap()),
            &ContentFormat::Jfm,
            &api,
            "https://org.atlassian.net",
        )
        .await;
        assert!(result.is_ok());
        assert!(out_path.exists());
        let content = fs::read_to_string(&out_path).unwrap();
        assert!(content.contains("PROJ-1"));
    }

    /// A document saved from a read holds the site's characters, so writing it
    /// back changes nothing (rust-works/jiraiya#586).
    #[tokio::test]
    async fn a_saved_read_of_hostile_content_writes_back_unchanged() {
        let text = |text: &str| serde_json::json!({"type": "text", "text": text});
        let adf_body = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [
                {"type": "paragraph", "content": [text("a\u{1b}[2J\u{7}\0\u{7f}\u{9b}b")]},
                {"type": "paragraph", "content": [text("c\r\u{202e}\u{2066}\u{200f}d")]},
                {"type": "codeBlock", "content": [text("\u{1b}]0;title\u{7}")]}
            ]
        });
        let temp_dir = tempfile::tempdir().unwrap();

        for (format, name) in [
            (ContentFormat::Jfm, "out.md"),
            (ContentFormat::Adf, "out.json"),
        ] {
            let api = MockApi::jira_issue(Some(adf_body.clone()));
            let out_path = temp_dir.path().join(name);
            let out = out_path.to_str().unwrap();
            run_read(
                "PROJ-1",
                Some(out),
                &format,
                &api,
                "https://org.atlassian.net",
            )
            .await
            .unwrap();

            let (adf, _, _) = prepare_write(Some(out), &format).unwrap();
            assert_eq!(serde_json::to_value(&adf).unwrap(), adf_body, "{format:?}");
        }
    }

    #[tokio::test]
    async fn run_read_adf_to_file() {
        let adf_body = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": []
        });
        let api = MockApi::jira_issue(Some(adf_body));

        let temp_dir = tempfile::tempdir().unwrap();
        let out_path = temp_dir.path().join("out.json");

        let result = run_read(
            "PROJ-1",
            Some(out_path.to_str().unwrap()),
            &ContentFormat::Adf,
            &api,
            "https://org.atlassian.net",
        )
        .await;
        assert!(result.is_ok());
        assert!(out_path.exists());
    }

    #[tokio::test]
    async fn run_read_confluence_jfm() {
        let adf_body = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Page content"}]}]
        });
        let api = MockApi::confluence_page(Some(adf_body));

        let result = run_read(
            "12345",
            None,
            &ContentFormat::Jfm,
            &api,
            "https://org.atlassian.net",
        )
        .await;
        assert!(result.is_ok());
    }

    // ── print_create_dry_run ───────────────────────────────────────

    #[test]
    fn print_create_dry_run_with_labels() {
        let adf = ValidatedAdfDocument::empty();
        let labels = vec!["backend".to_string(), "urgent".to_string()];
        let result = print_create_dry_run(
            "PROJ",
            "Bug",
            Some("Fix login"),
            Some(&adf),
            &labels,
            FieldPreview::Resolved(&BTreeMap::new()),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn print_create_dry_run_without_labels() {
        let result = print_create_dry_run(
            "PROJ",
            "Task",
            None,
            None,
            &[],
            FieldPreview::Resolved(&BTreeMap::new()),
        );
        assert!(result.is_ok());
    }

    // ── run_read_jira_with_fields ──────────────────────────────────

    async fn setup_jira_fields_mock() -> (wiremock::MockServer, AtlassianClient) {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/ACME-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "key": "ACME-1",
                    "fields": {
                        "summary": "Custom field issue",
                        "description": {
                            "type": "doc",
                            "version": 1,
                            "content": [{
                                "type": "paragraph",
                                "content": [{"type": "text", "text": "Main description"}]
                            }]
                        },
                        "status": {"name": "Open"},
                        "issuetype": {"name": "Bug"},
                        "assignee": null,
                        "priority": null,
                        "labels": [],
                        "customfield_10088": {
                            "type": "doc",
                            "version": 1,
                            "content": [{
                                "type": "paragraph",
                                "content": [{"type": "text", "text": "Criterion body"}]
                            }]
                        },
                        "customfield_10001": {"value": "Unplanned"}
                    },
                    "names": {
                        "customfield_10088": "Acceptance Criteria",
                        "customfield_10001": "Planned / Unplanned Work"
                    }
                })),
            )
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        (server, client)
    }

    #[tokio::test]
    async fn run_read_jira_with_fields_jfm_emits_scalars_and_sections() {
        let (_server, client) = setup_jira_fields_mock().await;
        let instance_url = client.instance_url().to_string();

        let temp_dir = tempfile::tempdir().unwrap();
        let out_path = temp_dir.path().join("issue.md");

        run_read_jira_with_fields(
            "ACME-1",
            Some(out_path.to_str().unwrap()),
            &ContentFormat::Jfm,
            FieldSelection::All,
            &client,
            &instance_url,
        )
        .await
        .unwrap();

        let rendered = fs::read_to_string(&out_path).unwrap();
        assert!(rendered.contains("key: ACME-1"));
        assert!(rendered.contains("custom_fields:"));
        assert!(rendered.contains("Planned / Unplanned Work"));
        assert!(rendered.contains("Unplanned"));
        assert!(rendered.contains("Main description"));
        assert!(rendered.contains("<!-- field: Acceptance Criteria (customfield_10088) -->"));
        assert!(rendered.contains("Criterion body"));
    }

    #[tokio::test]
    async fn run_read_jira_with_fields_adf_emits_field_map_json() {
        let (_server, client) = setup_jira_fields_mock().await;
        let instance_url = client.instance_url().to_string();

        let temp_dir = tempfile::tempdir().unwrap();
        let out_path = temp_dir.path().join("issue.json");

        run_read_jira_with_fields(
            "ACME-1",
            Some(out_path.to_str().unwrap()),
            &ContentFormat::Adf,
            FieldSelection::All,
            &client,
            &instance_url,
        )
        .await
        .unwrap();

        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&out_path).unwrap()).unwrap();
        assert_eq!(json["description"]["type"], "doc");
        assert_eq!(json["customfield_10088"]["type"], "doc");
        assert_eq!(json["customfield_10001"]["value"], "Unplanned");
    }

    #[tokio::test]
    async fn run_read_jira_with_fields_jfm_to_stdout() {
        let (server, client) = setup_jira_fields_mock().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/field"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"id": "customfield_10088", "name": "Acceptance Criteria", "custom": true}
                ])),
            )
            // Once to resolve the name given, once to tell whether a custom
            // field the document keys by name shares it (issue #729).
            .expect(2)
            .mount(&server)
            .await;
        let instance_url = client.instance_url().to_string();

        let result = run_read_jira_with_fields(
            "ACME-1",
            None,
            &ContentFormat::Jfm,
            FieldSelection::Named(vec!["Acceptance Criteria".to_string()]),
            &client,
            &instance_url,
        )
        .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn a_read_keys_by_id_a_custom_field_whose_name_the_site_gives_another() {
        // Issue #729: keyed by name, a create from the document could put the
        // value into `customfield_10002`, which this issue does not have.
        for (listed, key) in [
            (200, "customfield_10001"),
            // Unread, the name stays the key, and a warning says so.
            (500, "Planned / Unplanned Work"),
        ] {
            let (server, client) = setup_jira_fields_mock().await;
            let site: Vec<_> = ["customfield_10001", "customfield_10002"]
                .iter()
                .map(|id| serde_json::json!({"id": id, "name": "Planned / Unplanned Work", "custom": true}))
                .collect();
            wiremock::Mock::given(wiremock::matchers::path("/rest/api/3/field"))
                .respond_with(wiremock::ResponseTemplate::new(listed).set_body_json(site))
                .mount(&server)
                .await;
            let temp_dir = tempfile::tempdir().unwrap();
            let out_path = temp_dir.path().join("issue.md");

            let (result, warned) = crate::atlassian::warnings::collect(run_read_jira_with_fields(
                "ACME-1",
                Some(out_path.to_str().unwrap()),
                &ContentFormat::Jfm,
                FieldSelection::All,
                &client,
                "https://org.atlassian.net",
            ))
            .await;
            result.unwrap();

            let rendered = fs::read_to_string(&out_path).unwrap();
            assert!(
                rendered.contains(&format!("custom_fields:\n  {key}: Unplanned\n")),
                "{rendered}"
            );
            assert_eq!(warned.len(), usize::from(listed != 200), "{warned:?}");
            assert!(warned
                .iter()
                .all(|w| w.starts_with("the site's fields could not be read")));
        }
    }

    // ── run_write_jira_with_resolved_fields ────────────────────────

    #[tokio::test]
    async fn run_write_jira_with_resolved_fields_force_applies_payload() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/ACME-1"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {
                    "description": {"version": 1, "type": "doc", "content": []},
                    "summary": "New",
                    "customfield_10001": {"value": "Unplanned"}
                }
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let adf = ValidatedAdfDocument::empty();
        let mut custom = std::collections::BTreeMap::new();
        custom.insert(
            "customfield_10001".to_string(),
            serde_json::json!({"value": "Unplanned"}),
        );

        let result = run_write_jira_with_resolved_fields(
            "ACME-1",
            Some(&adf),
            "New",
            true,
            &custom,
            &client,
        )
        .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn run_write_jira_with_resolved_fields_empty_title_sends_no_summary() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/ACME-1"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {
                    "description": {"version": 1, "type": "doc", "content": []},
                    "customfield_10001": 42
                }
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let adf = ValidatedAdfDocument::empty();
        let mut custom = std::collections::BTreeMap::new();
        custom.insert("customfield_10001".to_string(), serde_json::json!(42));

        run_write_jira_with_resolved_fields("ACME-1", Some(&adf), "", true, &custom, &client)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_write_jira_with_resolved_fields_omits_description_when_none() {
        // A fields-only update passes `description_adf = None` so the existing
        // description is left untouched; only the custom field is sent.
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/ACME-2"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {
                    "customfield_10001": {"value": "Unplanned"}
                }
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let mut custom = std::collections::BTreeMap::new();
        custom.insert(
            "customfield_10001".to_string(),
            serde_json::json!({"value": "Unplanned"}),
        );
        run_write_jira_with_resolved_fields("ACME-2", None, "", true, &custom, &client)
            .await
            .unwrap();
    }

    fn scalar_values() -> BTreeMap<String, serde_norway::Value> {
        BTreeMap::from([(
            "Planned / Unplanned Work".to_string(),
            serde_norway::Value::String("Unplanned".to_string()),
        )])
    }

    #[test]
    fn field_preview_shows_resolved_values_by_field_id() {
        let fields = BTreeMap::from([(
            "customfield_10001".to_string(),
            serde_json::json!({ "value": "Unplanned" }),
        )]);
        let text = FieldPreview::Resolved(&fields).describe().unwrap();
        assert!(text.starts_with("Fields to send:\n"), "{text}");
        assert!(text.contains("customfield_10001"), "{text}");
        assert!(text.contains("\"value\": \"Unplanned\""), "{text}");
        assert!(!text.contains("not validated"), "{text}");
    }

    #[test]
    fn field_preview_says_unchecked_values_were_not_validated() {
        let sections = [CustomFieldSection {
            name: "Acceptance Criteria".to_string(),
            id: "customfield_10088".to_string(),
            body: "- item".to_string(),
        }];
        let text = FieldPreview::Unchecked {
            scalars: &scalar_values(),
            sections: &sections,
        }
        .describe()
        .unwrap();
        assert!(
            text.contains("Field values (not validated):\n  Planned / Unplanned Work: Unplanned")
        );
        assert!(text.contains("Custom field sections (not validated):"));
        assert!(text.contains("Acceptance Criteria (customfield_10088)"));
    }

    #[test]
    fn field_preview_without_fields_is_empty() {
        assert_eq!(
            FieldPreview::Resolved(&BTreeMap::new()).describe().unwrap(),
            ""
        );
        let unchecked = FieldPreview::Unchecked {
            scalars: &BTreeMap::new(),
            sections: &[],
        };
        assert_eq!(unchecked.describe().unwrap(), "");
    }

    #[test]
    fn print_jira_fields_dry_run_accepts_every_combination() {
        let adf = ValidatedAdfDocument::empty();
        let none = BTreeMap::new();
        for (body, assignee, reporter) in [
            (Some(&*adf), None, None),
            (None, Some("abc123"), None),
            (None, Some(""), None),
            (None, None, Some("rep123")),
            (None, None, Some("")),
        ] {
            let result = print_jira_fields_dry_run(
                "ACME-1",
                body,
                None,
                assignee,
                reporter,
                FieldPreview::Resolved(&none),
            );
            assert!(result.is_ok());
        }
    }

    #[test]
    fn print_jira_fields_dry_run_rejects_an_invalid_description() {
        let adf = AdfDocument::from_json_str(
            r#"{"version":1,"type":"doc","content":[{"type":"panel","attrs":{"panelType":"info"},"content":[{"type":"expand","attrs":{},"content":[{"type":"paragraph"}]}]}]}"#,
        )
        .unwrap();
        let err = print_jira_fields_dry_run(
            "ACME-1",
            Some(&adf),
            None,
            None,
            None,
            FieldPreview::Resolved(&BTreeMap::new()),
        )
        .unwrap_err();
        assert!(err.to_string().contains("ADF validation failed"), "{err}");
    }

    #[test]
    fn fields_dry_run_reports_a_set_field_description_as_overwritten() {
        // Issue #201: the line said "(unchanged)" above the description it sent.
        let fields = BTreeMap::from([(
            "description".to_string(),
            serde_json::json!({ "type": "doc", "version": 1, "content": [] }),
        )]);
        let text = describe_jira_fields_dry_run(
            "ACME-1",
            false,
            None,
            None,
            None,
            FieldPreview::Resolved(&fields),
        )
        .unwrap();
        assert!(
            text.starts_with(
                "Dry run for ACME-1:\n  Description: (will overwrite, from --set-field)\n\n\
                 Fields to send:\n"
            ),
            "{text}"
        );
        assert!(text.contains("\"description\""), "{text}");
        assert!(!text.contains("(unchanged)"), "{text}");
    }

    #[test]
    fn fields_dry_run_keeps_the_description_when_other_fields_are_set() {
        let fields = BTreeMap::from([(
            "customfield_10001".to_string(),
            serde_json::json!({ "value": "Unplanned" }),
        )]);
        let text = describe_jira_fields_dry_run(
            "ACME-1",
            false,
            None,
            Some("abc123"),
            Some(""),
            FieldPreview::Resolved(&fields),
        )
        .unwrap();
        assert!(
            text.starts_with(
                "Dry run for ACME-1:\n  Assignee: abc123\n  Reporter: <unassign>\n  \
                 Description: (unchanged)\n\nFields to send:\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn fields_dry_run_matches_an_unchecked_description_as_the_resolver_would() {
        /// The description line of an offline dry run of one `--set-field`.
        fn line(name: &str, value: serde_norway::Value) -> String {
            let scalars = BTreeMap::from([(name.to_string(), value)]);
            let text = describe_jira_fields_dry_run(
                "ACME-1",
                false,
                None,
                None,
                None,
                FieldPreview::Unchecked {
                    scalars: &scalars,
                    sections: &[],
                },
            )
            .unwrap();
            assert!(
                text.contains("\n\nField values (not validated):\n"),
                "{text}"
            );
            text.lines().nth(1).unwrap().to_string()
        }
        let text = || serde_norway::Value::String("new text".to_string());
        // The system field's ID and its name, as the resolver matches them.
        for name in ["description", "Description"] {
            assert_eq!(
                line(name, text()),
                "  Description: (will overwrite, from --set-field)",
                "{name}"
            );
            assert_eq!(
                line(name, serde_norway::Value::Null),
                "  Description: (will clear, from --set-field)",
                "{name}"
            );
        }
        // Spellings the resolver would reject, and other fields.
        for name in ["DESCRIPTION", "Planned / Unplanned Work"] {
            assert_eq!(line(name, text()), "  Description: (unchanged)", "{name}");
        }
    }

    #[test]
    fn fields_dry_run_says_what_a_compared_body_does() {
        for (compared, wanted) in [
            (
                Some(DescriptionEffect::Unchanged),
                "Dry run for ACME-1:\n  Description: (unchanged)\n",
            ),
            (
                Some(DescriptionEffect::Overwrite),
                "Dry run for ACME-1:\n  Description: (will overwrite)\n",
            ),
            (
                Some(DescriptionEffect::Clear),
                "Dry run for ACME-1:\n  Description: (will clear)\n",
            ),
            // The issue was not read, so nothing is claimed.
            (None, "Dry run for ACME-1:\n"),
        ] {
            let text = describe_jira_fields_dry_run(
                "ACME-1",
                true,
                compared,
                None,
                None,
                FieldPreview::Resolved(&BTreeMap::new()),
            )
            .unwrap();
            assert_eq!(text, wanted);
        }
    }

    #[test]
    fn fields_dry_run_reports_a_cleared_description() {
        let fields = BTreeMap::from([("description".to_string(), serde_json::Value::Null)]);
        let text = describe_jira_fields_dry_run(
            "ACME-1",
            false,
            None,
            None,
            None,
            FieldPreview::Resolved(&fields),
        )
        .unwrap();
        assert!(
            text.starts_with(
                "Dry run for ACME-1:\n  Description: (will clear, from --set-field)\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn fields_write_prompt_names_the_description_it_sets() {
        let doc = serde_json::json!({ "type": "doc", "version": 1, "content": [] });
        let flagged = serde_json::json!({ "value": "Unplanned" });
        let fields =
            |entries: &[(&str, &serde_json::Value)]| -> BTreeMap<String, serde_json::Value> {
                entries
                    .iter()
                    .map(|(id, value)| ((*id).to_string(), (*value).clone()))
                    .collect()
            };
        for (body, custom, wanted) in [
            (
                None,
                fields(&[("description", &doc)]),
                "About to update ACME-1:\n  Description: (will overwrite)\n",
            ),
            (
                None,
                fields(&[
                    ("description", &serde_json::Value::Null),
                    ("customfield_10001", &flagged),
                ]),
                "About to update ACME-1:\n  Description: (will clear)\n  Custom fields: 1\n",
            ),
            (
                None,
                fields(&[("customfield_10001", &flagged)]),
                "About to update ACME-1:\n  Custom fields: 1\n",
            ),
            (
                Some(DescriptionEffect::Overwrite),
                fields(&[]),
                "About to update ACME-1:\n  Description: (will overwrite)\n",
            ),
            (
                Some(DescriptionEffect::Clear),
                fields(&[]),
                "About to update ACME-1:\n  Description: (will clear)\n",
            ),
            (
                Some(DescriptionEffect::Unchanged),
                fields(&[("customfield_10001", &flagged)]),
                "About to update ACME-1:\n  Description: (unchanged)\n  Custom fields: 1\n",
            ),
        ] {
            assert_eq!(
                describe_jira_fields_write("ACME-1", "", body, &custom),
                wanted
            );
        }
        assert_eq!(
            describe_jira_fields_write("ACME-1", "New title", None, &BTreeMap::new()),
            "About to update ACME-1:\n  Title: New title\n"
        );
    }

    #[tokio::test]
    async fn run_read_jira_with_fields_propagates_client_errors() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/NOPE-1"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("not found"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let instance_url = client.instance_url().to_string();

        let err = run_read_jira_with_fields(
            "NOPE-1",
            None,
            &ContentFormat::Jfm,
            FieldSelection::All,
            &client,
            &instance_url,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    // ── jira edit (issue #14) ──────────────────────────────────────

    fn edit_issue() -> JiraIssue {
        JiraIssue {
            parent: None,
            key: "PROJ-1".to_string(),
            summary: "Title".to_string(),
            description_adf: Some(serde_json::json!({
                "version": 1,
                "type": "doc",
                "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Body"}]}]
            })),
            status: Some("To Do".to_string()),
            issue_type: Some("Task".to_string()),
            assignee: None,
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: Some("Medium".to_string()),
            labels: vec!["old".to_string()],
            custom_fields: Vec::new(),
        }
    }

    /// Answers a read of `issue` with what it holds, as an edit reads it again
    /// before writing. A mock mounted earlier answers first.
    async fn mount_as_held(server: &wiremock::MockServer, issue: &JiraIssue) {
        let named =
            |name: &Option<String>| name.as_ref().map(|name| serde_json::json!({"name": name}));
        let user = |id: &Option<String>, name: &Option<String>| {
            name.as_ref()
                .map(|name| serde_json::json!({"accountId": id, "displayName": name}))
        };
        let body = serde_json::json!({
            "key": issue.key,
            "fields": {
                "summary": issue.summary,
                "description": issue.description_adf,
                "status": named(&issue.status),
                "issuetype": named(&issue.issue_type),
                "priority": named(&issue.priority),
                "assignee": user(&issue.assignee_account_id, &issue.assignee),
                "reporter": user(&issue.reporter_account_id, &issue.reporter),
                "labels": issue.labels,
                "parent": issue.parent.as_ref().map(|key| serde_json::json!({"key": key})),
            }
        });
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/rest/api/3/issue/{}",
                issue.key
            )))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    /// Runs `apply_jira_edit` after replacing `from` with `to` in the document,
    /// returning the field payloads of any PUT.
    async fn edited(from: &str, to: &str) -> Vec<serde_json::Value> {
        edited_issue(&edit_issue(), &[(from, to)]).await
    }

    /// [`edited`] of `issue`, with each of `replacements` made.
    async fn edited_issue(
        issue: &JiraIssue,
        replacements: &[(&str, &str)],
    ) -> Vec<serde_json::Value> {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        crate::test_support::mount_project_priorities(&server, "PROJ", &["High", "Medium"]).await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let original = issue_to_jfm_document(issue, &server.uri())
            .unwrap()
            .render()
            .unwrap();
        let changed = replaced(&original, replacements);
        mount_as_held(&server, issue).await;
        apply_jira_edit("PROJ-1", &client, issue, &original, &changed)
            .await
            .unwrap();
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PUT)
            .map(|r| {
                let body: serde_json::Value = r.body_json().unwrap();
                body["fields"].clone()
            })
            .collect()
    }

    #[tokio::test]
    async fn jira_edit_sends_only_the_changed_field() {
        assert_eq!(
            edited("- old", "- new").await,
            [serde_json::json!({"labels": ["new"]})]
        );
        assert_eq!(
            edited("priority: Medium", "priority: High").await,
            [serde_json::json!({"priority": {"name": "High"}})]
        );
    }

    #[tokio::test]
    async fn jira_edit_sends_a_changed_body_alone() {
        let sent = edited("\nBody", "\nNew body").await;
        let names: Vec<_> = sent[0].as_object().unwrap().keys().collect();
        assert_eq!(names, ["description"]);
    }

    #[tokio::test]
    async fn jira_edit_of_the_body_into_the_same_content_sends_nothing() {
        // Issue #486: the text changed, but not what it says.
        let document = |body: &str| {
            JiraDocument::parse(&format!(
                "---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: T\n---\n{body}"
            ))
            .unwrap()
        };
        assert_ne!(document("\nBody\n").body, document("\n\nBody\n").body);
        let sent = edited("\nBody", "\n\nBody").await;
        assert!(sent.is_empty(), "{sent:?}");
    }

    /// `document` with each of `replacements` made, each of which must apply.
    fn replaced(document: &str, replacements: &[(&str, &str)]) -> String {
        replacements
            .iter()
            .fold(document.to_string(), |document, (from, to)| {
                assert!(document.contains(from), "{document}");
                document.replace(from, to)
            })
    }

    /// A body holding an attribute that conversion to JFM and back does not
    /// carry, so converting its markdown does not give it back: an id that is
    /// a number, where JFM reads only one that is a string.  (An attribute
    /// that JFM has no syntax for is written as JSON, which gives it back,
    /// rust-works/jiraiya#871.)
    fn body_jfm_does_not_carry() -> serde_json::Value {
        serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "attrs": {"localId": 7},
                "content": [{"type": "text", "text": "Body"}]}]})
    }

    #[tokio::test]
    async fn jira_edit_that_only_respells_a_body_jfm_does_not_carry_sends_nothing() {
        // Issue #539: the converted body differs from the description whatever
        // its markdown says, so it is compared with what the editor was given.
        let issue = JiraIssue {
            description_adf: Some(body_jfm_does_not_carry()),
            ..edit_issue()
        };
        let sent = edited_issue(&issue, &[("\nBody", "\n\nBody")]).await;
        assert!(sent.is_empty(), "{sent:?}");

        let respelt = [("\nBody", "\n\nBody"), ("- old", "- new")];
        assert_eq!(
            edited_issue(&issue, &respelt).await,
            [serde_json::json!({"labels": ["new"]})]
        );

        let sent = edited_issue(&issue, &[("\nBody", "\nNew body")]).await;
        assert!(sent[0]["description"].is_object(), "{sent:?}");
    }

    #[tokio::test]
    async fn jira_edit_refuses_a_description_with_a_mark_jira_refuses() {
        // Nothing is mounted: a request would fail with another error.
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let issue = edit_issue();
        let original = issue_to_jfm_document(&issue, &server.uri())
            .unwrap()
            .render()
            .unwrap();
        let changed = replaced(
            &original,
            &[(
                "\nBody",
                "\n:::panel{type=info}\nBody\n{fontSize=small}\n:::",
            )],
        );
        let err = apply_jira_edit("PROJ-1", &client, &issue, &original, &changed)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("`fontSize` on a `paragraph` in a `panel`"),
            "{err}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn jira_edit_refuses_a_changed_description_that_is_not_valid_adf() {
        // Nothing is mounted: a request would fail with another error.
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let issue = edit_issue();
        let original = issue_to_jfm_document(&issue, &server.uri())
            .unwrap()
            .render()
            .unwrap();
        // A heading may not be quoted.
        let changed = replaced(&original, &[("\nBody", "\n> # Body")]);
        let err = apply_jira_edit("PROJ-1", &client, &issue, &original, &changed)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("invalid ADF nesting"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn jira_plan_says_what_happens_to_the_description() {
        let issue = edit_issue();
        let mut plan = FieldPlan::default();
        assert_eq!(
            describe_jira_plan(&plan),
            "Field changes: none\nDescription: (unchanged)\n"
        );
        plan.set_description(DescriptionEffect::Overwrite, &issue);
        assert_eq!(
            describe_jira_plan(&plan),
            "Field changes: none\nDescription: (will overwrite)\n"
        );
        plan.set_description(DescriptionEffect::Clear, &issue);
        assert_eq!(
            describe_jira_plan(&plan),
            "Field changes: none\nDescription: (will clear)\n"
        );
    }

    /// Applies an edit of the mock Confluence page's document, with `from`
    /// replaced by `to`. Returns the result and whether an update was sent.
    async fn page_edit(from: &str, to: &str) -> (Result<Applied>, bool) {
        const SITE: &str = "https://example.atlassian.net";
        let api = MockApi::confluence_page(None);
        let original = content_item_to_document(&api.content, SITE)
            .unwrap()
            .render()
            .unwrap();
        assert!(original.contains(from), "{original}");
        let changed = original.replace(from, to);
        let result = apply_page_edit("12345", &api, SITE, &api.content, &changed).await;
        (result, api.was_update_called())
    }

    #[tokio::test]
    async fn confluence_edit_of_only_the_title_sends_the_body_as_read() {
        // An attribute that conversion to JFM and back does not carry.
        let body = serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "attrs": {"localId": 7},
                "content": [{"type": "text", "text": "body"}]}]});
        let api = MockApi::confluence_page(Some(body.clone()));
        let (result, _) =
            drive_page_edit(&api, "e\na\n", &[("title: Test Page", "title: Renamed")]).await;
        result.unwrap();
        assert_eq!(api.update_body.lock().unwrap().as_ref(), Some(&body));

        let api = MockApi::confluence_page(Some(body.clone()));
        let (result, _) = drive_page_edit(&api, "e\na\n", &[("\nbody", "\nchanged")]).await;
        result.unwrap();
        assert_eq!(
            api.update_body.lock().unwrap().as_ref().unwrap()["content"][0]["content"][0]["text"],
            "changed"
        );
    }

    #[test]
    fn comparing_with_the_shown_markdown_reports_none_of_its_warnings() {
        // An image title is dropped, with a warning.
        let shown = "![a](https://example.com/a.png \"title\")\n";
        let (adf, reported) = warnings::collect_sync(|| markdown_to_adf(shown).unwrap());
        assert!(!reported.is_empty());

        let (respelt, reported) = warnings::collect_sync(|| only_respelt(&adf, shown));
        assert!(respelt);
        assert!(reported.is_empty(), "{reported:?}");
    }

    /// A body with markdown that can be spelt more than one way, anchoring
    /// open inline comment 101.
    fn respellable() -> MockApi {
        let mut api = commented(ConfluenceContentType::Page);
        api.content.body_adf = Some(serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [
                {"type": "text", "text": "The "},
                {"type": "text", "text": "rollout plan", "marks": [{"type": "annotation",
                    "attrs": {"id": "a", "annotationType": "inlineComment"}}]},
                {"type": "text", "text": " is "},
                {"type": "text", "text": "final", "marks": [{"type": "strong"}]}]},
            {"type": "bulletList", "content": [{"type": "listItem", "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "one"}]}]}]}]}));
        api
    }

    /// The same document spelt another way.
    const RESPELT: &[(&str, &str)] = &[
        ("**final**", "__final__"),
        ("\n- one", "\n\n\n* one"),
        ("title: Test Page", "title: 'Test Page'"),
    ];

    /// Applies an edit of `original`, as the editor was given it, to `api`.
    async fn apply_edit(
        api: &MockApi,
        original: &ContentItem,
        replacements: &[(&str, &str)],
    ) -> Result<Applied> {
        const SITE: &str = "https://example.atlassian.net";
        let document = content_item_to_document(original, SITE)
            .unwrap()
            .render()
            .unwrap();
        let edited = replaced(&document, replacements);
        apply_page_edit("12345", api, SITE, original, &edited).await
    }

    #[tokio::test]
    async fn confluence_edit_that_only_respells_the_document_writes_nothing() {
        // Issue #539: the text changed, but neither the title nor the body.
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let mut api = respellable();
            if let ContentMetadata::Confluence {
                content_type: current,
                ..
            } = &mut api.content.metadata
            {
                *current = content_type;
            }
            apply_edit(&api, &api.content, RESPELT).await.unwrap();
            assert!(!api.was_update_called(), "{content_type}");
        }
    }

    #[tokio::test]
    async fn confluence_edit_that_writes_nothing_is_not_refused_for_the_editor_draft() {
        let mut api = respellable();
        api.editor_draft = Some(EditorDraft {
            live_doc: false,
            title: "Unpublished title".to_string(),
            body: None,
        });
        apply_edit(&api, &api.content, RESPELT).await.unwrap();
        assert!(!api.was_update_called());

        // A change is still refused.
        let err = apply_edit(&api, &api.content, &[("one", "two")])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Unpublished title"), "{err}");
        assert!(!api.was_update_called());
    }

    #[tokio::test]
    async fn confluence_edit_that_writes_nothing_is_no_version_conflict() {
        let mut api = respellable();
        let original = api.content.clone();
        // Someone published version 2 while the editor was open.
        api.content.metadata = ContentMetadata::Confluence {
            content_type: ConfluenceContentType::Page,
            space_key: "ENG".to_string(),
            status: Some("current".to_string()),
            version: Some(2),
            parent_id: None,
            live_doc: false,
        };
        apply_edit(&api, &original, RESPELT).await.unwrap();
        assert!(!api.was_update_called());
    }

    #[tokio::test]
    async fn confluence_edit_that_writes_nothing_is_not_refused_for_unknown_media() {
        let api = MockApi::confluence_page(Some(serde_json::json!({
            "version": 1, "type": "doc", "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "See"}]},
                {"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
                    {"type": "media", "attrs": {"type": "file", "id": "UNKNOWN_MEDIA_ID",
                        "collection": ""}}]}]})));
        apply_edit(&api, &api.content, &[("\nSee", "\n\nSee")])
            .await
            .unwrap();
        assert!(!api.was_update_called());
    }

    #[tokio::test]
    async fn confluence_edit_that_writes_nothing_leaves_a_body_jfm_does_not_carry_alone() {
        let api = MockApi::confluence_page(Some(body_jfm_does_not_carry()));
        for replacements in [
            // The body respelt, and only the frontmatter touched.
            [("\nBody", "\n\nBody")],
            [("space_key: ENG", "space_key: ENG\n# a note")],
            [("title: Test Page\n", "")],
        ] {
            apply_edit(&api, &api.content, &replacements).await.unwrap();
            assert!(!api.was_update_called(), "{replacements:?}");
        }
    }

    #[tokio::test]
    async fn confluence_edit_of_the_title_sends_a_respelt_body_as_read() {
        let body = body_jfm_does_not_carry();
        let api = MockApi::confluence_page(Some(body.clone()));
        let replacements = [
            ("title: Test Page", "title: Renamed"),
            ("\nBody", "\n\nBody"),
        ];
        apply_edit(&api, &api.content, &replacements).await.unwrap();
        assert_eq!(api.update_body.lock().unwrap().as_ref(), Some(&body));
    }

    #[tokio::test]
    async fn confluence_edit_back_to_the_stored_body_writes_nothing() {
        // The markdown the editor is given does not convert back to the stored
        // body; the edit spells it out as it is stored, which does.
        let body = body_jfm_does_not_carry();
        let api = MockApi::confluence_page(Some(body.clone()));
        let spelt_out = format!("\n```adf-unsupported\n{}\n```", body["content"][0]);
        apply_edit(&api, &api.content, &[("\nBody", &spelt_out)])
            .await
            .unwrap();
        assert!(!api.was_update_called());
    }

    #[tokio::test]
    async fn confluence_edit_that_writes_nothing_still_checks_the_frontmatter() {
        let api = respellable();
        let replacements = [("space_key: ENG", "space_key: OPS")];
        let err = apply_edit(&api, &api.content, &replacements)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("`space_key` is OPS"), "{err}");
        assert!(!api.was_update_called());
    }

    #[tokio::test]
    async fn confluence_edit_that_only_respells_the_document_sends_no_request() {
        // Nothing is mounted: a request would fail the edit.
        let server = wiremock::MockServer::start().await;
        let confluence =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "t").unwrap());
        let api = confluence.content(ConfluenceContentType::Page);
        let mut mock = respellable();
        mock.editor_draft = None;

        let mut input: &[u8] = b"e\na\n";
        let mut file = std::path::PathBuf::new();
        run_edit_with(
            "12345",
            &api,
            &confluence,
            mock.content,
            &server.uri(),
            &mut |line| io::BufRead::read_line(&mut input, line),
            &mut |path| {
                path.clone_into(&mut file);
                let content = fs::read_to_string(path)?;
                fs::write(path, replaced(&content, RESPELT))?;
                Ok(())
            },
            no_uploads(),
        )
        .await
        .unwrap();

        assert!(server.received_requests().await.unwrap().is_empty());
        // The session is over, as when nothing was edited.
        assert!(!file.exists());
    }

    #[tokio::test]
    async fn confluence_edit_refuses_a_trashed_page_before_editing() {
        let mut api = MockApi::confluence_page(None);
        if let ContentMetadata::Confluence { status, .. } = &mut api.content.metadata {
            *status = Some("trashed".to_string());
        }
        let (result, _) = drive_page_edit(&api, "", &[]).await;
        let err = result.unwrap_err();
        assert!(err.to_string().contains("is trashed"), "{err}");
        assert!(!api.was_update_called());
    }

    /// The mock page, as a blog post.
    fn mock_blog_post(status: &str) -> MockApi {
        let mut api = MockApi::confluence_page(None);
        if let ContentMetadata::Confluence {
            content_type,
            status: current,
            ..
        } = &mut api.content.metadata
        {
            *content_type = crate::atlassian::confluence_types::ConfluenceContentType::BlogPost;
            *current = Some(status.to_string());
        }
        api
    }

    #[tokio::test]
    async fn blog_edit_refuses_a_trashed_blog_post_by_name() {
        let api = mock_blog_post("trashed");
        let (result, _) = drive_page_edit(&api, "", &[]).await;
        let err = result.unwrap_err();
        assert!(
            err.to_string().starts_with("Blog post 12345 is trashed"),
            "{err}"
        );
        assert!(!api.was_update_called());
    }

    #[tokio::test]
    async fn blog_edit_writes_the_blog_posts_document_back() {
        let api = mock_blog_post("current");
        let (result, _) =
            drive_page_edit(&api, "e\na\n", &[("title: Test Page", "title: Renamed")]).await;
        result.unwrap();
        assert!(api.was_update_called());
    }

    #[tokio::test]
    async fn edit_reads_the_content_as_its_type_and_refuses_a_trashed_one() {
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let server = wiremock::MockServer::start().await;
            crate::test_support::mount_content_in(&server, content_type, "trashed").await;
            let api =
                ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "t").unwrap());
            // It fails before the terminal is used.
            let err = run_edit(&api, content_type, "777", None, &server.uri(), false)
                .await
                .unwrap_err();
            assert!(
                err.to_string()
                    .starts_with(&format!("{} 777 is trashed", content_type.capitalized())),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn edit_of_the_other_content_types_id_names_the_command_that_edits_it() {
        use crate::test_support::{
            assert_other_type_probed, mount_read_as_the_other_type, other_type_hint,
        };
        for asked in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let server = wiremock::MockServer::start().await;
            mount_read_as_the_other_type(&server, "777", asked).await;
            let api =
                ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "t").unwrap());
            // It fails before the terminal is used.
            let err = run_edit(&api, asked, "777", None, &server.uri(), false)
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), other_type_hint("777", asked, EDIT_CLI));
            assert_other_type_probed(&server, "777", asked).await;
        }
    }

    /// Drives `confluence edit` of the mock page: the menu is answered with
    /// `input` and each use of the editor applies the next replacement.
    async fn drive_page_edit(
        api: &MockApi,
        input: &str,
        replacements: &[(&str, &str)],
    ) -> (Result<()>, std::path::PathBuf) {
        let mut input = input.as_bytes();
        let mut replacements = replacements.iter();
        let mut file = std::path::PathBuf::new();
        let confluence = unused_confluence();
        let result = run_edit_with(
            "12345",
            api,
            &confluence,
            api.content.clone(),
            "https://example.atlassian.net",
            &mut |line| io::BufRead::read_line(&mut input, line),
            &mut |path| {
                path.clone_into(&mut file);
                let (from, to) = replacements.next().expect("a replacement");
                let content = fs::read_to_string(path)?;
                assert!(content.contains(from), "{content}");
                fs::write(path, content.replace(from, to))?;
                Ok(())
            },
            no_uploads(),
        )
        .await;
        (result, file)
    }

    // ── an edit the conversion drops (issue rust-works/jiraiya#597) ──

    /// A body holding an image, which JFM can give a title that ADF has no
    /// place for.
    fn image_body() -> serde_json::Value {
        let adf = markdown_to_adf("Body\n\n![shot](https://example.com/a.png)\n").unwrap();
        serde_json::to_value(adf).unwrap()
    }

    /// Gives the image of [`image_body`] a title.
    const TITLE_IMAGE: (&str, &str) = ("a.png)", "a.png \"A caption\")");

    #[tokio::test]
    async fn confluence_edit_whose_only_change_is_dropped_keeps_the_file() {
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let mut api = MockApi::confluence_page(Some(image_body()));
            if let ContentMetadata::Confluence {
                content_type: current,
                ..
            } = &mut api.content.metadata
            {
                *current = content_type;
            }
            let (result, file) = drive_page_edit(&api, "e\na\nq\n", &[TITLE_IMAGE]).await;
            let err = result.unwrap_err().to_string();
            assert!(err.contains("were not applied"), "{err}");
            assert!(err.contains(&file.display().to_string()), "{err}");
            assert!(!api.was_update_called());
            assert!(fs::read_to_string(&file).unwrap().contains("A caption"));
            fs::remove_dir_all(file.parent().unwrap()).unwrap();
        }
    }

    #[tokio::test]
    async fn confluence_edit_says_why_a_dropped_change_wrote_nothing() {
        let api = MockApi::confluence_page(Some(image_body()));
        let err = apply_edit(&api, &api.content, &[TITLE_IMAGE])
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(
            message.starts_with(
                "Nothing was written: the edit changes neither the title nor the body of page \
                 12345, and not all of it can be applied: "
            ),
            "{message}"
        );
        assert!(message.contains("\"A caption\" is dropped"), "{message}");
        assert!(!api.was_update_called());
    }

    #[tokio::test]
    async fn confluence_edit_leaves_nothing_once_the_dropped_change_is_taken_out() {
        let api = MockApi::confluence_page(Some(image_body()));
        // The second edit takes the title out again, leaving a respelling.
        let (result, file) = drive_page_edit(
            &api,
            "e\na\ne\na\n",
            &[TITLE_IMAGE, ("a.png \"A caption\")", "a.png)\n\n")],
        )
        .await;
        result.unwrap();
        assert!(!api.was_update_called());
        assert!(!file.exists());
    }

    #[tokio::test]
    async fn confluence_edit_confluence_makes_no_version_for_keeps_the_file() {
        // Issue rust-works/jiraiya#596.
        let mut api = MockApi::confluence_page(None);
        api.kept_version = Some(1);
        let (result, file) =
            drive_page_edit(&api, "e\na\nq\n", &[("title: Test Page", "title: T")]).await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("were not applied"), "{err}");
        assert!(api.was_update_called());
        assert!(file.exists());
        fs::remove_dir_all(file.parent().unwrap()).unwrap();

        let err = apply_edit(&api, &api.content, &[("title: Test Page", "title: T")])
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Confluence accepted the update of page 12345 but made no new version: it is still at \
             version 1"
        );
    }

    #[test]
    fn only_a_warning_the_shown_markdown_does_not_give_is_new() {
        let titled = "![a](https://example.com/a.png \"one\")\n";
        let ((), reported) = warnings::collect_sync(|| {
            let new_warnings =
                |edited: &str, shown: &str| new_warnings(edited, shown, conversion_warnings);
            assert!(new_warnings(titled, titled).is_empty());
            assert!(new_warnings("Plain\n", titled).is_empty());
            assert_eq!(new_warnings(titled, "Plain\n").len(), 1);
            let both = format!("{titled}\n![b](https://example.com/b.png \"two\")\n");
            let new = new_warnings(&both, titled);
            assert!(new.len() == 1 && new[0].contains("two"), "{new:?}");
        });
        // Comparing says nothing itself.
        assert!(reported.is_empty(), "{reported:?}");
    }

    #[tokio::test]
    async fn jira_edit_whose_only_change_is_dropped_keeps_the_file() {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let issue = JiraIssue {
            description_adf: Some(image_body()),
            ..edit_issue()
        };
        let original = issue_to_jfm_document(&issue, &server.uri())
            .unwrap()
            .render()
            .unwrap();
        let mut input: &[u8] = b"e\na\nq\n";
        let mut file = std::path::PathBuf::new();
        let (issue, shown, client) = (&issue, original.as_str(), &client);
        let err =
            edit_and_apply(
                "PROJ-1",
                original.clone(),
                &mut |line| io::BufRead::read_line(&mut input, line),
                &mut |path| {
                    path.clone_into(&mut file);
                    fs::write(path, replaced(&original, &[TITLE_IMAGE]))?;
                    Ok(())
                },
                |edited, _| async move {
                    apply_jira_edit("PROJ-1", client, issue, shown, &edited).await
                },
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains(&file.display().to_string()), "{err}");
        assert!(fs::read_to_string(&file).unwrap().contains("A caption"));
        assert!(server.received_requests().await.unwrap().is_empty());
        fs::remove_dir_all(file.parent().unwrap()).unwrap();

        let changed = replaced(shown, &[TITLE_IMAGE]);
        let err = apply_jira_edit("PROJ-1", client, issue, shown, &changed)
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(
            message.starts_with(
                "Nothing was written: the edit changes nothing in PROJ-1 that can be written, and \
                 not all of it can be applied: "
            ),
            "{message}"
        );
    }

    // ── an edit applied only in part (issue rust-works/jiraiya#616) ──

    /// What a driven `jira edit` session did.
    struct JiraRun {
        result: Result<()>,
        /// The session's document, if it was kept.
        kept: Option<String>,
        /// The session's file.
        file: std::path::PathBuf,
        /// The field payloads of the updates sent.
        sent: Vec<serde_json::Value>,
    }

    impl JiraRun {
        /// The error of a session that wrote only part of the edit, and kept
        /// the document.
        fn applied_in_part(&self) -> String {
            let message = self.result.as_ref().unwrap_err().to_string();
            assert!(
                message.starts_with("Only part of the edit was applied: "),
                "{message}"
            );
            assert!(
                message.contains(&self.file.display().to_string()),
                "{message}"
            );
            assert!(self.kept.is_some());
            message
        }

        /// The error of a session that wrote nothing, was quit, and kept the
        /// document.
        fn not_applied(&self) {
            let message = self.result.as_ref().unwrap_err().to_string();
            assert!(message.contains("were not applied"), "{message}");
            assert!(
                message.contains(&self.file.display().to_string()),
                "{message}"
            );
            assert!(self.kept.is_some());
            assert!(self.sent.is_empty(), "{:?}", self.sent);
        }
    }

    /// Drives `jira edit` of `issue`: the document is edited with `edit`,
    /// accepted, and the session quit if the menu returns. `server` answers
    /// the requests.
    async fn drive_jira_edit(
        server: &wiremock::MockServer,
        issue: &JiraIssue,
        edit: impl Fn(&str) -> String + Send + Sync,
    ) -> JiraRun {
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(server)
            .await;
        mount_as_held(server, issue).await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let mut input: &[u8] = b"e\na\nq\n";
        let mut file = std::path::PathBuf::new();
        let result = run_jira_edit_with(
            "PROJ-1",
            &client,
            issue,
            &server.uri(),
            &mut |line| io::BufRead::read_line(&mut input, line),
            &mut |path| {
                path.clone_into(&mut file);
                let document = fs::read_to_string(path)?;
                fs::write(path, edit(&document))?;
                Ok(())
            },
            no_uploads(),
            false,
        )
        .await;
        let kept = fs::read_to_string(&file).ok();
        if kept.is_some() {
            fs::remove_dir_all(file.parent().unwrap()).unwrap();
        }
        let sent = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PUT)
            .map(|r| r.body_json::<serde_json::Value>().unwrap()["fields"].clone())
            .collect();
        JiraRun {
            result,
            kept,
            file,
            sent,
        }
    }

    #[tokio::test]
    async fn jira_edit_keeps_the_file_when_the_field_changed_while_it_was_edited() {
        // Issue rust-works/jiraiya#1008.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "key": "PROJ-1",
                    "fields": {"summary": "Theirs", "labels": ["old"]}
                })),
            )
            .mount(&server)
            .await;
        let run = drive_jira_edit(&server, &edit_issue(), |document| {
            document.replace("summary: Title", "summary: Mine")
        })
        .await;
        assert!(run.result.is_err());
        assert!(run.kept.is_some());
        assert!(run.sent.is_empty());
    }

    #[tokio::test]
    async fn jira_edit_with_a_field_to_write_beside_a_dropped_change_keeps_the_file() {
        let issue = JiraIssue {
            description_adf: Some(image_body()),
            ..edit_issue()
        };
        let server = wiremock::MockServer::start().await;
        let run = drive_jira_edit(&server, &issue, |document| {
            replaced(document, &[TITLE_IMAGE, ("- old", "- new")])
        })
        .await;
        let message = run.applied_in_part();
        assert!(message.contains("\"A caption\" is dropped"), "{message}");
        assert_eq!(run.sent, [serde_json::json!({"labels": ["new"]})]);
        assert!(run.kept.unwrap().contains("A caption"));
    }

    #[tokio::test]
    async fn jira_edit_with_a_body_change_beside_a_dropped_change_keeps_the_file() {
        let issue = JiraIssue {
            description_adf: Some(image_body()),
            ..edit_issue()
        };
        let server = wiremock::MockServer::start().await;
        let run = drive_jira_edit(&server, &issue, |document| {
            replaced(document, &[TITLE_IMAGE, ("\nBody", "\nNew body")])
        })
        .await;
        run.applied_in_part();
        assert!(run.sent[0]["description"].is_object(), "{:?}", run.sent);
    }

    #[tokio::test]
    async fn jira_edit_applied_whole_leaves_nothing_behind() {
        let server = wiremock::MockServer::start().await;
        let run = drive_jira_edit(&server, &edit_issue(), |document| {
            replaced(document, &[("- old", "- new")])
        })
        .await;
        run.result.unwrap();
        assert_eq!(run.kept, None);
        assert_eq!(run.sent.len(), 1);
    }

    /// Edits of the document of [`edit_issue`] that the planner declines, and
    /// what it says of each.
    const DECLINED: [(&str, &str, &str); 6] = [
        ("summary: Title", "summary: ''", "`summary` cannot be empty"),
        ("status: To Do", "status: Done", "`status` is read-only"),
        (
            "status: To Do",
            "status: To Do\nproject: OTHER",
            "`project` is read-only",
        ),
        (
            "priority: Medium",
            "priority: ''",
            "`priority` cannot be cleared",
        ),
        (
            "issue_type: Task",
            "issue_type: ''",
            "`issue_type` cannot be cleared",
        ),
        (
            "status: To Do",
            "status: To Do\nreporter: Someone Else",
            "`reporter` is not looked up by name",
        ),
    ];

    #[tokio::test]
    async fn jira_edit_whose_only_change_is_declined_keeps_the_file() {
        for (from, to, said) in DECLINED {
            let server = wiremock::MockServer::start().await;
            let run = drive_jira_edit(&server, &edit_issue(), |document| {
                replaced(document, &[(from, to)])
            })
            .await;
            run.not_applied();

            let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
            let original = issue_to_jfm_document(&edit_issue(), &server.uri())
                .unwrap()
                .render()
                .unwrap();
            let changed = replaced(&original, &[(from, to)]);
            let message = apply_jira_edit("PROJ-1", &client, &edit_issue(), &original, &changed)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                message.starts_with(&format!(
                    "Nothing was written: the edit changes nothing in PROJ-1 that can be \
                     written, and not all of it can be applied: {said}"
                )),
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn jira_edit_with_a_field_to_write_beside_a_declined_one_keeps_the_file() {
        for (from, to, said) in DECLINED {
            let server = wiremock::MockServer::start().await;
            let run = drive_jira_edit(&server, &edit_issue(), |document| {
                replaced(document, &[("- old", "- new"), (from, to)])
            })
            .await;
            let message = run.applied_in_part();
            assert!(message.contains(said), "{message}");
            assert_eq!(run.sent, [serde_json::json!({"labels": ["new"]})]);
        }
    }

    #[tokio::test]
    async fn jira_edit_does_not_decline_a_line_left_as_a_padded_value_was_read() {
        let issue = JiraIssue {
            status: Some("To Do ".to_string()),
            reporter: Some("Rita Example ".to_string()),
            ..edit_issue()
        };
        let server = wiremock::MockServer::start().await;
        let run = drive_jira_edit(&server, &issue, |document| {
            replaced(document, &[("- old", "- new")])
        })
        .await;
        run.result.unwrap();
        assert_eq!(run.kept, None);
    }

    /// An issue whose rich-text custom field `Notes` holds [`image_body`],
    /// with the requests that reading it and its edit screen answer.
    async fn mount_notes(server: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "key": "PROJ-1",
                    "fields": {"summary": "Title", "labels": ["old"],
                        "customfield_1": image_body(), "customfield_2": image_body()},
                    "names": {"customfield_1": "Notes", "customfield_2": "Hidden"}
                })),
            )
            .mount(server)
            .await;
        let textarea = "com.atlassian.jira.plugin.system.customfieldtypes:textarea";
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/editmeta",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "fields": {"customfield_1": {"name": "Notes",
                        "schema": {"type": "string", "custom": textarea}}}
                })),
            )
            .mount(server)
            .await;
    }

    /// `document` with a body section for custom field `id`, named `name`.
    fn with_section(document: &str, name: &str, id: &str, body: &str) -> String {
        format!("{document}\n---\n<!-- field: {name} ({id}) -->\n\n{body}")
    }

    /// `document` with `Notes` given as a `custom_fields:` entry of `markdown`.
    fn with_entry(document: &str, markdown: &str) -> String {
        let entry = format!(
            "summary: Title\ncustom_fields:\n  Notes: {}\n",
            serde_json::json!(markdown)
        );
        replaced(document, &[("summary: Title\n", &entry)])
    }

    /// What [`image_body`] reads as, with a title typed on the image.
    const TITLED_NOTES: &str = "Body\n\n![shot](https://example.com/a.png \"Typed caption\")\n";

    #[tokio::test]
    async fn jira_edit_of_a_hand_added_value_with_a_dropped_addition_keeps_the_file() {
        for entry in [false, true] {
            let server = wiremock::MockServer::start().await;
            mount_notes(&server).await;
            let run = drive_jira_edit(&server, &edit_issue(), |document| {
                if entry {
                    with_entry(document, TITLED_NOTES)
                } else {
                    with_section(document, "Notes", "customfield_1", TITLED_NOTES)
                }
            })
            .await;
            // Only the caption was new, so the field is not sent (issue
            // rust-works/jiraiya#639).
            run.not_applied();
            let message = run.result.unwrap_err().to_string();
            assert!(message.contains("were not applied"), "{message}");
            assert!(run.kept.unwrap().contains("Typed caption"));
        }
    }

    #[tokio::test]
    async fn jira_edit_leaves_a_value_with_only_a_dropped_addition_out_of_a_write() {
        for entry in [false, true] {
            let server = wiremock::MockServer::start().await;
            mount_notes(&server).await;
            let run = drive_jira_edit(&server, &edit_issue(), |document| {
                let document = replaced(document, &[("- old", "- new")]);
                if entry {
                    with_entry(&document, TITLED_NOTES)
                } else {
                    with_section(&document, "Notes", "customfield_1", TITLED_NOTES)
                }
            })
            .await;
            let message = run.applied_in_part();
            assert!(
                message.contains("\"Typed caption\" is dropped"),
                "{message}"
            );
            assert_eq!(run.sent, [serde_json::json!({"labels": ["new"]})]);
        }
    }

    #[tokio::test]
    async fn jira_edit_of_an_emptied_status_or_reporter_keeps_the_file() {
        // Issue rust-works/jiraiya#639.
        let issue = JiraIssue {
            reporter: Some("Rita Example".to_string()),
            ..edit_issue()
        };
        for (line, emptied) in [
            ("status: To Do\n", "status:\n"),
            ("reporter: Rita Example\n", "reporter: ''\n"),
        ] {
            let server = wiremock::MockServer::start().await;
            let run = drive_jira_edit(&server, &issue, |document| {
                replaced(document, &[(line, emptied)])
            })
            .await;
            run.not_applied();

            let server = wiremock::MockServer::start().await;
            let run = drive_jira_edit(&server, &issue, |document| {
                replaced(document, &[(line, emptied), ("- old", "- new")])
            })
            .await;
            let message = run.applied_in_part();
            assert!(message.contains("stays"), "{message}");
            assert_eq!(run.sent, [serde_json::json!({"labels": ["new"]})]);
        }
    }

    #[tokio::test]
    async fn jira_edit_of_a_hand_added_value_written_whole_leaves_nothing_behind() {
        for entry in [false, true] {
            let server = wiremock::MockServer::start().await;
            mount_notes(&server).await;
            let run = drive_jira_edit(&server, &edit_issue(), |document| {
                let markdown = "Rewritten\n";
                if entry {
                    with_entry(document, markdown)
                } else {
                    with_section(document, "Notes", "customfield_1", markdown)
                }
            })
            .await;
            run.result.unwrap();
            assert_eq!(run.kept, None, "{entry}");
            assert_eq!(run.sent.len(), 1);
        }
    }

    #[tokio::test]
    async fn jira_edit_of_a_hand_added_value_that_cannot_be_written_keeps_the_file() {
        // The field `Hidden` holds a value and is not on the edit screen.
        let server = wiremock::MockServer::start().await;
        mount_notes(&server).await;
        let run = drive_jira_edit(&server, &edit_issue(), |document| {
            with_section(document, "Hidden", "customfield_2", "Typed\n")
        })
        .await;
        run.not_applied();

        let server = wiremock::MockServer::start().await;
        mount_notes(&server).await;
        let run = drive_jira_edit(&server, &edit_issue(), |document| {
            let document = replaced(document, &[("- old", "- new")]);
            with_section(&document, "Hidden", "customfield_2", "Typed\n")
        })
        .await;
        let message = run.applied_in_part();
        assert!(message.contains("`Hidden` is not editable"), "{message}");
        assert_eq!(run.sent, [serde_json::json!({"labels": ["new"]})]);
    }

    /// The mock page or blog post, holding [`image_body`].
    fn image_content(content_type: ConfluenceContentType) -> MockApi {
        let mut api = MockApi::confluence_page(Some(image_body()));
        if let ContentMetadata::Confluence {
            content_type: current,
            ..
        } = &mut api.content.metadata
        {
            *current = content_type;
        }
        api
    }

    /// Asserts that the driven session wrote only part of the edit and kept
    /// `file`, and removes it. Returns the error.
    fn assert_applied_in_part(api: &MockApi, result: Result<()>, file: &std::path::Path) -> String {
        let message = result.unwrap_err().to_string();
        assert!(
            message.starts_with("Only part of the edit was applied: "),
            "{message}"
        );
        assert!(message.contains(&file.display().to_string()), "{message}");
        assert!(api.was_update_called());
        assert!(file.exists());
        fs::remove_dir_all(file.parent().unwrap()).unwrap();
        message
    }

    #[tokio::test]
    async fn confluence_edit_that_writes_beside_a_dropped_addition_keeps_the_file() {
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            // The title changed, and the body sent as read; or the body changed.
            for change in [
                ("title: Test Page", "title: Renamed"),
                ("\nBody", "\nNew body"),
            ] {
                let api = image_content(content_type);
                let edits = [TITLE_IMAGE, change];
                let mut input: &[u8] = b"e\na\nq\n";
                let mut file = std::path::PathBuf::new();
                let confluence = unused_confluence();
                let result = run_edit_with(
                    "12345",
                    &api,
                    &confluence,
                    api.content.clone(),
                    "https://example.atlassian.net",
                    &mut |line| io::BufRead::read_line(&mut input, line),
                    &mut |path| {
                        path.clone_into(&mut file);
                        let content = fs::read_to_string(path)?;
                        fs::write(path, replaced(&content, &edits))?;
                        Ok(())
                    },
                    no_uploads(),
                )
                .await;
                let message = assert_applied_in_part(&api, result, &file);
                assert!(message.contains("\"A caption\" is dropped"), "{message}");
            }
        }
    }

    #[tokio::test]
    async fn confluence_edit_that_writes_a_link_confluence_will_change_keeps_the_file() {
        for (to, said) in [
            (
                "[x](sftp://example.com/a)",
                "Confluence will store the address",
            ),
            (
                "[x](https://example.com/ \"tip\")",
                "Confluence discards a link's title",
            ),
        ] {
            let api = image_content(ConfluenceContentType::Page);
            let to = format!("\n{to}");
            let (result, file) = drive_page_edit(&api, "e\na\n", &[("\nBody", &to)]).await;
            let message = assert_applied_in_part(&api, result, &file);
            assert!(message.contains(said), "{message}");
        }
    }

    #[tokio::test]
    async fn confluence_edit_beside_a_link_the_content_already_had_is_applied_whole() {
        let body = markdown_to_adf("Body [x](sftp://example.com/a)\n").unwrap();
        let api = MockApi::confluence_page(Some(serde_json::to_value(body).unwrap()));
        let applied = apply_edit(&api, &api.content, &[("Body", "New body")])
            .await
            .unwrap();
        assert_eq!(applied, Applied::Whole);
        assert!(api.was_update_called());
    }

    #[tokio::test]
    async fn confluence_edit_whose_only_change_is_an_emptied_title_keeps_the_file() {
        let api = MockApi::confluence_page(None);
        let (result, file) =
            drive_page_edit(&api, "e\na\nq\n", &[("title: Test Page", "title: ''")]).await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("were not applied"), "{err}");
        assert!(err.contains(&file.display().to_string()), "{err}");
        assert!(!api.was_update_called());
        assert!(file.exists());
        fs::remove_dir_all(file.parent().unwrap()).unwrap();

        let err = apply_edit(&api, &api.content, &[("title: Test Page", "title: ''")])
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Nothing was written: the edit changes neither the title nor the body of page 12345, \
             and not all of it can be applied: the document's title is empty; the current title \
             is kept"
        );
    }

    #[tokio::test]
    async fn confluence_edit_that_writes_beside_an_emptied_title_keeps_the_file() {
        let api = image_content(ConfluenceContentType::Page);
        let applied = apply_edit(
            &api,
            &api.content,
            &[("title: Test Page", "title: ''"), ("\nBody", "\nNew body")],
        )
        .await
        .unwrap();
        assert_eq!(
            applied,
            Applied::InPart(vec![
                "the document's title is empty; the current title is kept".to_string()
            ])
        );
        assert!(api.was_update_called());
    }

    #[tokio::test]
    async fn confluence_edit_of_content_without_a_title_does_not_decline_it() {
        let mut api = image_content(ConfluenceContentType::Page);
        api.content.title = String::new();
        let applied = apply_edit(&api, &api.content, &[("\nBody", "\nNew body")])
            .await
            .unwrap();
        assert_eq!(applied, Applied::Whole);
        assert!(api.was_update_called());
    }

    #[tokio::test]
    async fn confluence_edit_returns_to_the_menu_after_an_invalid_document() {
        let api = MockApi::confluence_page(None);
        let (result, file) = drive_page_edit(
            &api,
            "e\na\ne\na\n",
            &[
                ("space_key: ENG", "space_key: OPS"),
                ("space_key: OPS", "space_key: ENG\nnew_key: x"),
            ],
        )
        .await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("were not applied"), "{err}");
        assert!(!api.was_update_called());
        assert!(fs::read_to_string(&file).unwrap().contains("new_key: x"));
        fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn confluence_edit_applies_a_corrected_document() {
        let api = MockApi::confluence_page(None);
        let (result, file) = drive_page_edit(
            &api,
            "e\na\ne\na\n",
            &[
                ("title: Test Page", "title: Renamed\nnew_key: x"),
                ("new_key: x", "# fixed"),
            ],
        )
        .await;
        result.unwrap();
        assert!(api.was_update_called());
        assert!(!file.exists());
    }

    /// A page or blog post whose body anchors open inline comment 101 to
    /// "rollout plan".
    fn commented(content_type: ConfluenceContentType) -> MockApi {
        let body = serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [
                {"type": "text", "text": "The "},
                {"type": "text", "text": "rollout plan", "marks": [{"type": "annotation",
                    "attrs": {"id": "a", "annotationType": "inlineComment"}}]}]}]});
        let mut api = MockApi::confluence_page(Some(body));
        api.content.metadata = ContentMetadata::Confluence {
            content_type,
            space_key: "ENG".to_string(),
            status: Some("current".to_string()),
            version: Some(1),
            parent_id: None,
            live_doc: false,
        };
        api.inline_comments = vec![ConfluenceComment {
            id: "101".to_string(),
            author: "someone".to_string(),
            kind: CommentKind::Inline,
            body_adf: None,
            created: "2026-01-01T00:00:00Z".to_string(),
            version: Some(1),
            updated: None,
            updated_by: None,
            resolution_status: Some("open".to_string()),
            inline_marker_ref: Some("a".to_string()),
            inline_original_selection: Some("rollout plan".to_string()),
            parent_comment_id: None,
        }];
        api
    }

    #[tokio::test]
    async fn confluence_edit_refuses_to_detach_an_open_comment() {
        const SITE: &str = "https://example.atlassian.net";
        for (content_type, command) in [
            (
                ConfluenceContentType::Page,
                "`jiraiya confluence write <ID> <FILE> --detach-comments`",
            ),
            (
                ConfluenceContentType::BlogPost,
                "`jiraiya confluence blog write <ID> <FILE> --detach-comments`",
            ),
        ] {
            let api = commented(content_type);
            let original = content_item_to_document(&api.content, SITE)
                .unwrap()
                .render()
                .unwrap();
            let span = "[rollout plan]{annotation-id=\"a\" annotation-type=inlineComment}";
            assert!(original.contains(span), "{original}");
            let edited = original.replace(span, "rollout plan");
            let err = apply_page_edit("12345", &api, SITE, &api.content, &edited)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("comment 101 on \"rollout plan\""), "{err}");
            assert!(
                err.ends_with(&format!(
                    "To detach it anyway, quit and write the kept document with {command}"
                )),
                "{err}"
            );
            assert!(!api.was_update_called());

            // Keeping the span writes.
            let kept = original.replace("The [", "Then [");
            apply_page_edit("12345", &api, SITE, &api.content, &kept)
                .await
                .unwrap();
            assert!(api.was_update_called());
        }
    }

    #[tokio::test]
    async fn confluence_edit_refuses_to_detach_a_comment_added_during_the_edit() {
        // Issue rust-works/jiraiya#651: the comments were compared with the body read before the
        // editor opened. A comment adds its mark without making a version.
        const SITE: &str = "https://example.atlassian.net";
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let api = commented(content_type);
            let mut original = api.content.clone();
            let mut body = original.body_adf.take().unwrap();
            strip_marks(&mut body);
            original.body_adf = Some(body);
            let shown = content_item_to_document(&original, SITE)
                .unwrap()
                .render()
                .unwrap();
            assert!(!shown.contains("annotation-id"), "{shown}");
            let edited = replaced(&shown, &[("The ", "Then ")]);
            let err = apply_page_edit("12345", &api, SITE, &original, &edited)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("comment 101 on \"rollout plan\""), "{err}");
            assert!(err.contains("--detach-comments"), "{err}");
            assert!(!api.was_update_called());

            // Where the commented line reads the same, the highlight is kept
            // (rust-works/jiraiya#1016).
            let bolded = replaced(&shown, &[("The ", "**The** ")]);
            apply_page_edit("12345", &api, SITE, &original, &bolded)
                .await
                .unwrap();
            let sent = api.update_body.lock().unwrap().clone().unwrap();
            assert!(sent.to_string().contains("annotation"), "{sent}");

            // A change of the title alone sends the body as it is now, which
            // keeps the comment.
            let renamed = replaced(&shown, &[("title: Test Page", "title: Renamed")]);
            apply_page_edit("12345", &api, SITE, &original, &renamed)
                .await
                .unwrap();
            assert_eq!(
                api.update_body.lock().unwrap().as_ref(),
                api.content.body_adf.as_ref()
            );
        }
    }

    #[tokio::test]
    async fn confluence_edit_refuses_to_replace_what_was_saved_to_a_draft_during_the_edit() {
        // Issue rust-works/jiraiya#663: a draft stays at version 1.
        const SITE: &str = "https://example.atlassian.net";
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let draft = |title: &str, text: &str| {
                let mut api =
                    MockApi::confluence_page(Some(crate::test_support::paragraph_body(text)));
                api.content.title = title.to_string();
                api.content.metadata = ContentMetadata::Confluence {
                    content_type,
                    space_key: "ENG".to_string(),
                    status: Some("draft".to_string()),
                    version: Some(1),
                    parent_id: None,
                    live_doc: false,
                };
                api
            };
            let original = draft("Test Page", "As read.").content;
            let shown = content_item_to_document(&original, SITE)
                .unwrap()
                .render()
                .unwrap();
            let rewritten = replaced(&shown, &[("As read.", "As edited.")]);
            let renamed = replaced(&shown, &[("title: Test Page", "title: Renamed")]);

            // The body was saved: a new body would replace it.
            let api = draft("Test Page", "Saved meanwhile.");
            let err = apply_page_edit("12345", &api, SITE, &original, &rewritten)
                .await
                .unwrap_err();
            // So the session says that accepting again cannot succeed.
            assert!(err.is::<crate::atlassian::recheck::DraftMovedOn>());
            let err = err.to_string();
            assert!(
                err.contains(": its body changed since the write was planned"),
                "{err}"
            );
            assert!(!api.was_update_called());

            // A new title alone keeps the body as it is now.
            apply_page_edit("12345", &api, SITE, &original, &renamed)
                .await
                .unwrap();
            assert_eq!(
                api.update_body.lock().unwrap().as_ref(),
                api.content.body_adf.as_ref()
            );

            // The title was saved: a new title would replace it, and a new
            // body keeps it.
            let api = draft("Saved title", "As read.");
            let err = apply_page_edit("12345", &api, SITE, &original, &renamed)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(": its title (now \"Saved title\") changed since"),
                "{err}"
            );
            assert!(!api.was_update_called());
            apply_page_edit("12345", &api, SITE, &original, &rewritten)
                .await
                .unwrap();
            assert!(api.was_update_called());
        }
    }

    #[tokio::test]
    async fn confluence_edit_of_only_the_title_does_not_unlink_media_saved_during_the_edit() {
        // The body read when the document is applied is the one sent.
        const SITE: &str = "https://example.atlassian.net";
        let api = MockApi::confluence_page(Some(serde_json::json!(
            {"version": 1, "type": "doc", "content": [
                {"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
                    {"type": "media", "attrs": {"type": "file", "id": "UNKNOWN_MEDIA_ID",
                        "collection": ""}}]}]}
        )));
        let mut original = api.content.clone();
        original.body_adf = Some(crate::test_support::paragraph_body("body"));
        let shown = content_item_to_document(&original, SITE)
            .unwrap()
            .render()
            .unwrap();
        let renamed = replaced(&shown, &[("title: Test Page", "title: Renamed")]);
        let err = apply_page_edit("12345", &api, SITE, &original, &renamed)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.ends_with("quit, read it again, and write what you read with `--unlink-media`"),
            "{err}"
        );
        assert!(!api.was_update_called());
    }

    #[tokio::test]
    async fn confluence_edit_of_only_the_title_refuses_a_stored_body_that_is_not_valid_adf() {
        // The body read when the document is applied is the one sent.
        const SITE: &str = "https://example.atlassian.net";
        let api = MockApi::confluence_page(Some(serde_json::json!(
            {"version": 1, "type": "doc", "content": [{"type": "blockquote", "content": [
                {"type": "heading", "attrs": {"level": 1}, "content": [
                    {"type": "text", "text": "Quoted"}]}]}]}
        )));
        let mut original = api.content.clone();
        original.body_adf = Some(crate::test_support::paragraph_body("body"));
        let shown = content_item_to_document(&original, SITE)
            .unwrap()
            .render()
            .unwrap();
        let renamed = replaced(&shown, &[("title: Test Page", "title: Renamed")]);
        let err = apply_page_edit("12345", &api, SITE, &original, &renamed)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("invalid ADF nesting"), "{err}");
        assert!(!api.was_update_called());
    }

    /// Removes every mark from `node` and what it holds.
    fn strip_marks(node: &mut serde_json::Value) {
        node.as_object_mut().unwrap().remove("marks");
        if let Some(content) = node.get_mut("content").and_then(|c| c.as_array_mut()) {
            content.iter_mut().for_each(strip_marks);
        }
    }

    #[tokio::test]
    async fn confluence_edit_refuses_to_overwrite_a_differing_editor_draft() {
        const SITE: &str = "https://example.atlassian.net";
        for (content_type, command) in [
            (
                ConfluenceContentType::Page,
                "`jiraiya confluence write <ID> <FILE> --overwrite-editor-draft`",
            ),
            (
                ConfluenceContentType::BlogPost,
                "`jiraiya confluence blog write <ID> <FILE> --overwrite-editor-draft`",
            ),
        ] {
            let mut api = commented(content_type);
            api.editor_draft = Some(EditorDraft {
                live_doc: false,
                title: "Unpublished title".to_string(),
                body: api.content.body_adf.as_ref().map(ToString::to_string),
            });
            let original = content_item_to_document(&api.content, SITE)
                .unwrap()
                .render()
                .unwrap();
            let edited = original.replace("The [", "Then [");
            let err = apply_page_edit("12345", &api, SITE, &api.content, &edited)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("its title (\"Unpublished title\")"), "{err}");
            assert!(
                err.ends_with(&format!(
                    "To write it anyway, quit and write the kept document with {command}"
                )),
                "{err}"
            );
            assert!(!api.was_update_called());
        }
    }

    #[tokio::test]
    async fn confluence_edit_of_a_live_doc_with_pending_edits_closes_the_session() {
        const SITE: &str = "https://example.atlassian.net";
        let mut api = commented(ConfluenceContentType::Page);
        api.editor_draft = Some(EditorDraft {
            title: "Pending title".to_string(),
            body: api.content.body_adf.as_ref().map(ToString::to_string),
            live_doc: true,
        });
        let original = content_item_to_document(&api.content, SITE)
            .unwrap()
            .render()
            .unwrap();
        let edited = original.replace("The [", "Then [");
        let err = apply_page_edit("12345", &api, SITE, &api.content, &edited)
            .await
            .unwrap_err();
        // So the session accepts nothing more.
        assert!(err.is::<crate::atlassian::editor_draft::LiveDocDraftDiffers>());
        assert!(!api.was_update_called());
    }

    #[tokio::test]
    async fn confluence_edit_of_a_live_doc_published_since_it_began_is_refused() {
        // Issue rust-works/jiraiya#736: the version stays as it was.
        let mut api = commented(ConfluenceContentType::Page);
        api.content.metadata = ContentMetadata::Confluence {
            content_type: ConfluenceContentType::Page,
            space_key: "ENG".to_string(),
            status: Some("current".to_string()),
            version: Some(1),
            parent_id: None,
            live_doc: true,
        };
        let original = api.content.clone();
        // Confluence published what was typed in the editor during the edit.
        api.content.body_adf = Some(crate::test_support::paragraph_body("Typed meanwhile."));
        for edit in [("The [", "Then ["), ("title: Test Page", "title: Renamed")] {
            let result = apply_edit(&api, &original, &[edit]).await;
            if edit.1 == "Then [" {
                let err = result.unwrap_err();
                assert!(err.is::<crate::atlassian::recheck::LiveDocMovedOn>());
                assert!(
                    err.to_string().starts_with(
                        "Refusing to write page 12345: its body changed since the write was \
                         planned, at the same version"
                    ),
                    "{err}"
                );
                assert!(!api.was_update_called());
            } else {
                // An edit of the title alone keeps the body as it is now.
                result.unwrap();
                assert!(api.was_update_called());
            }
        }
    }

    #[tokio::test]
    async fn confluence_edit_of_content_published_since_it_began_is_a_version_conflict() {
        const SITE: &str = "https://example.atlassian.net";
        let mut api = commented(ConfluenceContentType::Page);
        let original = api.content.clone();
        // Someone published version 2, and so the draft, during the edit.
        api.content.metadata = ContentMetadata::Confluence {
            content_type: ConfluenceContentType::Page,
            space_key: "ENG".to_string(),
            status: Some("current".to_string()),
            version: Some(2),
            parent_id: None,
            live_doc: false,
        };
        api.editor_draft = Some(EditorDraft {
            live_doc: false,
            title: "Published since".to_string(),
            body: None,
        });
        let edited = content_item_to_document(&original, SITE)
            .unwrap()
            .render()
            .unwrap()
            .replace("The [", "Then [");
        let err = apply_page_edit("12345", &api, SITE, &original, &edited)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<AtlassianError>(),
                Some(AtlassianError::VersionConflict {
                    based_on: 1,
                    current: Some(2),
                    ..
                })
            ),
            "{err}"
        );
        assert!(!api.was_update_called());
    }

    #[tokio::test]
    async fn confluence_edit_of_content_read_without_a_version_is_written() {
        const SITE: &str = "https://example.atlassian.net";
        let mut api = commented(ConfluenceContentType::Page);
        api.content.metadata = ContentMetadata::Confluence {
            content_type: ConfluenceContentType::Page,
            space_key: "ENG".to_string(),
            status: Some("current".to_string()),
            version: None,
            parent_id: None,
            live_doc: false,
        };
        let edited = content_item_to_document(&api.content, SITE)
            .unwrap()
            .render()
            .unwrap()
            .replace("The [", "Then [");
        apply_page_edit("12345", &api, SITE, &api.content, &edited)
            .await
            .unwrap();
        assert!(api.was_update_called());
    }

    #[tokio::test]
    async fn confluence_edit_refuses_to_unlink_media_confluence_cannot_find() {
        const SITE: &str = "https://example.atlassian.net";
        // An inline file and an image whose attachments are in the trash, as
        // Confluence reads them.
        let body = serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [
                {"type": "text", "text": "See "},
                {"type": "mediaInline", "attrs": {"id": "UNKNOWN_MEDIA_ID", "collection": "",
                    "__fileName": "notes.txt"}}]},
            {"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
                {"type": "media", "attrs": {"type": "file", "id": "UNKNOWN_MEDIA_ID",
                    "collection": "", "__fileMimeType": "image/png"}}]}]});
        for (content_type, command) in [
            (
                ConfluenceContentType::Page,
                "`jiraiya confluence write <ID> <FILE> --unlink-media`",
            ),
            (
                ConfluenceContentType::BlogPost,
                "`jiraiya confluence blog write <ID> <FILE> --unlink-media`",
            ),
        ] {
            let mut api = MockApi::confluence_page(Some(body.clone()));
            api.content.metadata = ContentMetadata::Confluence {
                content_type,
                space_key: "ENG".to_string(),
                status: Some("current".to_string()),
                version: Some(1),
                parent_id: None,
                live_doc: false,
            };
            let original = content_item_to_document(&api.content, SITE)
                .unwrap()
                .render()
                .unwrap();
            // Untouched, the body goes back as read, which still unlinks the
            // image; edited, it is converted, which unlinks both.
            for edited in [
                original.replace("title: Test Page", "title: Renamed"),
                original.replace("See ", "Look at "),
            ] {
                let err = apply_page_edit("12345", &api, SITE, &api.content, &edited)
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(
                    err.starts_with(&format!(
                        "Refusing to write {content_type} 12345: its body holds 2 media"
                    )),
                    "{err}"
                );
                assert!(
                    err.ends_with(&format!(
                        "To unlink them anyway, quit and write the kept document with {command}"
                    )),
                    "{err}"
                );
                assert!(!api.was_update_called());
            }

            // When storage format holds the original `<ri:attachment>`s, both
            // title-only and body edits rebuild and keep them (issue #532).
            api.storage_body = Some(concat!(
                "<p>See <ac:structured-macro ac:name=\"view-file\"><ac:parameter ac:name=\"name\">",
                "<ri:attachment ri:filename=\"notes.txt\"><ri:page ri:content-title=\"Specs\" /></ri:attachment>",
                "</ac:parameter></ac:structured-macro></p>",
                "<ac:image><ri:attachment ri:filename=\"diagram.png\" /></ac:image>",
            ).to_string());
            for edited in [
                original.replace("title: Test Page", "title: Renamed"),
                original.replace("See ", "Look at "),
            ] {
                *api.update_called.lock().unwrap() = false;
                *api.rebuilt_attachments.lock().unwrap() = None;
                apply_page_edit("12345", &api, SITE, &api.content, &edited)
                    .await
                    .unwrap();
                assert!(api.was_update_called());
                assert_eq!(
                    api.rebuilt_attachments.lock().unwrap().as_deref(),
                    Some(
                        [
                            "<ri:attachment ri:filename=\"notes.txt\"><ri:page ri:content-title=\"Specs\" /></ri:attachment>".to_string(),
                            "<ri:attachment ri:filename=\"diagram.png\" />".to_string(),
                        ]
                        .as_slice()
                    )
                );
            }
        }
    }

    #[tokio::test]
    async fn confluence_edit_writes_a_changed_title() {
        let (result, sent) = page_edit("title: Test Page", "title: Renamed").await;
        result.unwrap();
        assert!(sent);
    }

    #[tokio::test]
    async fn confluence_edit_is_based_on_the_version_the_editor_was_given() {
        const SITE: &str = "https://example.atlassian.net";
        let api = MockApi::confluence_page(None);
        let original = content_item_to_document(&api.content, SITE)
            .unwrap()
            .render()
            .unwrap();
        let changed = original.replace("title: Test Page", "title: Renamed");
        apply_page_edit("12345", &api, SITE, &api.content, &changed)
            .await
            .unwrap();
        assert_eq!(*api.update_base_version.lock().unwrap(), Some(1));
    }

    #[tokio::test]
    async fn confluence_edit_rejects_frontmatter_it_cannot_apply() {
        for (from, to) in [
            ("page_id: '12345'", "page_id: '999'"),
            ("space_key: ENG", "space_key: OPS"),
            ("status: current", "status: draft"),
            ("version: 1", "version: 9"),
        ] {
            let (result, sent) = page_edit(from, to).await;
            assert!(result.is_err(), "{to}");
            assert!(!sent, "{to}");
        }
    }

    #[test]
    fn jira_offline_dry_run_shows_the_sections_and_flags() {
        let document = JiraDocument::parse(
            "---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: T\n---\n\nBody\n\n---\n\
             <!-- field: Notes (customfield_1) -->\n\nText\n",
        )
        .unwrap();
        assert_eq!(document.sections.len(), 1);
        let adf = markdown_to_adf(&document.body).unwrap();

        print_jira_offline_dry_run(
            "PROJ-1",
            &adf,
            &document,
            Some("abc123"),
            None,
            &BTreeMap::new(),
        )
        .unwrap();
    }

    #[test]
    fn an_input_is_named_by_its_file_or_as_standard_input() {
        assert_eq!(input_name(None), "standard input");
        assert_eq!(input_name(Some("-")), "standard input");
        assert_eq!(input_name(Some("note.md")), "file note.md");
    }

    // ── the version message of an edit (issue rust-works/jiraiya#509) ──

    #[tokio::test]
    async fn an_edit_with_a_message_writes_the_change() {
        for status in ["current", "draft"] {
            let mut api = mock_blog_post(status);
            api.version_message = Some("Why".to_string());
            let (result, _) =
                drive_page_edit(&api, "e\na\n", &[("title: Test Page", "title: Renamed")]).await;
            result.unwrap();
            assert!(api.was_update_called());
        }
    }

    #[tokio::test]
    async fn an_edit_with_a_message_that_changes_nothing_writes_nothing() {
        let mut api = respellable();
        api.version_message = Some("Why".to_string());
        let original = content_item_to_document(&api.content, "https://example.atlassian.net")
            .unwrap()
            .render()
            .unwrap();
        let edited = replaced(&original, RESPELT);
        apply_page_edit(
            "12345",
            &api,
            "https://example.atlassian.net",
            &api.content,
            &edited,
        )
        .await
        .unwrap();
        assert!(!api.was_update_called());
    }

    #[tokio::test]
    async fn an_edit_whose_message_confluence_makes_no_version_for_says_so() {
        for message in [Some("Why"), None] {
            let mut api = MockApi::confluence_page(None);
            api.kept_version = Some(1);
            api.version_message = message.map(str::to_string);
            let original = content_item_to_document(&api.content, "https://example.atlassian.net")
                .unwrap()
                .render()
                .unwrap();
            let edited = original.replace("title: Test Page", "title: Renamed");
            let err = apply_page_edit(
                "12345",
                &api,
                "https://example.atlassian.net",
                &api.content,
                &edited,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(err.contains("made no new version"), "{err}");
            assert_eq!(
                err.ends_with(". The version message was not recorded."),
                message.is_some(),
                "{err}"
            );
        }
    }

    // ── an `attachment:` image nothing embeds (rust-works/jiraiya#915) ──

    #[tokio::test]
    async fn an_edit_of_a_page_holding_an_attachment_image_can_repair_it() {
        let api = MockApi::confluence_page(Some(crate::test_support::broken_image_body()));
        let added = ("Run it.", "Run it.\n\n![b](attachment:b.png)");
        let err = apply_edit(&api, &api.content, &[added]).await.unwrap_err();
        assert!(format!("{err:#}").contains("`attachment:b.png`"), "{err:#}");
        assert!(
            !format!("{err:#}").contains("`attachment:a.png`"),
            "{err:#}"
        );
        assert!(!api.was_update_called());

        // What the page holds is written back, or removed.
        for (replacement, kept) in [
            (("Run it.", "Build it."), true),
            (("title: Test Page", "title: Renamed"), true),
            (("![a](attachment:a.png)", "No image."), false),
        ] {
            let api = MockApi::confluence_page(Some(crate::test_support::broken_image_body()));
            apply_edit(&api, &api.content, &[replacement])
                .await
                .unwrap();
            let sent = api.update_body.lock().unwrap().clone().unwrap().to_string();
            assert_eq!(sent.contains("attachment:a.png"), kept, "{sent}");
        }
    }

    #[tokio::test]
    async fn an_issue_edit_adds_no_attachment_image_but_keeps_the_one_held() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let mut issue = edit_issue();
        let shown = issue_to_jfm_document(&issue, &server.uri())
            .unwrap()
            .render()
            .unwrap();
        let added = replaced(&shown, &[("\nBody", "\nBody\n\n![a](attachment:a.png)")]);
        let err = apply_jira_edit("PROJ-1", &client, &issue, &shown, &added)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("`attachment:a.png`"), "{err:#}");
        assert!(server.received_requests().await.unwrap().is_empty());

        issue.description_adf = Some(crate::test_support::broken_image_body());
        let shown = issue_to_jfm_document(&issue, &server.uri())
            .unwrap()
            .render()
            .unwrap();
        let changed = replaced(&shown, &[("Run it.", "Build it.")]);
        mount_as_held(&server, &issue).await;
        apply_jira_edit("PROJ-1", &client, &issue, &shown, &changed)
            .await
            .unwrap();
        let sent = crate::test_support::put_bodies(&server).await;
        assert_eq!(sent.len(), 1);
        assert!(sent[0].to_string().contains("attachment:a.png"), "{sent:?}");
    }

    // ── an edit embedding images (rust-works/jiraiya#937) ──

    use crate::test_support::image_upload::{
        self, writes, MEDIA_ID, OLD_ISSUE_MEDIA_ID, OLD_MEDIA_ID,
    };

    /// What a driven edit session that embeds images did.
    struct Embedded {
        result: Result<()>,
        writes: Vec<String>,
        asked_to_upload: bool,
        /// The session's file is still there.
        kept: bool,
    }

    /// The editor of a test: copies an image `shot.png` beside the document and
    /// makes `change` to it.
    fn editing(path: &Path, change: &(dyn Fn(&str) -> String + Sync)) -> Result<()> {
        fs::write(path.with_file_name("shot.png"), b"png")?;
        let document = fs::read_to_string(path)?;
        fs::write(path, change(&document))?;
        Ok(())
    }

    /// Edits page 12345 of `server`, holding an attachment `old.png`, accepting
    /// the `change` once and quitting if the menu returns.
    async fn edit_page(
        server: &wiremock::MockServer,
        upload_images: bool,
        upload: bool,
        change: impl Fn(&str) -> String + Sync,
    ) -> Embedded {
        image_upload::attach_old_png(server, "pages", "12345").await;
        let confluence =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "t").unwrap());
        let api = confluence.content(ConfluenceContentType::Page);
        let item = api.get_content("12345").await.unwrap();
        let asked = std::sync::atomic::AtomicBool::new(false);
        let approve = |_: &str, _: &[PathBuf]| {
            asked.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(upload)
        };
        let mut input: &[u8] = b"e\na\nq\n";
        let mut file = PathBuf::new();
        let result = Box::pin(run_edit_with(
            "12345",
            &api,
            &confluence,
            item,
            &server.uri(),
            &mut |line| io::BufRead::read_line(&mut input, line),
            &mut |path| {
                path.clone_into(&mut file);
                editing(path, &change)
            },
            EditImages {
                upload_images,
                approve: &approve,
            },
        ))
        .await;
        let kept = file.exists();
        if kept {
            fs::remove_dir_all(file.parent().unwrap()).unwrap();
        }
        Embedded {
            result,
            writes: writes(server).await,
            asked_to_upload: asked.load(std::sync::atomic::Ordering::SeqCst),
            kept,
        }
    }

    /// Edits issue PROJ-1 of `server` as [`edit_page`] does a page.
    async fn edit_issue_with_images(
        server: &wiremock::MockServer,
        upload_images: bool,
        upload: bool,
        change: impl Fn(&str) -> String + Sync,
    ) -> Embedded {
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "t").unwrap();
        let issue = client.get_issue("PROJ-1").await.unwrap();
        let asked = std::sync::atomic::AtomicBool::new(false);
        let approve = |_: &str, _: &[PathBuf]| {
            asked.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(upload)
        };
        let mut input: &[u8] = b"e\na\nq\n";
        let mut file = PathBuf::new();
        let result = Box::pin(run_jira_edit_with(
            "PROJ-1",
            &client,
            &issue,
            &server.uri(),
            &mut |line| io::BufRead::read_line(&mut input, line),
            &mut |path| {
                path.clone_into(&mut file);
                editing(path, &change)
            },
            EditImages {
                upload_images,
                approve: &approve,
            },
            false,
        ))
        .await;
        let kept = file.exists();
        if kept {
            fs::remove_dir_all(file.parent().unwrap()).unwrap();
        }
        Embedded {
            result,
            writes: writes(server).await,
            asked_to_upload: asked.load(std::sync::atomic::Ordering::SeqCst),
            kept,
        }
    }

    const PAGE_UPLOAD: &str = "POST /wiki/rest/api/content/12345/child/attachment";
    const PAGE_UPDATE: &str = "PUT /wiki/api/v2/pages/12345";
    const ISSUE_UPLOAD: &str = "POST /rest/api/3/issue/PROJ-1/attachments";
    const ISSUE_UPDATE: &str = "PUT /rest/api/3/issue/PROJ-1";

    fn appending(text: &'static str) -> impl Fn(&str) -> String + Sync {
        move |document| format!("{document}\n{text}\n")
    }

    #[tokio::test]
    async fn a_page_edit_embeds_attachments_and_uploads_local_images() {
        let both = "![o](attachment:old.png)\n\n![s](shot.png)";
        let server = image_upload::confluence().await;
        let done = edit_page(&server, true, true, appending(both)).await;
        done.result.unwrap();
        assert!(done.asked_to_upload && !done.kept);
        assert_eq!(done.writes, [PAGE_UPLOAD, PAGE_UPDATE]);
        let sent = image_upload::sent_adf(&server, PAGE_UPDATE).await;
        assert!(
            sent.contains(OLD_MEDIA_ID) && sent.contains(MEDIA_ID),
            "{sent}"
        );

        // Declining keeps the document and writes nothing.
        let server = image_upload::confluence().await;
        let done = edit_page(&server, true, false, appending(both)).await;
        assert!(done.result.is_err());
        assert!(done.asked_to_upload && done.kept);
        assert!(done.writes.is_empty(), "{:?}", done.writes);

        // Without `--upload-images` a local path is sent as it is.
        let server = image_upload::confluence().await;
        let done = edit_page(&server, false, true, appending(both)).await;
        done.result.unwrap();
        assert_eq!(done.writes, [PAGE_UPDATE]);
    }

    #[tokio::test]
    async fn a_page_edit_that_would_be_refused_uploads_nothing() {
        // A reference to no attachment, and an editor draft that differs.
        let server = image_upload::confluence().await;
        let unknown = "![n](attachment:none.png)\n\n![s](shot.png)";
        let done = edit_page(&server, true, true, appending(unknown)).await;
        assert!(done.result.is_err());
        assert!(!done.asked_to_upload && done.kept);
        assert!(done.writes.is_empty(), "{:?}", done.writes);

        let server = image_upload::confluence().await;
        crate::test_support::mount_editor_draft(
            &server,
            "pages",
            "12345",
            "My Page",
            &crate::test_support::paragraph_body("Unpublished."),
        )
        .await;
        let done = edit_page(&server, true, true, appending("![s](shot.png)")).await;
        assert!(done.result.is_err());
        assert!(!done.asked_to_upload && done.kept);
        assert!(done.writes.is_empty(), "{:?}", done.writes);
    }

    #[tokio::test]
    async fn a_page_edit_of_the_title_leaves_a_broken_image_as_it_was() {
        let server = image_upload::confluence().await;
        let held = image_upload::usage_body("![o](attachment:old.png)");
        image_upload::set_page_body(&server, &held).await;
        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        let done = edit_page(&server, true, true, |document| {
            document.replace("title: My Page", "title: Renamed")
        })
        .await;
        done.result.unwrap();
        assert_eq!(done.writes, [PAGE_UPDATE]);
        let sent = image_upload::sent_adf(&server, PAGE_UPDATE).await;
        assert!(sent.contains("attachment:old.png"), "{sent}");

        // A change to the body repairs it, the file now being there.
        let server = image_upload::confluence().await;
        image_upload::set_page_body(&server, &held).await;
        let done = edit_page(&server, false, true, appending("More.")).await;
        done.result.unwrap();
        let sent = image_upload::sent_adf(&server, PAGE_UPDATE).await;
        assert!(
            sent.contains(OLD_MEDIA_ID) && !sent.contains("attachment:"),
            "{sent}"
        );
    }

    #[tokio::test]
    async fn an_issue_edit_embeds_attachments_and_uploads_local_images() {
        let both = "![o](attachment:old.png)\n\n![s](shot.png)";
        let held = image_upload::usage_body("Call it.");
        let server = image_upload::jira().await;
        image_upload::set_description(&server, &held, true).await;
        let done = edit_issue_with_images(&server, true, true, appending(both)).await;
        done.result.unwrap();
        assert!(done.asked_to_upload && !done.kept);
        assert_eq!(done.writes, [ISSUE_UPLOAD, ISSUE_UPDATE]);
        let sent = crate::test_support::put_bodies(&server).await[0].to_string();
        assert!(
            sent.contains(OLD_ISSUE_MEDIA_ID) && sent.contains(MEDIA_ID),
            "{sent}"
        );

        let server = image_upload::jira().await;
        image_upload::set_description(&server, &held, true).await;
        let done = edit_issue_with_images(&server, true, false, appending(both)).await;
        assert!(done.result.is_err());
        assert!(done.asked_to_upload && done.kept);
        assert!(done.writes.is_empty(), "{:?}", done.writes);

        let server = image_upload::jira().await;
        image_upload::set_description(&server, &held, true).await;
        let unknown = "![n](attachment:none.png)\n\n![s](shot.png)";
        let done = edit_issue_with_images(&server, true, true, appending(unknown)).await;
        assert!(done.result.is_err());
        assert!(!done.asked_to_upload && done.kept);
        assert!(done.writes.is_empty(), "{:?}", done.writes);
    }

    /// Names JFM writes with escapes.
    const ESCAPED: [&str; 3] = [
        "attachment:screenshot (1).png",
        "attachment:a)b.png",
        "attachment:say \"x\".png",
    ];

    /// A document holding an image of each of `urls`, and the text "Old.".
    fn holding_images(urls: &[&str]) -> serde_json::Value {
        let mut content: Vec<_> = urls
            .iter()
            .map(|url| {
                serde_json::json!({"type": "mediaSingle", "attrs": {"layout": "center"},
                    "content": [{"type": "media", "attrs": {"type": "external", "url": url}}]})
            })
            .collect();
        content.push(serde_json::json!(
            {"type": "paragraph", "content": [{"type": "text", "text": "Old."}]}
        ));
        serde_json::json!({"version": 1, "type": "doc", "content": content})
    }

    #[tokio::test]
    async fn an_edit_writes_back_held_references_jfm_writes_with_escapes() {
        // One of them twice, as each occurrence is counted.
        let held = holding_images(&[ESCAPED[0], ESCAPED[1], ESCAPED[2], ESCAPED[1]]);
        let expected = AttachmentRefs::of_value(&held);

        let server = image_upload::confluence().await;
        image_upload::set_page_body(&server, &held).await;
        let done = edit_page(&server, false, true, appending("More.")).await;
        done.result.unwrap();
        let sent = image_upload::sent_adf(&server, PAGE_UPDATE).await;
        let sent = serde_json::from_str(&sent).unwrap();
        assert_eq!(AttachmentRefs::of_value(&sent), expected, "{sent}");

        let server = image_upload::jira().await;
        image_upload::set_description(&server, &held, true).await;
        let done = edit_issue_with_images(&server, false, true, appending("More.")).await;
        done.result.unwrap();
        let sent = crate::test_support::put_bodies(&server).await[0].clone();
        assert_eq!(AttachmentRefs::of_value(&sent), expected, "{sent}");
    }

    /// Gives `PROJ-1` of [`image_upload::jira`] the description `description`, a
    /// rich-text field `Notes` on its edit screen holding `notes`, and a field
    /// `Hidden` that the screen lacks.
    async fn set_fields(
        server: &wiremock::MockServer,
        description: &serde_json::Value,
        notes: &serde_json::Value,
    ) {
        let read = serde_json::json!({
            "id": "1",
            "key": "PROJ-1",
            "fields": {
                "summary": "T",
                "description": description,
                "attachment": [],
                "customfield_1": notes,
                "customfield_2": holding_images(&[]),
                "project": {"key": "PROJ", "projectTypeKey": "software"}
            },
            "names": {"customfield_1": "Notes", "customfield_2": "Hidden"}
        });
        let textarea = "com.atlassian.jira.plugin.system.customfieldtypes:textarea";
        let screen = serde_json::json!({"fields": {"customfield_1": {
            "name": "Notes", "schema": {"type": "string", "custom": textarea}
        }}});
        for (path, body) in [
            ("/rest/api/3/issue/PROJ-1", read),
            ("/rest/api/3/issue/PROJ-1/editmeta", screen),
        ] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(path))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
                .with_priority(1)
                .mount(server)
                .await;
        }
    }

    const NOTES: (&str, &str) = ("Notes", "customfield_1");
    const HIDDEN: (&str, &str) = ("Hidden", "customfield_2");

    /// Adds a body section holding `body` for `field`, and renames the issue
    /// when `renamed`.
    fn adding_section(
        field: (&'static str, &'static str),
        body: &'static str,
        renamed: bool,
    ) -> impl Fn(&str) -> String + Sync {
        move |document| {
            let document = if renamed {
                document.replace("summary: T", "summary: Renamed")
            } else {
                document.to_string()
            };
            with_section(&document, field.0, field.1, body)
        }
    }

    #[tokio::test]
    async fn an_issue_edit_of_a_field_uploads_nothing_for_the_description() {
        // The file is beside the document, and missing.
        for theirs in ["shot.png", "missing.png"] {
            let server = image_upload::jira().await;
            let none = holding_images(&[]);
            set_fields(&server, &holding_images(&[theirs]), &none).await;
            let change = adding_section(NOTES, "New.", false);
            let done = edit_issue_with_images(&server, true, true, change).await;
            done.result.unwrap();
            assert!(!done.asked_to_upload, "{theirs}");
            assert_eq!(done.writes, [ISSUE_UPDATE], "{theirs}");
        }

        // Nor for a section that says what its field holds.
        let server = image_upload::jira().await;
        let held = holding_images(&["shot.png"]);
        set_fields(&server, &holding_images(&[]), &held).await;
        let change = adding_section(NOTES, "![](shot.png)\n\nOld.", true);
        let done = edit_issue_with_images(&server, true, true, change).await;
        done.result.unwrap();
        assert!(!done.asked_to_upload);
        assert_eq!(done.writes, [ISSUE_UPDATE]);

        // An image added to the field is uploaded.
        let server = image_upload::jira().await;
        set_fields(&server, &holding_images(&["missing.png"]), &held).await;
        let change = adding_section(NOTES, "![s](shot.png)\n\nNew.", false);
        let done = edit_issue_with_images(&server, true, true, change).await;
        done.result.unwrap();
        assert_eq!(done.writes, [ISSUE_UPLOAD, ISSUE_UPDATE]);
    }

    #[tokio::test]
    async fn an_issue_edit_writes_back_the_broken_image_its_field_holds() {
        let server = image_upload::jira().await;
        let held = holding_images(&["attachment:gone.png"]);
        set_fields(&server, &holding_images(&[]), &held).await;
        let change = adding_section(NOTES, "![](attachment:gone.png)\n\nNew.", false);
        let done = edit_issue_with_images(&server, false, true, change).await;
        done.result.unwrap();
        let sent = crate::test_support::put_bodies(&server).await[0].to_string();
        assert!(sent.contains("attachment:gone.png"), "{sent}");
    }

    /// A field given in the frontmatter, beside an image in the description.
    #[tokio::test]
    async fn an_issue_edit_embeds_in_the_description_beside_a_frontmatter_field() {
        let server = image_upload::jira().await;
        set_fields(&server, &holding_images(&[]), &holding_images(&[])).await;
        let done = edit_issue_with_images(&server, true, true, |document| {
            let document =
                document.replace("summary: T", "summary: T\ncustom_fields:\n  Notes: New.");
            format!("{document}\n![s](shot.png)\n")
        })
        .await;
        done.result.unwrap();
        assert_eq!(done.writes, [ISSUE_UPLOAD, ISSUE_UPDATE]);
    }

    #[tokio::test]
    async fn an_issue_edit_uploads_nothing_for_a_field_it_does_not_write() {
        let server = image_upload::jira().await;
        let none = holding_images(&[]);
        set_fields(&server, &none, &none).await;
        let change = adding_section(HIDDEN, "![s](shot.png)", true);
        let done = edit_issue_with_images(&server, true, true, change).await;
        // Applied in part, so the document is kept.
        assert!(done.result.is_err() && done.kept);
        assert!(!done.asked_to_upload);
        assert_eq!(done.writes, [ISSUE_UPDATE]);
        let sent = crate::test_support::put_bodies(&server).await;
        assert_eq!(sent[0]["fields"], serde_json::json!({"summary": "Renamed"}));
    }

    #[tokio::test]
    async fn an_issue_edit_of_the_summary_sends_no_description() {
        let held = image_upload::usage_body("![o](attachment:old.png)");
        let server = image_upload::jira().await;
        image_upload::set_description(&server, &held, true).await;
        let done = edit_issue_with_images(&server, true, true, |document| {
            document.replace("summary: T", "summary: Renamed")
        })
        .await;
        done.result.unwrap();
        assert_eq!(done.writes, [ISSUE_UPDATE]);
        let sent = crate::test_support::put_bodies(&server).await;
        assert_eq!(sent[0]["fields"], serde_json::json!({"summary": "Renamed"}));
    }
}
