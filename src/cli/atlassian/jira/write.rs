//! CLI command for writing content to JIRA issues.

use std::path::Path;

use anyhow::Result;
use clap::Parser;

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_validated::ValidatedAdfDocument;
use crate::atlassian::attachment_refs::AttachmentRefs;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::convert::markdown_to_adf;
use crate::atlassian::custom_fields::{
    apply_user_field_overrides, check_user_overrides, on_edit_screen, parse_set_fields,
};
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_digest::check_read_digest;
use crate::atlassian::jira_hierarchy::{
    check_changed_parent, check_explicit_parent, check_parent_input,
};
use crate::atlassian::jira_marks::check_marks;
use crate::atlassian::jira_named_ids::{check_unlisted_ids, resolve_naming_held, WriteTarget};
use crate::atlassian::jira_types::{EditMeta, FieldSelection, JiraIssue};
use crate::atlassian::jira_write::{
    check_field_values, compare_description_field, plan_document_fields, unwritten_parts,
    DescriptionEffect, FieldPlan, JiraDocument,
};
use crate::atlassian::media_embed::{
    embed_body_over, has_embeddable_images, ApproveUploads, JiraAttachmentStore, LeftAsIs,
};
use crate::atlassian::pasted_url::{check_unread_pasted_urls, offline_reason};
use crate::cli::atlassian::format::{ContentFormat, JiraContentFormat};
use crate::cli::atlassian::helpers::{
    apply_prompt, ask_on_terminal, confirm_uploads, create_client, prepare_write,
    print_jira_document_dry_run, print_jira_fields_dry_run, print_jira_offline_dry_run, read_input,
    run_write_jira_document_asking, run_write_jira_with_resolved_fields, FieldPreview, Recheck,
    NO_NOTIFY_LINE, NO_NOTIFY_UPLOAD_HELP, UPLOAD_IMAGES_HELP,
};
use crate::cli::atlassian::jira::wiki;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal::{safe_eprintln, safe_println};

/// `--set-field` values keyed by the field name or ID they were given for.
type Scalars = std::collections::BTreeMap<String, serde_norway::Value>;

/// Values in API shape, keyed by field ID.
type ApiFields = std::collections::BTreeMap<String, serde_json::Value>;

/// Why a document cannot be written with a `--set-field` for the description.
const DESCRIPTION_TWICE: &str = "--set-field sets the description, which the document body \
    already supplies; edit the body, or pass --no-content to set the description with \
    --set-field";

/// Pushes content to a JIRA issue.
#[derive(Parser)]
pub struct WriteCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Input file (reads from stdin if omitted or "-"). Pass `--no-content`,
    /// or omit when `--assignee`/`--reporter`/`--set-field` is supplied
    /// alone, to leave the description untouched.
    pub file: Option<String>,

    /// Input format. `wiki` sends the input as it is, as the description and
    /// nothing else, to Jira Server or Data Center: no frontmatter is read,
    /// no other field is written, and a blank input does not clear the
    /// description.
    #[arg(long, value_enum, default_value_t = JiraContentFormat::Jfm)]
    pub format: JiraContentFormat,

    /// Skips reading the description and leaves it untouched. Use with
    /// `--assignee`, `--reporter`, or `--set-field` to update other fields
    /// without rewriting the body.
    #[arg(long, conflicts_with = "file")]
    pub no_content: bool,

    /// Sets the assignee `accountId`. The empty string `""` clears the
    /// assignee; `-1` triggers JIRA automatic assignment. Use
    /// `jiraiya jira user assignable --issue KEY` (or `jira user search`) to
    /// resolve a name or email to an `accountId`.
    // `allow_negative_numbers` keeps clap from reading `-1` as a flag.
    #[arg(long, value_name = "ACCOUNT_ID", allow_negative_numbers = true)]
    pub assignee: Option<String>,

    /// Sets the reporter `accountId`. The empty string `""` clears it where the
    /// project allows an issue without one; there is no automatic reporter.
    // Negative numbers reach JIRA, which says why it refuses them.
    #[arg(long, value_name = "ACCOUNT_ID", allow_negative_numbers = true)]
    pub reporter: Option<String>,

    /// Set a custom field inline: `--set-field "NAME=VALUE"`. Can be used
    /// multiple times. VALUE is text, read by the field's type: a number
    /// field takes a number, rich-text fields take JFM markdown, and array
    /// fields (labels, components, versions) take comma-separated values
    /// (`Labels=a,b,c`) or a list (`Labels=[a, b]`), and a user-valued
    /// custom field takes an account ID (a list of them for a multi-user
    /// field), never a display name. A version picker takes a version's
    /// name or ID, and a components or versions list one for each value
    /// (sent as `{"id": ...}`); a name its edit screen does not list is
    /// refused, unless it is an archived version the issue holds in Fix
    /// versions or Affects versions. So is an unlisted numeric ID the project
    /// does not have, and an archived version added to either field (Jira
    /// keeps one the list leaves out, which is warned of). Time tracking takes
    /// a mapping (`{originalEstimate: 2h, remainingEstimate: 1h}`), cascading
    /// selects take a parent option or `{value: Parent, child: Child}` (or
    /// IDs), and the Sprint field takes a positive numeric sprint ID. The Team
    /// field takes a team's ID or whole name; a name is refused when Jira may
    /// have cut off its list of teams for it, and a team created minutes ago (a
    /// second of the same name included) may not be listed yet, so the ID is
    /// the sure form. An empty VALUE clears the field.
    /// Overrides values
    /// from the frontmatter `custom_fields:` map for the same name. Setting
    /// the description this way needs `--no-content` (or no FILE), since a
    /// document's body is the description; it is sent only when it differs
    /// from the issue's.
    #[arg(long = "set-field", value_name = "NAME=VALUE")]
    pub set_fields: Vec<String>,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Writes a document's fields over changes made in the issue since it was
    /// read. Without it, a write that would replace such a change is refused,
    /// as is its dry run: the document's `digest:` says what each field held
    /// when read. Only the fields the write would send are compared, so a
    /// comment or a status change never stops it. A document with no `digest`
    /// cannot be checked and is written with a warning. Jira has no
    /// conditional update, so a change made while the write is being sent is
    /// still not seen.
    #[arg(long, conflicts_with = "no_content")]
    pub overwrite_changed_fields: bool,

    /// Shows what would change without writing. With a document or a raw ADF
    /// body, reads the issue to compare it; with `--set-field`, reads its edit
    /// screen to check the values, a new parent is read and refused when it
    /// does not exist or cannot hold the issue, and the issue is read to
    /// compare a description set that way, or to check the archived versions
    /// of Fix versions or Affects versions. Otherwise no API calls are made.
    /// With `--upload-images` nothing is uploaded. With `--format wiki`, reads
    /// the description to compare it.
    #[arg(long)]
    pub dry_run: bool,

    #[arg(long, help = UPLOAD_IMAGES_HELP)]
    pub upload_images: bool,

    #[arg(long, help = NO_NOTIFY_UPLOAD_HELP)]
    pub no_notify: bool,
}

impl WriteCommand {
    /// Reads input (if any) and pushes the supplied changes to the JIRA
    /// issue. Description, title, assignee, reporter, and `--set-field`
    /// custom fields can all be updated independently; at least one must
    /// be supplied.
    pub async fn execute(self) -> Result<()> {
        // Real-run paths fetch a client from settings; tests substitute a
        // wiremock-backed one via `execute_with_client`.
        let notify_users = !self.no_notify;
        self.dispatch(|| create_client().map(|(c, _)| c.with_edit_notifications(notify_users)))
            .await
    }

    /// Dispatches the write, fetching a client lazily via `make_client` only
    /// when the chosen branch needs to talk to the API. Dry-run and
    /// validation-failure branches return without invoking it.
    async fn dispatch<F>(self, make_client: F) -> Result<()>
    where
        F: FnOnce() -> Result<AtlassianClient>,
    {
        self.dispatch_asking(make_client, &confirm_uploads, ask_on_terminal)
            .await
    }

    /// [`Self::dispatch`], putting the question before an upload to `approve`
    /// and the one before the write to `confirm`.
    pub(super) async fn dispatch_asking<F, C>(
        self,
        make_client: F,
        approve: ApproveUploads<'_>,
        confirm: C,
    ) -> Result<()>
    where
        F: FnOnce() -> Result<AtlassianClient>,
        C: FnOnce(&str) -> Result<bool>,
    {
        let Some(format) = self.format.converted() else {
            return self.dispatch_wiki(make_client, confirm).await;
        };

        let scalars = parse_set_fields(&self.set_fields)?;

        // Checked here so that a dry run, which may build no fields, refuses
        // them too.
        check_user_overrides(self.assignee.as_deref(), self.reporter.as_deref())?;
        let user_fields_present = self.assignee.is_some() || self.reporter.is_some();
        let other_fields_present = user_fields_present || !scalars.is_empty();

        if self.no_content && !other_fields_present {
            anyhow::bail!(
                "nothing to update: pass --assignee, --reporter, or --set-field, \
                 or remove --no-content to update the description"
            );
        }

        if matches!(format, ContentFormat::Adf) && !scalars.is_empty() {
            anyhow::bail!(
                "--set-field is only supported with --format jfm; ADF writes take a raw payload"
            );
        }

        // Read the body. Skip it when --no-content is explicit, OR when the
        // user supplied no file *and* one of the field-update flags is set
        // (assignee/reporter/--set-field) — that combination signals a
        // "fields-only" update and should not block on stdin.
        let skip_body = self.no_content || (self.file.is_none() && other_fields_present);

        if !skip_body && matches!(format, ContentFormat::Jfm) {
            let input = read_input(self.file.as_deref())?;
            if has_embeddable_images(&input, self.upload_images) {
                let client = make_client()?;
                // A section of a field the write does not send has nothing
                // uploaded for it.
                let unwritten = unwritten_parts(
                    &client,
                    &self.key,
                    &input,
                    || async {
                        // Only `--set-field` values can replace a section.
                        if scalars.is_empty() {
                            Ok(std::collections::BTreeMap::new())
                        } else {
                            self.explicit_fields(&client, &scalars, &mut None).await
                        }
                    },
                    self.upload_images,
                )
                .await?;
                let left = LeftAsIs {
                    unwritten,
                    ..LeftAsIs::default()
                };
                let embedded = {
                    let store = JiraAttachmentStore::new(&client, &self.key);
                    let (command, client, scalars) = (&self, &client, &scalars);
                    embed_body_over(
                        &store,
                        input,
                        self.file.as_deref().map(Path::new),
                        self.upload_images,
                        self.dry_run,
                        (!self.force).then_some(approve),
                        &left,
                        |preview| async move {
                            command.check_document(&preview, scalars, client).await
                        },
                    )
                    .await?
                };
                let document = JiraDocument::parse(&embedded.markdown)?;
                return self
                    .write_document(
                        &document,
                        &scalars,
                        || Ok(client),
                        embedded.uploaded,
                        confirm,
                    )
                    .await;
            }
            let document = JiraDocument::parse(&input)?;
            return self
                .write_document(&document, &scalars, make_client, 0, confirm)
                .await;
        }

        let body_adf = if skip_body {
            None
        } else {
            let (adf, _title, _source) = prepare_write(self.file.as_deref(), &format)?;
            check_marks(&adf)?;
            Some(adf)
        };

        if self.dry_run {
            if self
                .dry_run_without_document(body_adf.as_ref(), &scalars, make_client)
                .await?
            {
                self.print_no_notify_preview();
            }
            return Ok(());
        }

        let client = make_client()?;

        let resolved = self.explicit_fields(&client, &scalars, &mut None).await?;

        let validated_body = match body_adf {
            Some(adf) => {
                let stored = AttachmentRefs::of_description(&client, &self.key, &adf).await?;
                Some(ValidatedAdfDocument::try_new_over(adf, None, &stored)?)
            }
            None => None,
        };
        run_write_jira_with_resolved_fields(
            &self.key,
            validated_body.as_ref(),
            "",
            self.force,
            &resolved,
            &client,
        )
        .await
    }

    /// `--format wiki`: the input is the description, as it is.
    async fn dispatch_wiki<F, C>(self, make_client: F, confirm: C) -> Result<()>
    where
        F: FnOnce() -> Result<AtlassianClient>,
        C: FnOnce(&str) -> Result<bool>,
    {
        if self.no_content
            || !self.set_fields.is_empty()
            || self.assignee.is_some()
            || self.reporter.is_some()
            || self.upload_images
            || self.overwrite_changed_fields
        {
            anyhow::bail!(
                "--format wiki writes the description and nothing else: leave out --no-content, \
                 --set-field, --assignee, --reporter, --upload-images and \
                 --overwrite-changed-fields"
            );
        }
        let text = read_input(self.file.as_deref())?;
        if self.dry_run {
            wiki::run_write_dry_run(&self.key, &text, make_client).await?;
            self.print_no_notify_preview();
            return Ok(());
        }
        let client = make_client()?;
        let prompt = apply_prompt(0, &self.key);
        wiki::run_write_description(&client, &self.key, &text, self.force, false, || {
            confirm(&prompt)
        })
        .await
    }

    /// Ends a dry run of a `--no-notify` write by saying what that asks of
    /// Jira. Taken from the flag, since an offline dry run has no client.
    fn print_no_notify_preview(&self) {
        if self.no_notify {
            safe_println!("\n{NO_NOTIFY_LINE}");
        }
    }

    /// Shows a write that carries no document. A body is compared with the
    /// issue's description, and `--set-field` values are resolved against its
    /// edit screen, as the write would do both; without either nothing is
    /// read, and only the site of a pasted URL is checked. Returns whether the
    /// write may send anything.
    async fn dry_run_without_document<F>(
        &self,
        body_adf: Option<&AdfDocument>,
        scalars: &Scalars,
        make_client: F,
    ) -> Result<bool>
    where
        F: FnOnce() -> Result<AtlassianClient>,
    {
        let (compared, fields) = match body_adf {
            // `--set-field` is refused with a raw body, so the client is only
            // needed for the comparison.
            Some(adf) => (
                self.dry_run_comparison(adf, make_client).await?,
                Some(std::collections::BTreeMap::new()),
            ),
            None => (None, self.dry_run_fields(scalars, make_client).await?),
        };
        print_jira_fields_dry_run(
            &self.key,
            body_adf,
            compared,
            self.assignee.as_deref(),
            self.reporter.as_deref(),
            match &fields {
                Some(fields) => FieldPreview::Resolved(fields),
                None => FieldPreview::Unchecked {
                    scalars,
                    sections: &[],
                },
            },
        )?;
        let sends_body = body_adf.is_some() && compared.is_none_or(DescriptionEffect::sends);
        // Fields that could not be checked are taken to be sent.
        let sends_fields = fields.as_ref().is_none_or(|fields| !fields.is_empty());
        Ok(sends_body || sends_fields || self.assignee.is_some() || self.reporter.is_some())
    }

    /// What the write would do with the raw body `adf`, or `None` when the
    /// issue could not be read. An invalid body is not compared: the dry run
    /// rejects it, and stays an offline check of it. Fails on a site the write
    /// would be refused on.
    async fn dry_run_comparison<F>(
        &self,
        adf: &AdfDocument,
        make_client: F,
    ) -> Result<Option<DescriptionEffect>>
    where
        F: FnOnce() -> Result<AtlassianClient>,
    {
        // The schema alone: the references are checked against the issue's.
        let refs = AttachmentRefs::of_doc(adf);
        let Ok(body) = ValidatedAdfDocument::try_new_over(adf.clone(), None, &refs) else {
            return Ok(None);
        };
        match make_client() {
            Ok(client) => {
                client.require_jira_cloud("Editing a Jira issue", ServerDcGap::RichText)?;
                refs.check(&AttachmentRefs::of_description(&client, &self.key, adf).await?)?;
                Ok(DescriptionEffect::read(&client, &self.key, &body).await)
            }
            Err(err) => {
                let err = offline_reason(err)?;
                refs.check(&AttachmentRefs::default())?;
                safe_eprintln!(
                    "warning: {} was not read, so the description was not compared with its \
                     current one: {err:#}",
                    self.key
                );
                Ok(None)
            }
        }
    }

    /// The fields a dry run without a document shows as being sent, keyed by
    /// field ID, less the user fields, which have lines of their own, and a
    /// description that says what the issue's does. `None` when the issue
    /// could not be read to resolve the `--set-field` values.
    async fn dry_run_fields<F>(
        &self,
        scalars: &Scalars,
        make_client: F,
    ) -> Result<Option<std::collections::BTreeMap<String, serde_json::Value>>>
    where
        F: FnOnce() -> Result<AtlassianClient>,
    {
        let mut fields = if scalars.is_empty() {
            // Nothing is read, but a URL given for the issue must still be on
            // the site the write would go to.
            check_unread_pasted_urls(make_client)?;
            std::collections::BTreeMap::new()
        } else {
            match make_client() {
                Ok(client) => {
                    let mut fields = self.explicit_fields(&client, scalars, &mut None).await?;
                    check_new_parent(&client, &self.key, &fields).await?;
                    // As the write does; the preview then lists what is sent.
                    compare_description_field(&client, &self.key, &mut fields).await?;
                    check_field_values(&client, &self.key, &fields).await?;
                    fields
                }
                // The rest of the input can still be checked offline.
                Err(err) => {
                    let err = offline_reason(err)?;
                    check_parent_input(None, scalars)?;
                    safe_eprintln!(
                        "warning: the issue was not read ({err:#}); --set-field values were not \
                         validated"
                    );
                    return Ok(None);
                }
            }
        };
        if self.assignee.is_some() {
            fields.remove("assignee");
        }
        if self.reporter.is_some() {
            fields.remove("reporter");
        }
        Ok(Some(fields))
    }

    /// Makes every check of the write of the document `input` that needs no
    /// upload, reading the issue as the write does and writing nothing.
    async fn check_document(
        &self,
        input: &str,
        scalars: &Scalars,
        client: &AtlassianClient,
    ) -> Result<()> {
        let document = JiraDocument::parse(input)?;
        let adf = markdown_to_adf(&document.body)?;
        check_marks(&adf)?;
        let refs = AttachmentRefs::of_doc(&adf);
        ValidatedAdfDocument::try_new_over(adf.clone(), Some(&document.body), &refs)?;
        client.require_jira_cloud("Editing a Jira issue", ServerDcGap::RichText)?;
        let (current, plan, _) = self.plan_document(client, &document, scalars, &adf).await?;
        refs.check(&AttachmentRefs::of_stored(current.description_adf.as_ref()))?;
        check_new_parent(client, &current.key, &plan.fields).await
    }

    /// Reads the issue and plans the write of `document`, its body converted
    /// to `adf`.
    async fn plan_document(
        &self,
        client: &AtlassianClient,
        document: &JiraDocument,
        scalars: &Scalars,
        adf: &AdfDocument,
    ) -> Result<(JiraIssue, FieldPlan, ApiFields)> {
        let mut editmeta = None;
        let explicit = self.explicit_fields(client, scalars, &mut editmeta).await?;
        // Issue #187: one of the two would be silently lost.
        if explicit.contains_key("description") {
            anyhow::bail!(DESCRIPTION_TWICE);
        }
        // A `--set-field` value is compared with, and shown next to, the
        // issue's current value, which only a read of every field includes.
        let selection = if scalars.is_empty() {
            document.field_selection()
        } else {
            FieldSelection::All
        };
        let current = client.get_issue_with_fields(&self.key, selection).await?;
        let mut plan = plan_document_fields(
            client,
            &self.key,
            document,
            &current,
            &explicit,
            &mut editmeta,
        )
        .await?;
        // Issue #486: an unchanged body is not sent, so the issue's history
        // records no description change, and a `null` one stays `null`.
        plan.set_description(DescriptionEffect::of(&current, adf)?, &current);
        check_read_digest(
            document,
            &current,
            client.instance_url(),
            &mut plan,
            &explicit,
            self.overwrite_changed_fields,
        )?;
        Ok((current, plan, explicit))
    }

    /// Writes a JFM document: its body as the description, plus every writable
    /// frontmatter field that differs from the issue. `uploaded` images were
    /// uploaded for it, which the question before the write says.
    async fn write_document<F, C>(
        &self,
        document: &JiraDocument,
        scalars: &Scalars,
        make_client: F,
        uploaded: usize,
        confirm: C,
    ) -> Result<()>
    where
        F: FnOnce() -> Result<AtlassianClient>,
        C: FnOnce(&str) -> Result<bool>,
    {
        let adf = markdown_to_adf(&document.body)?;
        check_marks(&adf)?;
        // Checked against the description once the issue is read.
        let refs = AttachmentRefs::of_doc(&adf);

        let client = if self.dry_run {
            match make_client() {
                Ok(client) => client,
                // A dry run stays usable as an offline check of the document;
                // it just cannot say which values differ from the issue.
                Err(err) => {
                    let err = offline_reason(err)?;
                    // Names cannot be resolved offline; catch the plain one.
                    if scalars
                        .keys()
                        .any(|name| name.eq_ignore_ascii_case("description"))
                    {
                        anyhow::bail!(DESCRIPTION_TWICE);
                    }
                    check_parent_input(document.frontmatter.parent.as_deref(), scalars)?;
                    refs.check(&AttachmentRefs::default())?;
                    safe_eprintln!(
                        "warning: the current issue was not read ({err:#}); showing the \
                         document's values rather than the changes"
                    );
                    print_jira_offline_dry_run(
                        &self.key,
                        &adf,
                        document,
                        self.assignee.as_deref(),
                        self.reporter.as_deref(),
                        scalars,
                    )?;
                    self.print_no_notify_preview();
                    return Ok(());
                }
            }
        } else {
            // Validate before the first request is made.
            ValidatedAdfDocument::try_new_over(adf.clone(), Some(&document.body), &refs)?;
            make_client()?
        };

        let (current, plan, explicit) =
            self.plan_document(&client, document, scalars, &adf).await?;
        let stored = AttachmentRefs::of_stored(current.description_adf.as_ref());
        refs.check(&stored)?;

        if self.dry_run {
            check_new_parent(&client, &current.key, &plan.fields).await?;
            print_jira_document_dry_run(&self.key, &plan, &adf, &document.body)?;
            // Of a write that would send nothing, there is nothing to ask.
            if plan.description.sends() || !plan.fields.is_empty() {
                self.print_no_notify_preview();
            }
            return Ok(());
        }

        let validated = ValidatedAdfDocument::try_new_over(adf, Some(&document.body), &stored)?;
        let description = plan.description.sends().then_some(&validated);
        let prompt = apply_prompt(uploaded, &self.key);
        // A change made while the question was open is seen by reading again.
        let recheck = Recheck {
            seen: &current,
            explicit: &explicit,
            overwrite: self.overwrite_changed_fields,
        };
        run_write_jira_document_asking(
            &self.key,
            description,
            &plan,
            self.force,
            &client,
            Some(recheck),
            || confirm(&prompt),
        )
        .await
    }

    /// Resolves `--set-field`, `--assignee` and `--reporter` to API values.
    async fn explicit_fields(
        &self,
        client: &AtlassianClient,
        scalars: &Scalars,
        editmeta: &mut Option<EditMeta>,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>> {
        let mut resolved = if scalars.is_empty() {
            std::collections::BTreeMap::new()
        } else {
            let meta = editmeta.insert(client.get_editmeta(&self.key).await?);
            let fields = resolve_naming_held(client, &self.key, scalars, meta)
                .await
                .map_err(on_edit_screen)?;
            check_unlisted_ids(client, WriteTarget::Issue(&self.key), meta, &fields).await?;
            fields
        };

        check_explicit_parent(&self.key, &resolved, editmeta.as_ref())?;

        // Layer typed user-field knobs on top, rejecting collisions with
        // anything already resolved into the same JIRA field id.
        apply_user_field_overrides(
            &mut resolved,
            self.assignee.as_deref(),
            self.reporter.as_deref(),
            "`--set-field` of the same name",
        )?;
        Ok(resolved)
    }

    #[cfg(test)]
    async fn execute_with_client(self, client: AtlassianClient) -> Result<()> {
        self.dispatch(move || Ok(client)).await
    }
}

/// Checks a new parent among `fields`, those a write of `key` would send, as a
/// dry run does: the write itself leaves it to Jira.
pub(crate) async fn check_new_parent(
    client: &AtlassianClient,
    key: &str,
    fields: &std::collections::BTreeMap<String, serde_json::Value>,
) -> Result<()> {
    match fields.get("parent") {
        Some(parent) => check_changed_parent(client, key, parent, fields.get("issuetype")).await,
        None => Ok(()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::fs;

    fn cmd(key: &str) -> WriteCommand {
        WriteCommand {
            key: key.to_string(),
            file: None,
            format: JiraContentFormat::Jfm,
            no_content: false,
            assignee: None,
            reporter: None,
            set_fields: vec![],
            force: true,
            dry_run: false,
            upload_images: false,
            no_notify: false,
            overwrite_changed_fields: false,
        }
    }

    #[test]
    fn write_command_struct_fields() {
        let mut c = cmd("PROJ-1");
        c.file = Some("input.md".to_string());
        assert_eq!(c.key, "PROJ-1");
        assert!(c.force);
        assert!(!c.dry_run);
    }

    #[test]
    fn dry_run_does_not_call_api() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        let content =
            "---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: Test\n---\n\nBody content\n";
        fs::write(&file_path, content).unwrap();

        let mut c = cmd("PROJ-1");
        c.file = Some(file_path.to_str().unwrap().to_string());
        c.force = false;
        c.dry_run = true;

        // Without credentials the dry run still previews the document.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(c.dispatch(no_credentials));
        assert!(result.is_ok());
    }

    #[test]
    fn a_dry_run_refuses_a_user_flag_that_is_not_an_account_id() {
        // Even a dry run that builds no fields checks them, offline
        // (issue #384).
        for (assignee, reporter, field) in [
            (Some("carol2"), None, "assignee"),
            (None, Some("-1"), "reporter"),
        ] {
            let mut c = cmd("PROJ-1");
            c.no_content = true;
            c.dry_run = true;
            c.assignee = assignee.map(String::from);
            c.reporter = reporter.map(String::from);
            let rt = tokio::runtime::Runtime::new().unwrap();
            let err = rt
                .block_on(c.dispatch(no_credentials))
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with(&format!("`{field}` ")) && err.contains("is not an account ID"),
                "{err}"
            );
        }
    }

    #[test]
    fn set_field_with_adf_format_errors() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.json");
        fs::write(&file_path, r#"{"version":1,"type":"doc","content":[]}"#).unwrap();

        let mut c = cmd("PROJ-1");
        c.file = Some(file_path.to_str().unwrap().to_string());
        c.format = JiraContentFormat::Adf;
        c.set_fields = vec!["Priority=High".to_string()];
        c.dry_run = true;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt.block_on(c.execute()).unwrap_err();
        assert!(err
            .to_string()
            .contains("--set-field is only supported with --format jfm"));
    }

    #[test]
    fn user_flags_accept_the_automatic_assignee() {
        for args in [
            ["--assignee", "-1", "--reporter", "-1"].as_slice(),
            &["--assignee=-1", "--reporter=-1"],
        ] {
            let parsed = WriteCommand::try_parse_from(
                ["write", "PROJ-1"].into_iter().chain(args.iter().copied()),
            )
            .unwrap();
            assert_eq!(parsed.assignee.as_deref(), Some("-1"));
            assert_eq!(parsed.reporter.as_deref(), Some("-1"));
        }
        // Another flag is still not taken for a value.
        for flag in ["--assignee", "--reporter"] {
            assert!(WriteCommand::try_parse_from(["write", "PROJ-1", flag, "--force"]).is_err());
        }
    }

    #[test]
    fn invalid_set_field_syntax_errors() {
        let mut c = cmd("PROJ-1");
        c.set_fields = vec!["no-equals-sign".to_string()];
        c.dry_run = true;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt.block_on(c.execute()).unwrap_err();
        assert!(err.to_string().contains("expected --set-field"));
    }

    #[tokio::test]
    async fn a_set_field_name_given_twice_is_refused_before_any_request() {
        // Issue #628.
        for dry_run in [false, true] {
            let mut c = cmd("PROJ-1");
            c.set_fields = vec!["Team=A".to_string(), "Team=B".to_string()];
            c.dry_run = dry_run;
            let err = c
                .dispatch(|| panic!("no client is needed"))
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("gives `Team` more than once"),
                "{err}"
            );
        }
    }

    #[test]
    fn dry_run_with_set_field_prints_custom_fields() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        let content = "---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: T\n---\n\nBody\n";
        fs::write(&file_path, content).unwrap();

        let mut c = cmd("PROJ-1");
        c.file = Some(file_path.to_str().unwrap().to_string());
        c.set_fields = vec!["Priority=High".to_string()];
        c.force = false;
        c.dry_run = true;

        let rt = tokio::runtime::Runtime::new().unwrap();
        assert!(rt.block_on(c.dispatch(no_credentials)).is_ok());
    }

    fn no_credentials() -> Result<AtlassianClient> {
        anyhow::bail!("no credentials configured")
    }

    /// Runs a fields-only dry run against an edit screen with one option
    /// field, and returns its result with the requests made.
    async fn fields_only_dry_run(field: &str) -> (Result<()>, Vec<wiremock::Request>) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/editmeta",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({ "fields": {
                    "customfield_10001": {
                        "name": "Flagged",
                        "schema": {"type": "array", "items": "option"},
                        "allowedValues": [{"value": "Impediment"}]
                    }
                }}),
            ))
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();

        let mut c = cmd("PROJ-1");
        c.set_fields = vec![field.to_string()];
        c.assignee = Some("000000000000000000abc123".to_string());
        c.force = false;
        c.dry_run = true;
        let result = c.execute_with_client(client).await;
        (result, server.received_requests().await.unwrap())
    }

    #[tokio::test]
    async fn fields_only_dry_run_checks_set_fields_against_the_edit_screen() {
        let (result, requests) = fields_only_dry_run("Flagged=Impediment").await;
        result.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method.as_str(), "GET");
    }

    #[tokio::test]
    async fn fields_only_dry_run_takes_an_empty_value_as_a_clear() {
        // Issue #414: the empty list value was refused before any request.
        let (result, requests) = fields_only_dry_run("Flagged=").await;
        result.unwrap();
        assert_eq!(requests.len(), 1);

        // And the preview shows the list emptied.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/editmeta",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({ "fields": {
                    "customfield_10001": {
                        "name": "Flagged",
                        "schema": {"type": "array", "items": "option"},
                        "allowedValues": [{"value": "Impediment"}]
                    }
                }}),
            ))
            .mount(&server)
            .await;
        let mut c = cmd("PROJ-1");
        c.set_fields = vec!["Flagged=".to_string()];
        c.dry_run = true;
        let scalars = parse_set_fields(&c.set_fields).unwrap();
        let fields = c
            .dry_run_fields(&scalars, || Ok(mock_client(&server.uri())))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fields["customfield_10001"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn a_dry_run_refuses_a_parent_the_write_could_not_send() {
        // Issue #654: a sub-task cannot lose its parent, and a parent is a key.
        for (field, wanted) in [
            ("parent=", "`parent` is required on PROJ-1's edit screen"),
            (
                "parent=https://example.atlassian.net/browse/PROJ-2",
                "`parent` takes an issue key, not a URL",
            ),
        ] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(
                    "/rest/api/3/issue/PROJ-1/editmeta",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({ "fields": {"parent": {
                        "name": "Parent", "required": true,
                        "schema": {"type": "issuelink", "system": "parent"}
                    }}}),
                ))
                .mount(&server)
                .await;
            let mut c = cmd("PROJ-1");
            c.set_fields = vec![field.to_string()];
            c.dry_run = true;
            let client = mock_client(&server.uri());
            let err = c.execute_with_client(client).await.unwrap_err();
            let err = format!("{err:#}");
            assert!(err.contains(wanted), "{field}: {err}");
        }
    }

    /// `jira write PROJ-1 --no-content --set-field parent=PROJ-9`, where
    /// `PROJ-9` does not exist.
    async fn write_missing_parent(dry_run: bool) -> (Result<()>, Vec<wiremock::Request>) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/editmeta",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({ "fields": {"parent": {
                    "name": "Parent", "schema": {"type": "issuelink", "system": "parent"}
                }}}),
            ))
            .mount(&server)
            .await;
        crate::test_support::mount_issue_place(&server, "PROJ-1", "Task").await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-9"))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let mut c = cmd("PROJ-1");
        c.no_content = true;
        c.set_fields = vec!["parent=PROJ-9".to_string()];
        c.dry_run = dry_run;
        c.force = true;
        let result = c.execute_with_client(mock_client(&server.uri())).await;
        (result, server.received_requests().await.unwrap())
    }

    #[tokio::test]
    async fn a_dry_run_reads_a_new_parent_and_the_write_leaves_it_to_jira() {
        // Issue rust-works/jiraiya#674.
        let (result, requests) = write_missing_parent(true).await;
        let err = result.unwrap_err().to_string();
        assert_eq!(
            err,
            "the parent PROJ-9 does not exist, or you cannot see it"
        );
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));

        let (result, requests) = write_missing_parent(false).await;
        result.unwrap();
        let sent: Vec<&str> = requests.iter().map(|r| r.method.as_str()).collect();
        assert_eq!(sent, ["GET", "PUT"]);
    }

    #[tokio::test]
    async fn a_document_dry_run_refuses_a_parent_that_cannot_hold_the_issue() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_document(&dir, "key: PROJ-1\nsummary: Old\nparent: PROJ-2\n");
        let server = wiremock::MockServer::start().await;
        mount_issue(&server, "Old").await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/editmeta",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({ "fields": {"parent": {
                    "name": "Parent", "schema": {"type": "issuelink", "system": "parent"}
                }}}),
            ))
            .mount(&server)
            .await;
        crate::test_support::mount_issue_place(&server, "PROJ-1", "Task").await;
        crate::test_support::mount_issue_place(&server, "PROJ-2", "Story").await;

        let mut c = cmd("PROJ-1");
        c.file = Some(path);
        c.dry_run = true;
        let err = c
            .execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap_err()
            .to_string();

        assert!(
            err.starts_with("PROJ-2 cannot be the parent of a Task: it is a Story"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn fields_only_dry_run_rejects_what_the_write_would_reject() {
        for (field, wanted) in [
            ("Flagged=Bogus", "'Bogus' is not an allowed option"),
            ("Nope=1", "Unknown custom field 'Nope'"),
        ] {
            let (result, requests) = fields_only_dry_run(field).await;
            let err = format!("{:#}", result.unwrap_err());
            assert!(err.contains(wanted), "{field}: {err}");
            assert_eq!(requests.len(), 1);
        }
    }

    #[tokio::test]
    async fn document_dry_run_with_set_field_reads_the_fields_it_shows() {
        // Issue #88: the current value of an explicitly set custom field
        // showed as `(not read)`, since only the standard fields were read.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "key": "PROJ-1",
                    "fields": {
                        "summary": "T",
                        "customfield_10001": [{"value": "Impediment"}]
                    },
                    "names": {"customfield_10001": "Flagged"}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/editmeta",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({ "fields": {
                    "customfield_10001": {
                        "name": "Flagged",
                        "schema": {"type": "array", "items": "option"},
                        "allowedValues": [{"value": "Impediment"}]
                    }
                }}),
            ))
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        fs::write(
            &file_path,
            "---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: T\n---\n\nBody\n",
        )
        .unwrap();

        let mut c = cmd("PROJ-1");
        c.file = Some(file_path.to_str().unwrap().to_string());
        c.set_fields = vec!["Flagged=Impediment".to_string()];
        c.dry_run = true;
        c.execute_with_client(client).await.unwrap();

        let requests = server.received_requests().await.unwrap();
        let read = requests
            .iter()
            .find(|r| r.url.path() == "/rest/api/3/issue/PROJ-1")
            .unwrap();
        let fields = read
            .url
            .query_pairs()
            .find(|(k, _)| k == "fields")
            .unwrap()
            .1
            .into_owned();
        assert_eq!(fields, "*all");
    }

    #[tokio::test]
    async fn dry_run_with_only_user_fields_reads_nothing() {
        let mut c = cmd("PROJ-1");
        c.assignee = Some("000000000000000000abc123".to_string());
        c.dry_run = true;
        c.dispatch(|| panic!("no value needs the site to check it"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn adf_dry_run_rejects_a_description_the_write_would_reject() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("bad.json");
        fs::write(
            &file_path,
            r#"{"version":1,"type":"doc","content":[{"type":"panel","attrs":{"panelType":"info"},"content":[{"type":"expand","attrs":{},"content":[{"type":"paragraph"}]}]}]}"#,
        )
        .unwrap();

        let mut c = cmd("PROJ-1");
        c.file = Some(file_path.to_str().unwrap().to_string());
        c.format = JiraContentFormat::Adf;
        c.dry_run = true;
        let err = c.dispatch(no_credentials).await.unwrap_err();
        assert!(err.to_string().contains("ADF validation failed"), "{err}");
    }

    #[test]
    fn dry_run_adf_format() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.json");
        let adf_json = r#"{"version":1,"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Hello"}]}]}"#;
        fs::write(&file_path, adf_json).unwrap();

        let mut c = cmd("PROJ-1");
        c.file = Some(file_path.to_str().unwrap().to_string());
        c.format = JiraContentFormat::Adf;
        c.force = false;
        c.dry_run = true;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(c.dispatch(no_credentials));
        assert!(result.is_ok());
    }

    #[test]
    fn no_content_without_other_changes_errors() {
        let mut c = cmd("PROJ-1");
        c.no_content = true;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt.block_on(c.execute()).unwrap_err();
        assert!(err.to_string().contains("nothing to update"));
    }

    #[test]
    fn dry_run_no_content_with_assignee() {
        let mut c = cmd("PROJ-1");
        c.no_content = true;
        c.assignee = Some("000000000000000000abc123".to_string());
        c.force = false;
        c.dry_run = true;

        let rt = tokio::runtime::Runtime::new().unwrap();
        assert!(rt.block_on(c.execute()).is_ok());
    }

    #[test]
    fn dry_run_no_content_with_empty_assignee_unassigns() {
        let mut c = cmd("PROJ-1");
        c.no_content = true;
        c.assignee = Some(String::new());
        c.force = false;
        c.dry_run = true;

        let rt = tokio::runtime::Runtime::new().unwrap();
        assert!(rt.block_on(c.execute()).is_ok());
    }

    #[test]
    fn dry_run_no_content_with_reporter() {
        let mut c = cmd("PROJ-1");
        c.no_content = true;
        c.reporter = Some("000000000000000000ae0123".to_string());
        c.force = false;
        c.dry_run = true;

        let rt = tokio::runtime::Runtime::new().unwrap();
        assert!(rt.block_on(c.execute()).is_ok());
    }

    // ── execute_with_client (real-write paths) ────────────────────────

    #[test]
    fn a_description_with_a_mark_jira_refuses_is_refused_before_anything_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let adf = dir.path().join("rule.json");
        fs::write(
            &adf,
            r#"{"version":1,"type":"doc","content":[
                {"type":"rule","marks":[{"type":"breakout","attrs":{"mode":"wide"}}]}]}"#,
        )
        .unwrap();
        let jfm = dir.path().join("rule.md");
        fs::write(
            &jfm,
            "---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: S\n---\n\n***\n{breakout=wide}\n",
        )
        .unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        for (file, format) in [
            (&adf, JiraContentFormat::Adf),
            (&jfm, JiraContentFormat::Jfm),
        ] {
            for dry_run in [false, true] {
                let mut c = cmd("PROJ-1");
                c.file = Some(file.to_str().unwrap().to_string());
                c.format = format;
                c.dry_run = dry_run;
                // A client that was asked for would fail with another error.
                let err = rt.block_on(c.dispatch(no_credentials)).unwrap_err();
                assert!(err.to_string().contains("`breakout` on a `rule`"), "{err}");
            }
        }
    }

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    fn write_adf_file(dir: &tempfile::TempDir, body: &str) -> String {
        let p = dir.path().join("issue.json");
        let json = format!(
            r#"{{"version":1,"type":"doc","content":[{{"type":"paragraph","content":[{{"type":"text","text":"{body}"}}]}}]}}"#
        );
        fs::write(&p, json).unwrap();
        p.to_str().unwrap().to_string()
    }

    fn write_jfm_file(dir: &tempfile::TempDir, body: &str) -> String {
        let p = dir.path().join("issue.md");
        let content =
            format!("---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: T\n---\n\n{body}\n");
        fs::write(&p, content).unwrap();
        p.to_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn execute_adf_body_no_parent_sends_description_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_adf_file(&dir, "Hello");

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut c = cmd("PROJ-1");
        c.file = Some(path);
        c.format = JiraContentFormat::Adf;
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn execute_adf_body_fills_the_task_ids_jira_requires() {
        // Issue rust-works/jiraiya#312: Jira refuses a task or decision list
        // or item without a `localId`, as Confluence returns some, so the
        // write sends `""`, which both accept.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("issue.json");
        fs::write(
            &path,
            r#"{"version":1,"type":"doc","content":[{"type":"taskList","content":[{"type":"taskItem","attrs":{"state":"TODO","localId":null},"content":[{"type":"text","text":"t"}]}]},{"type":"decisionList","attrs":{"localId":"kept"},"content":[{"type":"decisionItem","attrs":{"state":"DECIDED"},"content":[{"type":"text","text":"d"}]}]}]}"#,
        )
        .unwrap();

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut c = cmd("PROJ-1");
        c.file = Some(path.to_str().unwrap().to_string());
        c.format = JiraContentFormat::Adf;
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        let put = requests
            .iter()
            .find(|r| r.method == wiremock::http::Method::PUT)
            .unwrap();
        let sent: serde_json::Value = put.body_json().unwrap();
        let content = &sent["fields"]["description"]["content"];
        assert_eq!(content[0]["attrs"], serde_json::json!({"localId": ""}));
        assert_eq!(
            content[0]["content"][0]["attrs"],
            serde_json::json!({"state": "TODO", "localId": ""})
        );
        assert_eq!(content[1]["attrs"], serde_json::json!({"localId": "kept"}));
        assert_eq!(
            content[1]["content"][0]["attrs"],
            serde_json::json!({"state": "DECIDED", "localId": ""})
        );
    }

    #[tokio::test]
    async fn execute_send_path_rejects_invalid_adf_nesting() {
        // Issue #714: when --dry-run is NOT set, the dispatch wraps body_adf
        // in `ValidatedAdfDocument::try_new(...)?` before reaching the API.
        // A body that produces invalid ADF (panel→expand) must short-circuit
        // with a validation error before any HTTP call.
        let dir = tempfile::tempdir().unwrap();
        let path = write_jfm_file(
            &dir,
            ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::",
        );

        let server = wiremock::MockServer::start().await;
        // Intentionally no PUT mock — validation must short-circuit first.

        let mut c = cmd("PROJ-1");
        c.file = Some(path);
        let err = c
            .execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF nesting"));
        assert!(msg.contains("`expand` cannot be a child of `panel`"));
    }

    #[tokio::test]
    async fn execute_jfm_unchanged_frontmatter_sends_description_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_jfm_file(&dir, "Body");

        let server = wiremock::MockServer::start().await;
        mount_issue(&server, "T").await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut c = cmd("PROJ-1");
        c.file = Some(path);
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();

        assert_eq!(sent_field_names(&server).await, ["description"]);
    }

    // ── document frontmatter (issue #14) ──────────────────────────────

    /// Mounts the issue a document is compared against.
    async fn mount_issue(server: &wiremock::MockServer, summary: &str) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "key": "PROJ-1",
                    "fields": {
                        "summary": summary,
                        "status": {"name": "To Do"},
                        "priority": {"name": "Medium"},
                        "labels": ["old"]
                    }
                })),
            )
            .mount(server)
            .await;
        crate::test_support::mount_project_priorities(server, "PROJ", &["High", "Medium"]).await;
    }

    /// Names of the fields in the one PUT the server received.
    async fn sent_field_names(server: &wiremock::MockServer) -> Vec<String> {
        let requests = server.received_requests().await.unwrap();
        let puts: Vec<_> = requests
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PUT)
            .collect();
        assert_eq!(puts.len(), 1);
        let body: serde_json::Value = puts[0].body_json().unwrap();
        body["fields"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect()
    }

    fn write_document(dir: &tempfile::TempDir, frontmatter: &str) -> String {
        let p = dir.path().join("issue.md");
        let content = format!("---\ntype: jira\ninstance: ''\n{frontmatter}---\n\nBody\n");
        fs::write(&p, content).unwrap();
        p.to_str().unwrap().to_string()
    }

    const EDITED: &str =
        "key: PROJ-1\nsummary: New\nstatus: Done\npriority: High\nlabels:\n- new\n";

    #[tokio::test]
    async fn execute_applies_edited_frontmatter_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_document(&dir, EDITED);

        let server = wiremock::MockServer::start().await;
        mount_issue(&server, "Old").await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {
                    "summary": "New",
                    "priority": {"name": "High"},
                    "labels": ["new"],
                    "description": {
                        "version": 1,
                        "type": "doc",
                        "content": [{
                            "type": "paragraph",
                            "content": [{"type": "text", "text": "Body"}]
                        }]
                    }
                }
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut c = cmd("PROJ-1");
        c.file = Some(path);
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn dry_run_reads_the_issue_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_document(&dir, EDITED);

        let server = wiremock::MockServer::start().await;
        mount_issue(&server, "Old").await;

        let mut c = cmd("PROJ-1");
        c.file = Some(path);
        c.dry_run = true;
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        assert!(requests
            .iter()
            .all(|r| r.method == wiremock::http::Method::GET));
        assert!(!requests.is_empty());
    }

    #[tokio::test]
    async fn dry_run_rejects_invalid_adf_nesting() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_jfm_file(
            &dir,
            ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::",
        );
        let server = wiremock::MockServer::start().await;
        mount_issue(&server, "T").await;

        let mut c = cmd("PROJ-1");
        c.file = Some(path);
        c.dry_run = true;
        let err = c
            .execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("ADF validation failed"));
    }

    #[tokio::test]
    async fn execute_rejects_a_document_for_another_issue() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_document(&dir, "key: PROJ-2\nsummary: T\n");

        let server = wiremock::MockServer::start().await;
        mount_issue(&server, "T").await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;

        let mut c = cmd("PROJ-1");
        c.file = Some(path);
        let err = c
            .execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("PROJ-2"), "{err}");
    }

    #[tokio::test]
    async fn assignee_flag_overrides_the_document() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_document(&dir, "summary: T\nassignee: Somebody Else\n");

        let server = wiremock::MockServer::start().await;
        mount_issue(&server, "T").await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "fields": {"assignee": {"accountId": "000000000000000000abc123"}}
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut c = cmd("PROJ-1");
        c.file = Some(path);
        c.assignee = Some("000000000000000000abc123".to_string());
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn execute_sets_the_reporter_from_the_document_unless_the_flag_overrides_it() {
        const ID: &str = "123456:00000000-0000-0000-0000-00000000000b";
        for (flag, sent) in [
            (None, ID),
            (Some("000000000000000000ae0123"), "000000000000000000ae0123"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = write_document(
                &dir,
                &format!("summary: T\nreporter: Bob\nreporter_account_id: {ID}\n"),
            );
            let server = wiremock::MockServer::start().await;
            mount_issue(&server, "T").await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(
                    "/rest/api/3/issue/PROJ-1/editmeta",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "fields": {"reporter": {"name": "Reporter", "schema": {"type": "user"}}}
                    }),
                ))
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("PUT"))
                .and(wiremock::matchers::body_partial_json(serde_json::json!({
                    "fields": {"reporter": {"accountId": sent}}
                })))
                .respond_with(wiremock::ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;

            let mut c = cmd("PROJ-1");
            c.file = Some(path);
            c.reporter = flag.map(str::to_string);
            c.execute_with_client(mock_client(&server.uri()))
                .await
                .unwrap();
            assert_eq!(sent_field_names(&server).await, ["description", "reporter"]);
        }
    }

    // ── execute_with_client tests for assignee / reporter / fields ────

    #[tokio::test]
    async fn execute_no_content_with_assignee_only_sends_put_with_assignee() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {"assignee": {"accountId": "000000000000000000abc123"}}
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut c = cmd("PROJ-1");
        c.no_content = true;
        c.assignee = Some("000000000000000000abc123".to_string());
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn execute_no_content_with_empty_assignee_clears_via_null_payload() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {"assignee": null}
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut c = cmd("PROJ-1");
        c.no_content = true;
        c.assignee = Some(String::new());
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn execute_no_content_with_reporter_sends_put_with_reporter() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {"reporter": {"accountId": "000000000000000000ae0123"}}
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut c = cmd("PROJ-1");
        c.no_content = true;
        c.reporter = Some("000000000000000000ae0123".to_string());
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn execute_assignee_only_no_file_skips_body_via_field_flag() {
        // No file and no `--no-content`: the field-update flag alone signals a
        // fields-only update (the `file.is_none() && other_fields_present`
        // skip-body branch), so the description is left untouched and only the
        // assignee is sent — without blocking on stdin.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {"assignee": {"accountId": "000000000000000000abc123"}}
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut c = cmd("PROJ-1");
        c.assignee = Some("000000000000000000abc123".to_string());
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn execute_jfm_body_with_assignee_sends_combined_payload() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_jfm_file(&dir, "Body line");

        let server = wiremock::MockServer::start().await;
        mount_issue(&server, "T").await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut c = cmd("PROJ-1");
        c.file = Some(path);
        c.assignee = Some("000000000000000000abc123".to_string());
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
    }

    // ── --set-field for rich-text custom fields (issue #866) ──────────

    async fn mount_textarea_editmeta(server: &wiremock::MockServer, key: &str) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/rest/api/3/issue/{key}/editmeta"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "fields": {
                        "customfield_10088": {
                            "name": "Acceptance Criteria",
                            "schema": {
                                "type": "string",
                                "custom": "com.atlassian.jira.plugin.system.customfieldtypes:textarea"
                            }
                        }
                    }
                })),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn execute_set_field_textarea_string_converts_jfm_to_adf() {
        // Issue #866: --set-field NAME=VALUE where VALUE is a JFM string and
        // NAME is a rich-text custom field should auto-convert to ADF rather
        // than rejecting.
        let server = wiremock::MockServer::start().await;
        mount_textarea_editmeta(&server, "PROJ-1").await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {
                    "customfield_10088": {
                        "version": 1,
                        "type": "doc",
                        "content": [{
                            "type": "paragraph",
                            "content": [{"type": "text", "text": "hello world"}]
                        }]
                    }
                }
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut c = cmd("PROJ-1");
        c.no_content = true;
        c.set_fields = vec!["Acceptance Criteria=hello world".to_string()];
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn execute_set_field_textarea_empty_string_clears() {
        let server = wiremock::MockServer::start().await;
        mount_textarea_editmeta(&server, "PROJ-1").await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {"customfield_10088": null}
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut c = cmd("PROJ-1");
        c.no_content = true;
        c.set_fields = vec!["Acceptance Criteria=".to_string()];
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn execute_set_field_empty_value_clears_each_field_type() {
        // Issue #414: `NAME=` failed for an option, list or issue-link field.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/editmeta",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "fields": {
                        "customfield_10001": {
                            "name": "Team",
                            "schema": {
                                "type": "option",
                                "custom": "com.atlassian.jira.plugin.system.customfieldtypes:select"
                            },
                            "allowedValues": [{"value": "Red"}, {"value": "Blue"}]
                        },
                        "customfield_10002": {
                            "name": "Flagged",
                            "schema": {"type": "array", "items": "option"},
                            "allowedValues": [{"value": "Impediment"}]
                        },
                        "customfield_10003": {
                            "name": "Story points",
                            "schema": {"type": "number"}
                        },
                        "parent": {"name": "Parent", "schema": {"type": "issuelink"}}
                    }
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {
                    "customfield_10001": null,
                    "customfield_10002": [],
                    "customfield_10003": null,
                    "parent": null
                }
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut c = cmd("PROJ-1");
        c.no_content = true;
        c.set_fields = ["Team=", "Flagged=", "Story points=", "Parent="]
            .map(String::from)
            .to_vec();
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn execute_set_field_textarea_digits_are_markdown() {
        // `--set-field "Acceptance Criteria=42"` is text, so a rich-text
        // field gets a paragraph saying 42 (YAML once read it as a number,
        // which was refused).
        let server = wiremock::MockServer::start().await;
        mount_textarea_editmeta(&server, "PROJ-1").await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {"customfield_10088": {
                    "version": 1,
                    "type": "doc",
                    "content": [{"type": "paragraph", "content": [{"type": "text", "text": "42"}]}]
                }}
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut c = cmd("PROJ-1");
        c.no_content = true;
        c.set_fields = vec!["Acceptance Criteria=42".to_string()];
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn execute_set_field_sets_user_fields_by_account_id() {
        // Issue #374. The account IDs are invented.
        let (carol, dan) = (
            "123456:00000000-0000-0000-0000-00000000000d",
            "123456:00000000-0000-0000-0000-00000000000e",
        );
        let types = "com.atlassian.jira.plugin.system.customfieldtypes";
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/editmeta",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "fields": {
                        "customfield_20": {"name": "Reviewer", "schema": {"type": "user",
                            "custom": format!("{types}:userpicker")}},
                        "customfield_21": {"name": "Approvers", "schema": {"type": "array",
                            "items": "user", "custom": format!("{types}:multiuserpicker")}}
                    }
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {
                    "customfield_20": {"accountId": carol},
                    "customfield_21": [{"accountId": carol}, {"accountId": dan}]
                }
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut c = cmd("PROJ-1");
        c.no_content = true;
        c.set_fields = vec![
            format!("Reviewer={carol}"),
            format!("Approvers=[{carol}, {dan}]"),
        ];
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();

        // A display name is refused, and nothing more is sent.
        let mut c = cmd("PROJ-1");
        c.no_content = true;
        c.set_fields = vec!["Reviewer=Carol Example".to_string()];
        let err = c
            .execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("\"Carol Example\" is not an account ID"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn execute_set_field_sets_a_version_picker_by_name_or_id() {
        // Issue #404: a name is resolved against the edit screen's versions
        // and the version is sent by ID.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/editmeta",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "fields": {
                        "customfield_30": {"name": "Target version", "schema": {
                            "type": "version",
                            "custom": "com.atlassian.jira.plugin.system.customfieldtypes:version"},
                            "allowedValues": [
                                {"id": "10200", "name": "1.0"},
                                {"id": "10201", "name": "2.0"}
                            ]}
                    }
                })),
            )
            .mount(&server)
            .await;
        for (value, id) in [("2.0", "10201"), ("10200", "10200")] {
            let put = wiremock::Mock::given(wiremock::matchers::method("PUT"))
                .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
                .and(wiremock::matchers::body_json(serde_json::json!({
                    "fields": {"customfield_30": {"id": id}}
                })))
                .respond_with(wiremock::ResponseTemplate::new(204))
                .expect(1)
                .mount_as_scoped(&server)
                .await;
            let mut c = cmd("PROJ-1");
            c.no_content = true;
            c.set_fields = vec![format!("Target version={value}")];
            c.execute_with_client(mock_client(&server.uri()))
                .await
                .unwrap();
            drop(put);
        }

        // A name the screen does not list is refused, and nothing is sent.
        let mut c = cmd("PROJ-1");
        c.no_content = true;
        c.set_fields = vec!["Target version=3.0".to_string()];
        let err = c
            .execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("\"3.0\" is not one of its options"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn execute_writes_back_a_read_document_with_components_and_versions() {
        // Issue #525: a read written back sends none of the lists, and an
        // edited one is sent by ID.
        use wiremock::matchers::{body_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        crate::test_support::mount_issue_with_named_lists(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": crate::test_support::named_lists_screen()
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {
                    "components": [{"id": "20"}, {"id": "22"}],
                    "versions": [{"id": "10"}, {"id": "12"}]
                }
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let issue = mock_client(&server.uri())
            .get_issue_with_fields("PROJ-1", crate::atlassian::jira_types::FieldSelection::All)
            .await
            .unwrap();
        let read = crate::atlassian::document::issue_to_jfm_document(&issue, &server.uri())
            .unwrap()
            .render()
            .unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        let command = || {
            let mut c = cmd("PROJ-1");
            c.file = Some(file_path.to_str().unwrap().to_string());
            c
        };

        // Unchanged: nothing is sent, and the edit screen is not read.
        fs::write(&file_path, &read).unwrap();
        command()
            .execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();

        // A component swapped, and a version added beside the archived one.
        let edited = read
            .replace("  - API\n", "  - Web\n")
            .replace("    id: '10'\n", "    id: '10'\n  - '2.0'\n");
        assert_ne!(edited, read);
        fs::write(&file_path, edited).unwrap();
        command()
            .execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn execute_set_field_refuses_an_unquoted_decimal_and_takes_it_as_text() {
        // Issue #575: `[2.10]` was sent as the version `2.1`.
        use wiremock::matchers::{body_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": crate::test_support::number_like_names_screen()
            })))
            .mount(&server)
            .await;
        // Only the quoted forms reach the update.
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {"fixVersions": [{"id": "210"}]}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(3)
            .mount(&server)
            .await;
        let write = |set_field: &str| {
            let mut c = cmd("PROJ-1");
            c.no_content = true;
            c.set_fields = vec![set_field.to_string()];
            c.execute_with_client(mock_client(&server.uri()))
        };

        for set_field in ["Fix versions=[2.10]", "Fix versions=[{name: 2.10}]"] {
            let err = write(set_field).await.unwrap_err();
            let err = format!("{err:#}");
            assert!(
                err.contains("the number 2.1 for field 'Fix versions' must be written in quotes"),
                "{set_field}: {err}"
            );
        }
        for set_field in [
            "Fix versions=2.10",
            "Fix versions=[\"2.10\"]",
            "Fix versions=['2.10']",
        ] {
            write(set_field).await.unwrap();
        }
    }

    #[tokio::test]
    async fn execute_set_field_sends_values_as_written_and_refuses_a_field_given_twice() {
        // Issues #593, #594 and #599.
        use wiremock::matchers::{body_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": crate::test_support::typed_values_screen()
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({"fields": {
                "customfield_1": 5,
                "customfield_10": "2024",
                "customfield_11": ["0x10", "+5", "True"]
            }})))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let write = |set_fields: &[&str]| {
            let mut c = cmd("PROJ-1");
            c.no_content = true;
            c.set_fields = set_fields.iter().map(ToString::to_string).collect();
            c.execute_with_client(mock_client(&server.uri()))
        };

        write(&["Points=+5", "Code=2024", "Tags=[0x10, +5, True]"])
            .await
            .unwrap();
        for set_fields in [
            ["Points=5", "customfield_1=8"],
            ["customfield_1=5", "Points=8"],
        ] {
            let err = write(&set_fields).await.unwrap_err();
            assert_eq!(
                err.to_string(),
                "`Points` and `customfield_1` both set field 'Points' (customfield_1); give it \
                 only once"
            );
        }
    }

    #[tokio::test]
    async fn execute_set_field_comma_separated_labels_splits_into_array() {
        // Issue #1172: `--set-field Labels=a,b,c` on an array-typed field
        // must produce the same wire payload as `Labels=[a, b, c]`.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/editmeta",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "fields": {
                        "labels": {
                            "name": "Labels",
                            "schema": {
                                "type": "array",
                                "items": "string",
                                "system": "labels"
                            }
                        }
                    }
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {"labels": ["a", "b", "c"]}
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut c = cmd("PROJ-1");
        c.no_content = true;
        c.set_fields = vec!["Labels=a,b,c".to_string()];
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn execute_assignee_collision_with_set_field_errors() {
        // `--set-field` resolving to the `assignee` field id PLUS a typed
        // `--assignee` must be rejected by `apply_user_field_overrides` rather
        // than silently overriding. The editmeta field name matches the
        // set-field key and uses a resolvable (string) schema so resolution
        // succeeds and the collision is reached at the overrides layer.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/editmeta",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "fields": {
                        "assignee": {
                            "name": "assignee",
                            "schema": {"type": "string"}
                        }
                    }
                })),
            )
            .mount(&server)
            .await;
        // No PUT mock — the collision must short-circuit before any write.

        let mut c = cmd("PROJ-1");
        c.no_content = true;
        c.assignee = Some("0123456789abcdef01234567".to_string());
        c.set_fields = vec!["assignee=set-id".to_string()];

        let err = c
            .execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("collides"), "unexpected error: {msg}");
    }

    // ── the description given twice (issue #187) ──────────────────────

    /// Mounts an edit screen that has the system description field.
    async fn mount_description_editmeta(server: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/editmeta",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "fields": {
                        "description": {
                            "name": "Description",
                            "schema": {"type": "string", "system": "description"}
                        }
                    }
                })),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn document_with_set_field_description_is_rejected() {
        // `--set-field Description=...` used to replace the document body
        // silently, and the dry run showed the body that would not be written.
        for dry_run in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = write_jfm_file(&dir, "from the body");
            let server = wiremock::MockServer::start().await;
            mount_issue(&server, "T").await;
            mount_description_editmeta(&server).await;

            let mut c = cmd("PROJ-1");
            c.file = Some(path);
            c.set_fields = vec!["Description=from set-field".to_string()];
            c.dry_run = dry_run;
            let err = c
                .execute_with_client(mock_client(&server.uri()))
                .await
                .unwrap_err();
            assert!(
                err.to_string()
                    .contains("which the document body already supplies"),
                "dry_run={dry_run}: {err}"
            );
            // Only the edit screen is read, to resolve the name.
            let requests = server.received_requests().await.unwrap();
            let paths: Vec<_> = requests.iter().map(|r| r.url.path()).collect();
            assert_eq!(paths, ["/rest/api/3/issue/PROJ-1/editmeta"]);
        }
    }

    #[tokio::test]
    async fn an_offline_dry_run_refuses_a_parent_url() {
        let dir = tempfile::tempdir().unwrap();
        let url = "https://example.atlassian.net/browse/PROJ-2";
        let file = dir.path().join("issue.md");
        fs::write(
            &file,
            format!(
                "---\ntype: jira\ninstance: https://example.atlassian.net\nkey: PROJ-1\n\
                 summary: S\nparent: {url}\n---\n\nBody\n"
            ),
        )
        .unwrap();
        let mut document = cmd("PROJ-1");
        document.file = Some(file.to_str().unwrap().to_string());
        let mut fields_only = cmd("PROJ-1");
        fields_only.no_content = true;
        fields_only.set_fields = vec![format!("parent={url}")];
        for mut c in [document, fields_only] {
            c.dry_run = true;
            let err = c.dispatch(no_credentials).await.unwrap_err();
            assert!(err.to_string().contains("not a URL"), "{err}");
        }
    }

    #[tokio::test]
    async fn offline_document_dry_run_with_set_field_description_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = cmd("PROJ-1");
        c.file = Some(write_jfm_file(&dir, "from the body"));
        c.set_fields = vec!["description=from set-field".to_string()];
        c.dry_run = true;
        let err = c.dispatch(no_credentials).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("which the document body already supplies"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn set_field_description_without_a_document_is_written() {
        let server = wiremock::MockServer::start().await;
        mount_description_editmeta(&server).await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {
                    "description": {
                        "version": 1,
                        "type": "doc",
                        "content": [{
                            "type": "paragraph",
                            "content": [{"type": "text", "text": "from set-field"}]
                        }]
                    }
                }
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let mut c = cmd("PROJ-1");
        c.set_fields = vec!["Description=from set-field".to_string()];
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn offline_fields_only_dry_run_shows_the_values_unchecked() {
        let mut c = cmd("PROJ-1");
        c.set_fields = vec!["Description=from set-field".to_string()];
        c.dry_run = true;
        let scalars = parse_set_fields(&c.set_fields).unwrap();
        // Nothing is resolved, so the preview falls back to the values given.
        assert!(c
            .dry_run_fields(&scalars, no_credentials)
            .await
            .unwrap()
            .is_none());
        c.dispatch(no_credentials).await.unwrap();
    }

    #[tokio::test]
    async fn set_field_description_dry_run_reads_the_edit_screen_and_the_issue() {
        // Issue #201: the dry run resolves the name to the description field,
        // which its output then reports as overwritten.
        let server = wiremock::MockServer::start().await;
        mount_description_editmeta(&server).await;

        let mut c = cmd("PROJ-1");
        c.set_fields = vec!["Description=from set-field".to_string()];
        c.dry_run = true;
        let scalars = parse_set_fields(&c.set_fields).unwrap();
        let fields = c
            .dry_run_fields(&scalars, || Ok(mock_client(&server.uri())))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            fields.keys().collect::<Vec<_>>(),
            ["description"],
            "the preview's description line depends on this key"
        );
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
        // Each dry run reads the edit screen, then the issue, to compare the
        // description (issue rust-works/jiraiya#650); that read fails here.
        let requests = server.received_requests().await.unwrap();
        let calls: Vec<_> = requests
            .iter()
            .map(|r| (r.method.as_str(), r.url.path()))
            .collect();
        let dry_run = [
            ("GET", "/rest/api/3/issue/PROJ-1/editmeta"),
            ("GET", "/rest/api/3/issue/PROJ-1"),
        ];
        assert_eq!(calls, [dry_run, dry_run].concat());
    }

    // ── an unchanged description set as a field (rust-works/jiraiya#650) ──

    /// A write of `--set-field <set>` for each of `sets` to PROJ-1.
    fn fields_write(sets: &[&str]) -> WriteCommand {
        let mut c = cmd("PROJ-1");
        c.set_fields = sets.iter().map(ToString::to_string).collect();
        c
    }

    /// [`mount_description`] with an edit screen that has the description.
    async fn mount_described_issue(description: serde_json::Value) -> wiremock::MockServer {
        let server = mount_description(description).await;
        mount_description_editmeta(&server).await;
        server
    }

    #[tokio::test]
    async fn an_identical_description_field_sends_nothing() {
        for (stored, set) in [
            (stored_body(), "Description=Body"),
            (serde_json::Value::Null, "description="),
        ] {
            let server = mount_described_issue(stored).await;
            // Without `--force` too: there is nothing to confirm.
            for force in [true, false] {
                let mut c = fields_write(&[set]);
                c.force = force;
                c.execute_with_client(mock_client(&server.uri()))
                    .await
                    .unwrap();
            }
            let (methods, puts) = traffic(&server).await;
            assert_eq!(methods, ["GET", "GET", "GET", "GET"], "{set}");
            assert!(puts.is_empty(), "{puts:?}");
        }
    }

    #[tokio::test]
    async fn a_different_description_field_is_sent() {
        for (stored, set) in [
            (serde_json::Value::Null, "description=Body"),
            (stored_body(), "description="),
            (stored_body(), "description=Other"),
        ] {
            let server = mount_described_issue(stored).await;
            let mut c = fields_write(&[set]);
            c.force = true;
            c.execute_with_client(mock_client(&server.uri()))
                .await
                .unwrap();
            let (methods, puts) = traffic(&server).await;
            assert_eq!(methods, ["GET", "GET", "PUT"], "{set}");
            assert!(puts[0].get("description").is_some(), "{puts:?}");
        }
    }

    #[tokio::test]
    async fn an_identical_description_field_is_left_out_beside_a_user_field() {
        let server = mount_described_issue(stored_body()).await;
        let mut c = fields_write(&["description=Body"]);
        c.assignee = Some("000000000000000000abc123".to_string());
        c.force = true;
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
        assert_eq!(
            traffic(&server).await.1,
            [serde_json::json!({"assignee": {"accountId": "000000000000000000abc123"}})]
        );
    }

    #[tokio::test]
    async fn a_description_field_is_sent_when_the_issue_cannot_be_read() {
        let server = wiremock::MockServer::start().await;
        mount_description_editmeta(&server).await;
        mount_put(&server).await;
        let mut c = fields_write(&["description=Body"]);
        c.force = true;
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
        let (methods, puts) = traffic(&server).await;
        assert_eq!(methods, ["GET", "GET", "PUT"]);
        assert!(puts[0]["description"].is_object(), "{puts:?}");
    }

    #[tokio::test]
    async fn a_dry_run_leaves_an_identical_description_field_out() {
        for (set, listed) in [("description=Body", false), ("description=Other", true)] {
            let server = mount_described_issue(stored_body()).await;
            let mut c = fields_write(&[set]);
            c.dry_run = true;
            let scalars = parse_set_fields(&c.set_fields).unwrap();
            let fields = c
                .dry_run_fields(&scalars, || Ok(mock_client(&server.uri())))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(fields.contains_key("description"), listed, "{set}");
            c.execute_with_client(mock_client(&server.uri()))
                .await
                .unwrap();
            assert!(traffic(&server).await.1.is_empty());
        }
    }

    #[tokio::test]
    async fn a_description_field_dry_run_is_refused_on_server_as_the_write_is() {
        use crate::atlassian::jira_deployment::ServerDcUnsupported;
        for dry_run in [false, true] {
            let server = wiremock::MockServer::start().await;
            // Server names the edit screen under its own API version.
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(
                    "/rest/api/2/issue/PROJ-1/editmeta",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "fields": {"description": {
                            "name": "Description",
                            "schema": {"type": "string", "system": "description"}
                        }}
                    }),
                ))
                .mount(&server)
                .await;
            let client = AtlassianClient::with_auth(
                &server.uri(),
                &crate::atlassian::auth::AtlassianAuth::Bearer {
                    token: "pat".into(),
                },
            )
            .unwrap();
            let mut c = fields_write(&["description=Body"]);
            c.dry_run = dry_run;
            c.force = true;
            let err = c.execute_with_client(client).await.unwrap_err();
            assert!(
                err.downcast_ref::<ServerDcUnsupported>().is_some(),
                "dry_run={dry_run}: {err:#}"
            );
            // The edit screen is the only thing read.
            assert_eq!(traffic(&server).await.0, ["GET"]);
        }
    }

    // ── an unchanged description (issue #486) ─────────────────────────

    /// The description `Body` as Jira stores it, with attributes a server
    /// adds that a conversion from JFM does not.
    fn stored_body() -> serde_json::Value {
        serde_json::json!({"type": "doc", "version": 1, "content": [
            {"type": "paragraph", "attrs": {"localId": ""}, "content": [
                {"type": "text", "text": "Bo"},
                {"type": "text", "text": "dy", "marks": []}
            ]}
        ]})
    }

    /// Writes a document with `labels` and `body` to an issue whose
    /// description is `description`. Returns the fields of each PUT sent.
    async fn write_over(
        description: Option<serde_json::Value>,
        labels: &str,
        body: &str,
    ) -> Vec<serde_json::Value> {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("issue.md");
        let content = format!(
            "---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: T\nlabels: [{labels}]\n---\n\n{body}"
        );
        fs::write(&p, content).unwrap();

        let server = wiremock::MockServer::start().await;
        let mut fields = serde_json::json!({"summary": "T", "labels": ["old"]});
        if let Some(description) = description {
            fields["description"] = description;
        }
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "PROJ-1", "fields": fields})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let mut c = cmd("PROJ-1");
        c.file = Some(p.to_str().unwrap().to_string());
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PUT)
            .map(|r| r.body_json::<serde_json::Value>().unwrap()["fields"].clone())
            .collect()
    }

    #[tokio::test]
    async fn an_unchanged_document_sends_nothing() {
        assert!(write_over(Some(stored_body()), "old", "Body\n")
            .await
            .is_empty());
    }

    #[tokio::test]
    async fn a_labels_change_leaves_an_unchanged_description_out() {
        assert_eq!(
            write_over(Some(stored_body()), "new", "Body\n").await,
            [serde_json::json!({"labels": ["new"]})]
        );
    }

    #[tokio::test]
    async fn an_empty_body_leaves_a_missing_description_missing() {
        assert!(write_over(None, "old", "").await.is_empty());
        assert_eq!(
            write_over(None, "new", "\n").await,
            [serde_json::json!({"labels": ["new"]})]
        );
        // An empty document is no description either.
        let empty = serde_json::json!({"type": "doc", "version": 1, "content": []});
        assert!(write_over(Some(empty), "old", "").await.is_empty());
    }

    #[tokio::test]
    async fn a_changed_body_is_sent() {
        let sent = write_over(Some(stored_body()), "old", "New body\n").await;
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0]["description"]["content"][0]["content"][0]["text"],
            "New body"
        );
        let sent = write_over(None, "old", "New body\n").await;
        assert_eq!(
            sent[0].as_object().unwrap().keys().collect::<Vec<_>>(),
            ["description"]
        );
    }

    #[tokio::test]
    async fn an_emptied_body_clears_the_description() {
        assert_eq!(
            write_over(Some(stored_body()), "old", "").await,
            [serde_json::json!({"description": {"type": "doc", "version": 1, "content": []}})]
        );
    }

    // ── an unchanged raw description (rust-works/jiraiya#544) ─────────

    /// Mounts PROJ-1 with the description `description` (`Null` for none),
    /// and a PUT that succeeds.
    async fn mount_description(description: serde_json::Value) -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"key": "PROJ-1", "fields": {
                    "summary": "T", "description": description
                }}),
            ))
            .mount(&server)
            .await;
        mount_put(&server).await;
        server
    }

    async fn mount_put(server: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(server)
            .await;
    }

    /// The method of each request, in order, and the fields of each PUT.
    async fn traffic(server: &wiremock::MockServer) -> (Vec<String>, Vec<serde_json::Value>) {
        let requests = server.received_requests().await.unwrap();
        let methods = requests.iter().map(|r| r.method.to_string()).collect();
        let puts = requests
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PUT)
            .map(|r| r.body_json::<serde_json::Value>().unwrap()["fields"].clone())
            .collect();
        (methods, puts)
    }

    /// A raw ADF write of the file `json` to PROJ-1.
    fn raw_write(dir: &tempfile::TempDir, json: &str) -> WriteCommand {
        let path = dir.path().join("body.json");
        fs::write(&path, json).unwrap();
        let mut c = cmd("PROJ-1");
        c.file = Some(path.to_str().unwrap().to_string());
        c.format = JiraContentFormat::Adf;
        c
    }

    const BODY: &str = r#"{"version":1,"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Body"}]}]}"#;
    const EMPTY: &str = r#"{"version":1,"type":"doc","content":[]}"#;

    #[tokio::test]
    async fn an_identical_raw_body_sends_nothing() {
        for (stored, written) in [
            (stored_body(), BODY),
            (serde_json::Value::Null, EMPTY),
            (serde_json::Value::Null, "null"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let server = mount_description(stored).await;
            // Without `--force` too: there is nothing to confirm.
            for force in [true, false] {
                let mut c = raw_write(&dir, written);
                c.force = force;
                c.execute_with_client(mock_client(&server.uri()))
                    .await
                    .unwrap();
            }
            assert_eq!(traffic(&server).await.0, ["GET", "GET"], "{written}");
        }
    }

    #[tokio::test]
    async fn a_different_raw_body_is_sent() {
        for (stored, written) in [
            (serde_json::Value::Null, BODY),
            (stored_body(), EMPTY),
            // An attribute that carries content.
            (
                stored_body(),
                r#"{"version":1,"type":"doc","content":[{"type":"paragraph","attrs":{"localId":"mine"},"content":[{"type":"text","text":"Body"}]}]}"#,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let server = mount_description(stored).await;
            raw_write(&dir, written)
                .execute_with_client(mock_client(&server.uri()))
                .await
                .unwrap();
            let (methods, puts) = traffic(&server).await;
            assert_eq!(methods, ["GET", "PUT"], "{written}");
            let sent: serde_json::Value = serde_json::from_str(written).unwrap();
            assert_eq!(puts, [serde_json::json!({"description": sent})]);
        }
    }

    #[tokio::test]
    async fn an_identical_raw_body_is_left_out_of_a_write_with_user_fields() {
        let dir = tempfile::tempdir().unwrap();
        let server = mount_description(stored_body()).await;
        let mut c = raw_write(&dir, BODY);
        c.assignee = Some("000000000000000000abc123".to_string());
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
        assert_eq!(
            traffic(&server).await.1,
            [serde_json::json!({"assignee": {"accountId": "000000000000000000abc123"}})]
        );
    }

    #[tokio::test]
    async fn a_raw_body_is_sent_when_the_issue_cannot_be_read() {
        // Leaving it out by mistake would lose a change.
        for body in [BODY, EMPTY] {
            let dir = tempfile::tempdir().unwrap();
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .respond_with(wiremock::ResponseTemplate::new(403))
                .mount(&server)
                .await;
            mount_put(&server).await;
            raw_write(&dir, body)
                .execute_with_client(mock_client(&server.uri()))
                .await
                .unwrap();
            let sent: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(
                traffic(&server).await.1,
                [serde_json::json!({"description": sent})]
            );
        }
    }

    #[tokio::test]
    async fn a_raw_dry_run_compares_the_body_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let server = mount_description(stored_body()).await;
        for body in [BODY, EMPTY] {
            let mut c = raw_write(&dir, body);
            c.dry_run = true;
            c.execute_with_client(mock_client(&server.uri()))
                .await
                .unwrap();
        }
        assert_eq!(traffic(&server).await.0, ["GET", "GET"]);
    }

    #[tokio::test]
    async fn a_raw_dry_run_stands_when_the_issue_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let server = wiremock::MockServer::start().await;
        let mut c = raw_write(&dir, BODY);
        c.dry_run = true;
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
        assert_eq!(traffic(&server).await.0, ["GET"]);
    }

    /// The assignee is not what keeps a document write from a Server or Data
    /// Center site (issue #986): the whole write is, as a rich-text one. It
    /// is refused before a request is made, the lookup of the assignee
    /// included.
    #[tokio::test]
    async fn a_document_with_an_assignee_is_refused_on_server_before_any_request() {
        use crate::atlassian::jira_deployment::ServerDcUnsupported;
        let dir = tempfile::tempdir().unwrap();
        let server = wiremock::MockServer::start().await;
        for frontmatter in [
            "key: PROJ-1\nsummary: New\nassignee: Bob Example\n",
            "key: PROJ-1\nsummary: New\nassignee_account_id: bob\n",
        ] {
            for dry_run in [false, true] {
                let client = AtlassianClient::with_auth(
                    &server.uri(),
                    &crate::atlassian::auth::AtlassianAuth::Bearer {
                        token: "pat".into(),
                    },
                )
                .unwrap();
                let mut c = cmd("PROJ-1");
                c.file = Some(write_document(&dir, frontmatter));
                c.dry_run = dry_run;
                let err = c.execute_with_client(client).await.unwrap_err();
                assert_eq!(
                    err.downcast_ref::<ServerDcUnsupported>().map(|e| e.gap),
                    Some(ServerDcGap::RichText),
                    "{err:#}"
                );
            }
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_raw_write_and_its_dry_run_are_refused_on_server_before_any_request() {
        use crate::atlassian::jira_deployment::ServerDcUnsupported;
        let dir = tempfile::tempdir().unwrap();
        let server = wiremock::MockServer::start().await;
        for dry_run in [false, true] {
            let client = AtlassianClient::with_auth(
                &server.uri(),
                &crate::atlassian::auth::AtlassianAuth::Bearer {
                    token: "pat".into(),
                },
            )
            .unwrap();
            let mut c = raw_write(&dir, BODY);
            c.dry_run = dry_run;
            let err = c.execute_with_client(client).await.unwrap_err();
            assert_eq!(
                err.downcast_ref::<ServerDcUnsupported>(),
                Some(&ServerDcUnsupported {
                    what: "Editing a Jira issue",
                    gap: ServerDcGap::RichText
                }),
                "{err:#}"
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_write_refuses_a_version_the_project_lacks_before_sending() {
        // Issue #576: from `--set-field` and from a document, in a dry run too.
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        crate::test_support::mount_project_values(&server).await;
        crate::test_support::mount_issue_with_named_lists(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": crate::test_support::named_lists_screen()
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        fs::write(
            &file_path,
            "---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: Original\ncustom_fields:\n  \
             Fix versions:\n  - '99'\n---\n",
        )
        .unwrap();

        for dry_run in [true, false] {
            let mut set = cmd("PROJ-1");
            set.no_content = true;
            set.set_fields = vec!["Fix versions=99".to_string()];
            let mut document = cmd("PROJ-1");
            document.file = Some(file_path.to_str().unwrap().to_string());
            for mut command in [set, document] {
                command.dry_run = dry_run;
                let err = command
                    .execute_with_client(mock_client(&server.uri()))
                    .await
                    .unwrap_err();
                assert!(
                    format!("{err:#}").contains("project PROJ has no version with the ID 99"),
                    "{err:#}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_write_names_an_archived_version_the_issue_holds() {
        // rust-works/jiraiya#754: the edit screen lists no archived version, from
        // `--set-field` and from a document.
        use wiremock::matchers::{body_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        crate::test_support::mount_project_values(&server).await;
        crate::test_support::mount_issue_with_named_lists(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fields": crate::test_support::named_lists_screen()
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(body_json(serde_json::json!({
                "fields": {"versions": [{"id": "10"}, {"id": "11"}]}
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(2)
            .mount(&server)
            .await;
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        fs::write(
            &file_path,
            "---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: Original\ncustom_fields:\n  \
             Affects versions:\n  - '0.9'\n  - '1.0'\n---\n",
        )
        .unwrap();
        let mut set = cmd("PROJ-1");
        set.no_content = true;
        set.set_fields = vec!["Affects versions=0.9,1.0".to_string()];
        let mut document = cmd("PROJ-1");
        document.file = Some(file_path.to_str().unwrap().to_string());

        for mut command in [set, document] {
            command.force = true;
            command
                .execute_with_client(mock_client(&server.uri()))
                .await
                .unwrap();
        }
    }

    // ── --upload-images (issues #889 and #891) ──────────────────────

    use crate::atlassian::warnings;
    use crate::test_support::image_upload::{self, body_file, writes, INVALID_BODY};

    const FRONTMATTER: &str = "---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: T\n---\n\n";

    /// What a `jira write --upload-images` of a body did.
    struct Uploading {
        result: Result<()>,
        writes: Vec<String>,
        asked_to_upload: bool,
        questions: Vec<String>,
        warnings: Vec<String>,
        notes: Vec<String>,
    }

    /// Writes `content` with `--upload-images`, saying yes to the upload and
    /// `answer` to the write, or with `--force` when there is no `answer`.
    async fn write_uploading(content: &str, answer: Option<bool>) -> Uploading {
        let server = image_upload::jira().await;
        let (_dir, file) = body_file(content);
        let mut c = cmd("PROJ-1");
        c.file = Some(file);
        c.upload_images = true;
        c.force = answer.is_none();

        let asked = std::sync::atomic::AtomicBool::new(false);
        let approve = |_: &str, _: &[std::path::PathBuf]| {
            asked.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(true)
        };
        let mut questions = Vec::new();
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let (result, warnings, notes) = warnings::collect_with_notes(Box::pin(c.dispatch_asking(
            || Ok(client),
            &approve,
            |question| {
                questions.push(question.to_string());
                Ok(answer.unwrap_or(false))
            },
        )))
        .await;
        Uploading {
            result,
            writes: writes(&server).await,
            asked_to_upload: asked.load(std::sync::atomic::Ordering::SeqCst),
            questions,
            warnings,
            notes,
        }
    }

    /// A refusal of `content` that says `why`, with nothing asked or uploaded.
    async fn assert_refused_before_uploading(content: &str, why: &str) {
        for answer in [None, Some(true)] {
            let written = Box::pin(write_uploading(content, answer)).await;
            let err = format!("{:#}", written.result.unwrap_err());
            assert!(err.contains(why), "{err}");
            assert!(written.writes.is_empty(), "{:?}", written.writes);
            assert!(!written.asked_to_upload);
            assert!(written.notes.is_empty(), "{:?}", written.notes);
        }
    }

    /// The section of a field the edit screen lacks is not written, so none of
    /// its images are uploaded.
    #[tokio::test]
    async fn nothing_is_uploaded_for_a_section_the_write_declines() {
        let server = image_upload::jira().await;
        image_upload::add_unscreened_field(&server).await;
        let content = format!("{FRONTMATTER}Text.\n\n{}", image_upload::UNSCREENED_SECTION);
        let (_dir, file) = body_file(&content);
        let mut c = cmd("PROJ-1");
        c.file = Some(file);
        c.upload_images = true;
        c.force = true;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        c.dispatch(|| Ok(client)).await.unwrap();
        assert_eq!(writes(&server).await, ["PUT /rest/api/3/issue/PROJ-1"]);
    }

    /// Writes `content` with `--upload-images --force`, and `set_field` when
    /// given, to an issue whose edit screen has the field `Notes`, and returns
    /// whether it failed and the writes it made.
    async fn write_sections(content: &str, set_field: Option<&str>) -> (bool, Vec<String>) {
        let server = image_upload::jira().await;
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
            .with_priority(1)
            .mount(&server)
            .await;
        image_upload::add_unscreened_field(&server).await;
        let (_dir, file) = body_file(content);
        let mut c = cmd("PROJ-1");
        c.file = Some(file);
        c.upload_images = true;
        c.force = true;
        c.set_fields = set_field.into_iter().map(str::to_string).collect();
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let failed = c.dispatch(|| Ok(client)).await.is_err();
        (failed, writes(&server).await)
    }

    #[tokio::test]
    async fn nothing_is_uploaded_for_a_section_an_explicit_or_other_value_replaces() {
        let section = |name: &str, id: &str| {
            format!("Text.\n\n---\n<!-- field: {name} ({id}) -->\n\n![s](shot.png)\n")
        };
        let update = ["PUT /rest/api/3/issue/PROJ-1"];

        // `--set-field` gives the field another value.
        let content = format!("{FRONTMATTER}{}", section("Notes", "customfield_1"));
        let (failed, sent) = write_sections(&content, Some("Notes=Typed.")).await;
        assert!(!failed);
        assert_eq!(sent, update);

        // A field known only by another site's ID.
        let elsewhere = FRONTMATTER.replace("instance: ''", "instance: https://other.example");
        let elsewhere = elsewhere.replace("key: PROJ-1", "key: ''");
        let content = format!("{elsewhere}{}", section("customfield_7", "customfield_7"));
        let (failed, sent) = write_sections(&content, None).await;
        assert!(!failed);
        assert_eq!(sent, update);

        // A field that is nowhere fails the write, with nothing uploaded.
        let content = format!("{FRONTMATTER}{}", section("Nope", "customfield_9"));
        let (failed, sent) = write_sections(&content, None).await;
        assert!(failed);
        assert!(sent.is_empty(), "{sent:?}");
    }

    #[tokio::test]
    async fn no_notify_is_asked_of_the_edit_and_not_of_the_upload() {
        let server = image_upload::jira().await;
        let (_dir, file) = body_file(&format!("{FRONTMATTER}![s](shot.png)\n"));
        let _env = crate::test_support::atlassian_env::AtlassianEnvGuard::new(
            &server.uri(),
            "u@t.com",
            "tok",
        );
        let command = [
            "write",
            "PROJ-1",
            &file,
            "--upload-images",
            "--no-notify",
            "--force",
        ];
        Box::pin(WriteCommand::try_parse_from(command).unwrap().execute())
            .await
            .unwrap();
        assert_eq!(
            writes(&server).await,
            [
                "POST /rest/api/3/issue/PROJ-1/attachments",
                "PUT /rest/api/3/issue/PROJ-1?notifyUsers=false",
            ]
        );
    }

    #[tokio::test]
    async fn a_body_without_frontmatter_uploads_nothing() {
        assert_refused_before_uploading("![s](shot.png)\n", "frontmatter").await;
    }

    #[tokio::test]
    async fn a_body_that_fails_validation_uploads_nothing() {
        let content = format!("{FRONTMATTER}![s](shot.png)\n\n{INVALID_BODY}\n");
        assert_refused_before_uploading(&content, "expand").await;
    }

    #[tokio::test]
    async fn a_document_for_another_issue_uploads_nothing() {
        let content = FRONTMATTER.replace("PROJ-1", "PROJ-2") + "![s](shot.png)\n";
        assert_refused_before_uploading(&content, "PROJ-2").await;
    }

    #[tokio::test]
    async fn a_declined_write_was_told_of_the_upload_that_stays() {
        let content = format!("{FRONTMATTER}![s](shot.png)\n");
        let written = Box::pin(write_uploading(&content, Some(false))).await;
        written.result.unwrap();
        assert!(written.asked_to_upload);
        assert_eq!(
            written.writes,
            ["POST /rest/api/3/issue/PROJ-1/attachments"]
        );
        assert_eq!(written.questions.len(), 1, "{:?}", written.questions);
        assert!(
            written.questions[0].contains(
                "1 image(s) were already uploaded to PROJ-1 and will stay there if you answer no"
            ),
            "{}",
            written.questions[0]
        );
    }

    #[tokio::test]
    async fn a_successful_upload_is_a_note_and_no_warning() {
        let content = format!("{FRONTMATTER}![s](shot.png)\n");
        let written = Box::pin(write_uploading(&content, None)).await;
        written.result.unwrap();
        assert_eq!(
            written.writes,
            [
                "POST /rest/api/3/issue/PROJ-1/attachments",
                "PUT /rest/api/3/issue/PROJ-1",
            ]
        );
        assert!(written.warnings.is_empty(), "{:?}", written.warnings);
        assert_eq!(
            written.notes,
            ["Uploaded 1 image(s) to PROJ-1: shot.png (id 300)"]
        );
    }

    // ── an `attachment:` image nothing embeds (rust-works/jiraiya#915) ──

    #[tokio::test]
    async fn a_raw_body_adding_an_attachment_image_is_not_sent() {
        let broken = crate::test_support::broken_image_body().to_string();
        for dry_run in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let server = mount_description(stored_body()).await;
            let mut c = raw_write(&dir, &broken);
            c.dry_run = dry_run;
            let err = c
                .execute_with_client(mock_client(&server.uri()))
                .await
                .unwrap_err();
            assert!(format!("{err:#}").contains("`attachment:a.png`"), "{err:#}");
            assert!(traffic(&server).await.1.is_empty());
        }
    }

    #[tokio::test]
    async fn a_raw_body_keeps_the_attachment_image_the_issue_holds() {
        let stored = crate::test_support::broken_image_body();
        let mut written = stored.clone();
        written["content"][2]["content"][0]["text"] = serde_json::json!("Changed.");
        let dir = tempfile::tempdir().unwrap();
        let server = mount_description(stored).await;
        raw_write(&dir, &written.to_string())
            .execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
        assert_eq!(
            traffic(&server).await.1,
            [serde_json::json!({"description": written})]
        );
    }

    #[tokio::test]
    async fn a_set_field_keeps_the_attachment_image_the_field_holds_and_adds_none() {
        let stored = crate::test_support::broken_image_body();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/editmeta",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"fields": {
                    "description": {"name": "Description",
                        "schema": {"type": "string", "system": "description"}},
                    "environment": {"name": "Environment",
                        "schema": {"type": "string", "system": "environment"}}
                }}),
            ))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "key": "PROJ-1",
                    "fields": {"summary": "T", "description": stored, "environment": stored},
                    "names": {"environment": "Environment"},
                    "schema": {"environment": {"type": "string", "system": "environment"}}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let document: AdfDocument = serde_json::from_value(stored.clone()).unwrap();
        let held = crate::atlassian::convert::adf_to_markdown(&document).unwrap();
        let changed = held.replace("Call it.", "Call it again.");
        assert_ne!(changed, held);
        let added = format!("{held}\n![a](attachment:a.png)\n");

        for dry_run in [false, true] {
            for field in ["description", "Environment"] {
                let mut c = fields_write(&[&format!("{field}={added}")]);
                c.dry_run = dry_run;
                let err = c
                    .execute_with_client(mock_client(&server.uri()))
                    .await
                    .unwrap_err();
                assert!(format!("{err:#}").contains("`attachment:a.png`"), "{err:#}");
            }
        }
        assert!(crate::test_support::put_bodies(&server).await.is_empty());

        let sets = [
            format!("description={held}"),
            format!("Environment={changed}"),
        ];
        for dry_run in [true, false] {
            let mut c = fields_write(&[&sets[0], &sets[1]]);
            c.dry_run = dry_run;
            c.execute_with_client(mock_client(&server.uri()))
                .await
                .unwrap();
        }
        let sent = crate::test_support::put_bodies(&server).await;
        assert_eq!(sent.len(), 1);
        let fields = sent[0]["fields"].as_object().unwrap();
        assert_eq!(fields.keys().collect::<Vec<_>>(), ["environment"]);
    }

    #[tokio::test]
    async fn a_dry_run_refuses_an_attachment_image_read_or_not() {
        let dir = tempfile::tempdir().unwrap();
        let server = mount_description(stored_body()).await;
        for offline in [false, true] {
            // A JFM document, and a raw ADF body.
            let mut jfm = cmd("PROJ-1");
            jfm.file = Some(write_jfm_file(&dir, "![a](attachment:a.png)"));
            let raw = raw_write(&dir, &crate::test_support::broken_image_body().to_string());
            for mut c in [jfm, raw] {
                c.dry_run = true;
                // Not through `dispatch`, which would resolve the reference.
                let result = if matches!(c.format, JiraContentFormat::Jfm) {
                    let input = fs::read_to_string(c.file.as_deref().unwrap()).unwrap();
                    let document = JiraDocument::parse(&input).unwrap();
                    c.write_document(
                        &document,
                        &Scalars::default(),
                        || {
                            if offline {
                                no_credentials()
                            } else {
                                Ok(mock_client(&server.uri()))
                            }
                        },
                        0,
                        |_| Ok(true),
                    )
                    .await
                } else if offline {
                    c.dispatch(no_credentials).await
                } else {
                    c.execute_with_client(mock_client(&server.uri())).await
                };
                let err = result.unwrap_err();
                assert!(
                    format!("{err:#}").contains("`attachment:a.png`"),
                    "{offline}: {err:#}"
                );
            }
        }
    }

    #[tokio::test]
    async fn nothing_is_uploaded_for_a_document_adding_an_attachment_image() {
        // A media node in a fence is not an image the embed rewrites.
        let node = serde_json::json!({
            "type": "mediaSingle",
            "content": [{"type": "media",
                "attrs": {"type": "external", "url": "attachment:a.png"}}]
        });
        let content = format!("{FRONTMATTER}![s](shot.png)\n\n```adf-unsupported\n{node}\n```\n");
        let written = Box::pin(write_uploading(&content, None)).await;
        let err = written.result.unwrap_err();
        assert!(format!("{err:#}").contains("`attachment:a.png`"), "{err:#}");
        assert!(written.writes.is_empty(), "{:?}", written.writes);
    }

    // ── changes made since the read (issue rust-works/jiraiya#1008) ───

    /// The issue as [`mount_issue_state`] answers it.
    fn issue_state(summary: &str, labels: &[&str], status: &str) -> serde_json::Value {
        serde_json::json!({
            "key": "PROJ-1",
            "fields": {
                "summary": summary,
                "status": {"name": status},
                "priority": {"name": "Medium"},
                "labels": labels,
            }
        })
    }

    async fn mount_issue_state(server: &wiremock::MockServer, state: serde_json::Value) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(state))
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(server)
            .await;
    }

    /// The document `jira read` writes of `state`.
    async fn read_document(state: serde_json::Value) -> String {
        let server = wiremock::MockServer::start().await;
        mount_issue_state(&server, state).await;
        let client = mock_client(&server.uri());
        let issue = client.get_issue("PROJ-1").await.unwrap();
        crate::atlassian::document::issue_to_jfm_document(&issue, &server.uri())
            .unwrap()
            .render()
            .unwrap()
    }

    /// Writes the document read of `read`, with `from` replaced by `to`, to an
    /// issue that is by then `now`. Returns the fields of each PUT.
    async fn write_read_document(
        now: serde_json::Value,
        (from, to): (&str, &str),
        change: impl FnOnce(&mut WriteCommand),
    ) -> (Result<()>, Vec<serde_json::Value>) {
        let document = read_document(issue_state("Title", &["old"], "To Do")).await;
        assert!(document.contains(from), "{document}");
        let server = wiremock::MockServer::start().await;
        mount_issue_state(&server, now).await;
        // The read was of another mock server.
        let site = document
            .lines()
            .find_map(|line| line.strip_prefix("instance: "))
            .unwrap()
            .to_string();
        let dir = tempfile::tempdir().unwrap();
        let path = write_jfm_text(
            &dir,
            &document.replace(&site, &server.uri()).replace(from, to),
        );
        let mut c = cmd("PROJ-1");
        c.file = Some(path);
        change(&mut c);
        let result = c.execute_with_client(mock_client(&server.uri())).await;
        (result, puts(&server).await)
    }

    fn write_jfm_text(dir: &tempfile::TempDir, content: &str) -> String {
        let p = dir.path().join("read.md");
        fs::write(&p, content).unwrap();
        p.to_str().unwrap().to_string()
    }

    async fn puts(server: &wiremock::MockServer) -> Vec<serde_json::Value> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PUT)
            .map(|r| r.body_json::<serde_json::Value>().unwrap()["fields"].clone())
            .collect()
    }

    const RETITLE: (&str, &str) = ("summary: Title", "summary: Mine");

    #[tokio::test]
    async fn a_write_that_would_revert_another_edit_is_refused_and_so_is_its_dry_run() {
        for dry_run in [false, true] {
            // Someone else added a label after the read.
            let now = issue_state("Title", &["old", "theirs"], "To Do");
            let (result, sent) = write_read_document(now, RETITLE, |c| c.dry_run = dry_run).await;
            let message = format!("{:#}", result.unwrap_err());
            assert!(
                message.contains("has changed since it was read"),
                "{message}"
            );
            assert!(message.contains("  labels: "), "{message}");
            assert!(!message.contains("  summary: "), "{message}");
            assert!(message.contains("--overwrite-changed-fields"), "{message}");
            assert!(sent.is_empty());
        }
    }

    #[tokio::test]
    async fn a_field_both_edited_is_refused_unless_overwritten() {
        let now = || issue_state("Theirs", &["old"], "To Do");
        let (result, sent) = write_read_document(now(), RETITLE, |_| {}).await;
        assert!(result.is_err());
        assert!(sent.is_empty());

        let (result, sent) =
            write_read_document(now(), RETITLE, |c| c.overwrite_changed_fields = true).await;
        result.unwrap();
        assert_eq!(sent, [serde_json::json!({"summary": "Mine"})]);
    }

    #[tokio::test]
    async fn a_change_the_write_does_not_touch_does_not_stop_it() {
        // A transition, and the very title the document asks for.
        let now = issue_state("Title", &["old"], "Done");
        let (result, sent) = write_read_document(now, RETITLE, |_| {}).await;
        result.unwrap();
        assert_eq!(sent, [serde_json::json!({"summary": "Mine"})]);

        let now = issue_state("Mine", &["old"], "To Do");
        let (result, sent) = write_read_document(now, RETITLE, |_| {}).await;
        result.unwrap();
        assert!(sent.is_empty());
    }

    #[tokio::test]
    async fn a_document_without_a_digest_is_written_as_before() {
        let server = wiremock::MockServer::start().await;
        mount_issue_state(&server, issue_state("Theirs", &["old"], "To Do")).await;
        let dir = tempfile::tempdir().unwrap();
        let mut c = cmd("PROJ-1");
        c.file = Some(write_document(&dir, "key: PROJ-1\nsummary: Mine\n"));
        c.execute_with_client(mock_client(&server.uri()))
            .await
            .unwrap();
        assert_eq!(puts(&server).await[0]["summary"], "Mine");
    }

    #[tokio::test]
    async fn a_change_made_while_the_question_is_open_is_refused() {
        for overwrite in [false, true] {
            let server = wiremock::MockServer::start().await;
            // The first read plans the write; the one after the answer finds
            // the title changed.
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .respond_with(
                    wiremock::ResponseTemplate::new(200).set_body_json(issue_state(
                        "Old",
                        &["old"],
                        "To Do",
                    )),
                )
                .up_to_n_times(1)
                .mount(&server)
                .await;
            mount_issue_state(&server, issue_state("Theirs", &["old"], "To Do")).await;
            let dir = tempfile::tempdir().unwrap();
            let mut c = cmd("PROJ-1");
            c.file = Some(write_document(&dir, "key: PROJ-1\nsummary: Mine\n"));
            c.force = false;
            c.overwrite_changed_fields = overwrite;
            let result = c
                .dispatch_asking(
                    || Ok(mock_client(&server.uri())),
                    &confirm_uploads,
                    |_| Ok(true),
                )
                .await;
            assert_eq!(result.is_ok(), overwrite);
            assert_eq!(puts(&server).await.len(), usize::from(overwrite));
        }
    }

    // ── custom fields, warnings and explicit values ──────────────────

    const NOTES: &str = "customfield_10088";

    fn rich(text: &str) -> serde_json::Value {
        serde_json::json!({"type": "doc", "version": 1, "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": text}]}
        ]})
    }

    fn with_notes(notes: serde_json::Value) -> serde_json::Value {
        let mut state = issue_state("Title", &["old"], "To Do");
        state["fields"][NOTES] = notes;
        state["names"] = serde_json::json!({ NOTES: "Acceptance Criteria" });
        state
    }

    /// Writes the document a read of every field gave when the issue's note was
    /// `read`, with that note now saying `mine`, to an issue whose note is
    /// `now`. Returns the PUTs.
    async fn write_note(
        read: serde_json::Value,
        now: serde_json::Value,
    ) -> (Result<()>, Vec<serde_json::Value>) {
        let server = wiremock::MockServer::start().await;
        mount_issue_state(&server, with_notes(read.clone())).await;
        let issue = mock_client(&server.uri())
            .get_issue_with_fields("PROJ-1", FieldSelection::All)
            .await
            .unwrap();
        let document = crate::atlassian::document::issue_to_jfm_document_keyed(
            &issue,
            &server.uri(),
            &std::collections::BTreeSet::new(),
            true,
        )
        .unwrap()
        .render()
        .unwrap();

        let later = wiremock::MockServer::start().await;
        mount_issue_state(&later, with_notes(now)).await;
        mount_textarea_editmeta(&later, "PROJ-1").await;
        let mut document = document.replace(&server.uri(), &later.uri());
        if read.is_null() {
            document.push_str(&format!(
                "\n---\n<!-- field: Acceptance Criteria ({NOTES}) -->\n\nmine\n"
            ));
        } else {
            document = document.replace("\nread\n", "\nmine\n");
        }
        let dir = tempfile::tempdir().unwrap();
        let mut c = cmd("PROJ-1");
        c.file = Some(write_jfm_text(&dir, &document));
        let result = c.execute_with_client(mock_client(&later.uri())).await;
        (result, puts(&later).await)
    }

    #[tokio::test]
    async fn a_rich_text_field_is_written_back_unless_someone_else_changed_it() {
        let (result, sent) = write_note(rich("read"), rich("read")).await;
        result.unwrap();
        assert_eq!(sent, [serde_json::json!({ NOTES: rich("mine") })]);

        // Changed by someone else, and set where it was empty when read.
        for read in [rich("read"), serde_json::Value::Null] {
            let (result, sent) = write_note(read, rich("theirs")).await;
            let message = format!("{:#}", result.unwrap_err());
            assert!(message.contains("Acceptance Criteria"), "{message}");
            assert!(sent.is_empty());
        }
    }

    #[tokio::test]
    async fn a_value_given_by_a_flag_is_not_compared_after_the_question_either() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(issue_state(
                    "Old",
                    &["old"],
                    "To Do",
                )),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        // Someone else assigns the issue while the question is open.
        let mut after = issue_state("Old", &["old"], "To Do");
        after["fields"]["assignee"] =
            serde_json::json!({"accountId": "5".repeat(24), "displayName": "Them"});
        mount_issue_state(&server, after).await;
        let dir = tempfile::tempdir().unwrap();
        let mut c = cmd("PROJ-1");
        c.file = Some(write_document(&dir, "key: PROJ-1\nsummary: Old\n"));
        c.assignee = Some("6".repeat(24));
        c.force = false;
        c.dispatch_asking(
            || Ok(mock_client(&server.uri())),
            &confirm_uploads,
            |_| Ok(true),
        )
        .await
        .unwrap();
        assert_eq!(puts(&server).await.len(), 1);
    }
}
