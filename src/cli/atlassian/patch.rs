//! The arguments and the run shared by `confluence patch`, `confluence blog
//! patch`, `jira patch` and `jira comment patch`, which edit one part of a body
//! in place (rust-works/jiraiya#444, rust-works/jiraiya#534).

use std::path::Path;

use anyhow::{bail, Result};
use clap::Args;

use crate::atlassian::adf_patch::{Matches, PatchEdit, SectionSelector};
use crate::atlassian::api::UpdateOutcome;
use crate::atlassian::api::{AtlassianApi, ContentItem};
use crate::atlassian::confluence_write::{no_new_version_message, unrecorded_message_note};
use crate::atlassian::content_patch::{
    embed_patch_images, parse_fragment, plan_patch, recheck_patch, send_patch, Fragment,
    PatchChecks, PatchImages, PatchPlan, PatchProduct,
};
use crate::atlassian::inline_comment::OnDetach;
use crate::atlassian::media_embed::{ApproveUploads, AttachmentStore};
use crate::atlassian::section_view::SectionRead;
use crate::cli::atlassian::format::ContentFormat;
use crate::cli::atlassian::helpers::{
    apply_prompt, print_new_warnings, print_version_message, print_write_warnings, read_input,
    UPLOAD_IMAGES_HELP,
};
use crate::utils::terminal::{self, safe_print, safe_println};

/// What to edit, and how.
#[derive(Args, Debug, Clone)]
pub struct PatchArgs {
    /// File holding the section's new content: JFM without frontmatter, or
    /// the section as `read --section` gives it, frontmatter and all (reads
    /// from stdin if omitted or "-"). Not read with `--find`.
    pub file: Option<String>,

    /// The heading of the section to edit, as `read` shows it or as plain
    /// text; a leading `##` gives its level. The section is the heading and
    /// what follows it, up to the next heading of its level or higher in the
    /// same container (the body, a layout column, an expand, a panel or a
    /// table cell). Its body is replaced, and the heading kept; with `--find`,
    /// only the section's body is searched.
    #[arg(long, value_name = "HEADING", required_unless_present = "find")]
    pub section: Option<String>,

    /// The level of the section's heading (1 to 6), to choose among headings
    /// of the same text.
    #[arg(long, requires = "section", value_parser = clap::value_parser!(u8).range(1..=6))]
    pub level: Option<u8>,

    /// Which of the headings that match to take, counting from 1 in document
    /// order. Without it, more than one match is refused.
    #[arg(long, value_name = "N", requires = "section")]
    pub occurrence: Option<usize>,

    /// Adds the content at the end of the section, after any subsections,
    /// instead of replacing its body.
    #[arg(long, requires = "section", conflicts_with = "find")]
    pub append: bool,

    /// Replaces this text instead of a section's body. The match is literal
    /// and case-sensitive, in the text of the body (code included, but not
    /// link targets or macro parameters), and must lie within one run of
    /// formatting. The replacement keeps that formatting.
    #[arg(
        long,
        value_name = "TEXT",
        requires = "replace",
        conflicts_with = "file"
    )]
    pub find: Option<String>,

    /// The text that replaces `--find`. An empty one deletes the match.
    #[arg(long, value_name = "TEXT", requires = "find")]
    pub replace: Option<String>,

    /// Replaces every match of `--find`. Without it or `--nth`, more than one
    /// match is refused, listing them.
    #[arg(long, requires = "find", conflicts_with = "nth")]
    pub all: bool,

    /// Replaces only match N of `--find`, counting from 1 in document order.
    #[arg(long, value_name = "N", requires = "find")]
    pub nth: Option<usize>,

    /// Format of the new content: JFM markdown, or an ADF document whose
    /// blocks are the content.
    #[arg(long, value_enum, default_value_t = ContentFormat::Jfm, conflicts_with = "find")]
    pub format: ContentFormat,

    #[arg(long, help = UPLOAD_IMAGES_HELP, conflicts_with = "find")]
    pub upload_images: bool,

    /// Skips the confirmation prompt, and the one before an upload.
    #[arg(long)]
    pub force: bool,

    /// Shows the section or matches the edit applies to and the change as a
    /// diff, without writing.
    #[arg(long)]
    pub dry_run: bool,
}

/// The edit the arguments of a patch ask for.
#[derive(Debug)]
pub(crate) struct AskedEdit {
    /// The edit.
    pub edit: PatchEdit,
    /// Where its new content was read from, when that is a section read.
    pub read: Option<SectionRead>,
    /// The new content as it was given, when it is JFM, whose images are
    /// still to be embedded.
    pub jfm: Option<String>,
}

impl PatchArgs {
    /// The edit asked for, reading the new content when there is one.
    pub(crate) fn edit(&self, product: PatchProduct) -> Result<AskedEdit> {
        let section = self.section.as_ref().map(|heading| SectionSelector {
            heading: heading.clone(),
            level: self.level,
            occurrence: self.occurrence,
        });
        if let Some(find) = &self.find {
            let matches = match (self.all, self.nth) {
                (true, _) => Matches::All,
                (false, Some(n)) => Matches::Nth(n),
                (false, None) => Matches::Only,
            };
            let edit = PatchEdit::FindReplace {
                section,
                find: find.clone(),
                replace: self.replace.clone().unwrap_or_default(),
                matches,
            };
            return Ok(AskedEdit {
                edit,
                read: None,
                jfm: None,
            });
        }
        let Some(section) = section else {
            bail!("Name the section to edit with --section, or the text to replace with --find");
        };
        let input = read_input(self.file.as_deref())?;
        let adf = matches!(self.format, ContentFormat::Adf);
        let Fragment { content, read } = parse_fragment(&input, adf, product)?;
        let edit = if self.append {
            PatchEdit::AppendToSection { section, content }
        } else {
            PatchEdit::ReplaceSection { section, content }
        };
        Ok(AskedEdit {
            edit,
            read,
            jfm: (!adf).then_some(input),
        })
    }
}

/// Embeds the images of `asked`'s new content from the attachments of `store`
/// ([`embed_patch_images`]), and runs the edit of `current` ([`run_patch`]).
///
/// `approve` is asked before an upload unless `--force`, and `confirm` is
/// given the question to ask before the edit, which says what was uploaded.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn embed_and_run_patch<S: AttachmentStore>(
    api: &dyn AtlassianApi,
    store: &S,
    current: ContentItem,
    asked: AskedEdit,
    hold: &(dyn Fn(&ContentItem, &PatchEdit) -> Result<PatchChecks> + Sync),
    noun: &str,
    args: &PatchArgs,
    approve: ApproveUploads<'_>,
    confirm: impl FnOnce(&str) -> Result<bool>,
) -> Result<()> {
    let AskedEdit { edit, jfm, .. } = asked;
    let images = PatchImages {
        input: jfm.as_deref().unwrap_or_default(),
        body_path: args.file.as_deref().map(Path::new),
        upload_images: args.upload_images,
        dry_run: args.dry_run,
        approve_uploads: (!args.force).then_some(approve),
    };
    let embedded = embed_patch_images(api, store, current, edit, hold, images).await?;
    let prompt = apply_prompt(embedded.uploaded, &store.container());
    run_patch(
        api,
        &embedded.current,
        &embedded.edit,
        embedded.checks,
        noun,
        args,
        || confirm(&prompt),
    )
    .await
}

/// Plans `edit` of `current`, shows it, and unless it is a dry run sends it,
/// asking `confirm` first unless `force`. What the write could lose of a page
/// or blog post is checked again after a yes (see [`recheck_patch`]).
pub(crate) async fn run_patch(
    api: &dyn AtlassianApi,
    current: &ContentItem,
    edit: &PatchEdit,
    checks: PatchChecks,
    noun: &str,
    args: &PatchArgs,
    confirm: impl FnOnce() -> Result<bool>,
) -> Result<()> {
    let plan = plan_patch(api, current, edit, checks).await?;
    print_write_warnings(&plan.warnings);
    if plan.unchanged {
        safe_println!(
            "{}{}",
            unchanged_patch_message(api, noun, &plan.id),
            unrecorded_message_note(api.version_message())
        );
        return Ok(());
    }
    print_plan(
        &plan,
        &cli_subject_of(api, noun, &plan.id),
        api.version_message(),
        args.dry_run,
    );
    if args.dry_run {
        return Ok(());
    }
    if !args.force {
        if !confirm()? {
            return Ok(());
        }
        // A comment may have been added, or a draft saved, while the
        // question waited.
        let warnings = recheck_patch(api, &plan, checks_after_asking(checks)).await?;
        print_new_warnings(&warnings, &plan.warnings);
    }
    let outcome = send_patch(api, &plan).await?;
    let unrecorded = outcome
        .kept()
        .map_or("", |_| unrecorded_message_note(api.version_message()));
    safe_println!(
        "{}{unrecorded}",
        sent_patch_message_for(api, noun, &plan.id, outcome)
    );
    Ok(())
}

/// How to detach, from the refusal of a comment added while the question
/// waited, which the edit has not taken in.
const DETACH_AFTER_ASKING: &str = "pass --detach-comments. Running the patch again instead keeps \
     a comment added while the question waited, if it is outside what the patch replaces";

/// `checks` as they are repeated after a yes: refusing to detach a comment
/// also says that running the patch again may keep it.
fn checks_after_asking(mut checks: PatchChecks) -> PatchChecks {
    if matches!(checks.on_detach, OnDetach::Refuse(Some(_))) {
        checks.on_detach = OnDetach::Refuse(Some(DETACH_AFTER_ASKING));
    }
    checks
}

/// Names what is being edited (`page 12345`, `issue PROJ-1`, `field ... on
/// issue PROJ-1`, `comment 10010 on PROJ-1`).
fn cli_subject_of(api: &dyn AtlassianApi, noun: &str, id: &str) -> String {
    if api.backend_name() == "jira" {
        api.jira_target().cli_subject(id)
    } else {
        format!("{noun} {id}")
    }
}

/// Says what became of the sent edit of `api` (`id`): that it was updated,
/// with the version made when Confluence said it, or that Confluence made no
/// new one.
fn sent_patch_message_for(
    api: &dyn AtlassianApi,
    noun: &str,
    id: &str,
    outcome: UpdateOutcome,
) -> String {
    sent_message(&cli_subject_of(api, noun, id), noun, id, outcome)
}

/// [`sent_patch_message_for`], naming what was edited `subject`.
fn sent_message(subject: &str, noun: &str, id: &str, outcome: UpdateOutcome) -> String {
    match outcome {
        UpdateOutcome::NewVersion(version) => format!("Updated {subject} (version {version})."),
        UpdateOutcome::KeptVersion(version) => {
            format!("{}.", no_new_version_message(noun, id, version))
        }
        UpdateOutcome::Unreported => format!("Updated {subject}."),
    }
}

#[cfg(test)]
fn sent_patch_message(noun: &str, id: &str, outcome: UpdateOutcome) -> String {
    sent_message(&format!("{noun} {id}"), noun, id, outcome)
}

/// Says that the edit of the `noun` `id` was not sent, as it changes nothing.
fn unchanged_patch_message(api: &dyn AtlassianApi, noun: &str, id: &str) -> String {
    let what = if api.backend_name() == "jira" {
        api.jira_target().unchanged_subject(id)
    } else {
        format!("the body of {noun} {id}")
    };
    format!(
        "No changes detected: the edit leaves {what} as it is, so nothing was \
         sent."
    )
}

/// The versions of a page or blog post before the write and the one it is
/// sent as. Confluence may make no new version, so this promises none.
fn version_line(base: u32, next: u32, dry_run: bool) -> String {
    let sent = if dry_run { "would be sent" } else { "is sent" };
    format!("  Version: {base} (the update {sent} as {next})")
}

/// Prints what `plan` changes.
fn print_plan(plan: &PatchPlan, subject: &str, message: Option<&str>, dry_run: bool) {
    let heading = if dry_run {
        "Dry run of the edit"
    } else {
        "Edit"
    };
    let summary = terminal::line(&plan.summary);
    safe_println!("{heading} of {subject}: {summary}");
    safe_println!("  Target: {}", terminal::line(&plan.target));
    if let (Some(base), Some(next)) = (plan.base_version, plan.next_version) {
        safe_println!("{}", version_line(base, next, dry_run));
    }
    print_version_message(message);
    println!();
    safe_print!("{}", plan.diff);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        args: PatchArgs,
    }

    fn parse(args: &[&str]) -> Result<PatchArgs, clap::Error> {
        Cli::try_parse_from(std::iter::once("patch").chain(args.iter().copied())).map(|c| c.args)
    }

    #[test]
    fn a_find_needs_no_section_and_no_file() {
        let args = parse(&["--find", "a", "--replace", "b", "--nth", "2"]).unwrap();
        assert_eq!(
            args.edit(PatchProduct::Confluence).unwrap().edit,
            PatchEdit::FindReplace {
                section: None,
                find: "a".to_string(),
                replace: "b".to_string(),
                matches: Matches::Nth(2),
            }
        );
        let args = parse(&["--find", "a", "--replace", "", "--all", "--section", "S"]).unwrap();
        assert!(matches!(
            args.edit(PatchProduct::Jira).unwrap().edit,
            PatchEdit::FindReplace {
                section: Some(_),
                matches: Matches::All,
                ..
            }
        ));
        let args = parse(&["--find", "a", "--replace", "b"]).unwrap();
        assert!(matches!(
            args.edit(PatchProduct::Jira).unwrap().edit,
            PatchEdit::FindReplace {
                matches: Matches::Only,
                ..
            }
        ));
    }

    #[test]
    fn conflicting_or_missing_flags_are_refused() {
        for args in [
            &[][..],
            &["--find", "a"],
            &["--replace", "b", "--section", "S"],
            &[
                "--section",
                "S",
                "--append",
                "--find",
                "a",
                "--replace",
                "b",
            ],
            &["--find", "a", "--replace", "b", "--all", "--nth", "1"],
            &["--find", "a", "--replace", "b", "file.md"],
            &["--level", "2", "--find", "a", "--replace", "b"],
            &["--section", "S", "--level", "7"],
            &["--find", "a", "--replace", "b", "--format", "adf"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn a_section_edit_reads_its_content_from_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("section.md");
        std::fs::write(&file, "New text.\n").unwrap();
        let file = file.to_str().unwrap();
        let args = parse(&["--section", "## S", "--occurrence", "2", file]).unwrap();
        let edit = args.edit(PatchProduct::Confluence).unwrap().edit;
        assert!(
            matches!(&edit, PatchEdit::ReplaceSection { section, content }
                if section.heading == "## S"
                    && section.occurrence == Some(2)
                    && content[0].node_type == "paragraph"),
            "{edit:?}"
        );

        let args = parse(&["--section", "S", "--append", file]).unwrap();
        assert!(matches!(
            args.edit(PatchProduct::Jira).unwrap().edit,
            PatchEdit::AppendToSection { .. }
        ));

        std::fs::write(
            dir.path().join("section.json"),
            "{\"version\":1,\"type\":\"doc\",\"content\":[]}",
        )
        .unwrap();
        let json = dir.path().join("section.json");
        let args = parse(&["--section", "S", "--format", "adf", json.to_str().unwrap()]).unwrap();
        assert!(matches!(
            args.edit(PatchProduct::Confluence).unwrap().edit,
            PatchEdit::ReplaceSection { content, .. } if content.is_empty()
        ));
    }

    #[test]
    fn the_unchanged_message_names_what_was_left_as_it_is() {
        use crate::atlassian::client::AtlassianClient;
        use crate::atlassian::confluence_api::ConfluenceApi;
        use crate::atlassian::jira_api::JiraApi;

        let client = || AtlassianClient::new("https://example.atlassian.net", "u@t.com", "t");
        assert_eq!(
            unchanged_patch_message(&ConfluenceApi::new(client().unwrap()), "blog post", "7"),
            "No changes detected: the edit leaves the body of blog post 7 as it is, so nothing \
             was sent."
        );
        assert_eq!(
            unchanged_patch_message(&JiraApi::new(client().unwrap()), "issue", "PROJ-1"),
            "No changes detected: the edit leaves the description of issue PROJ-1 as it is, so \
             nothing was sent."
        );
        let field_api = crate::atlassian::jira_api::JiraFieldApi::new(
            client().unwrap(),
            "customfield_10088".to_string(),
            "Acceptance Criteria".to_string(),
        );
        assert_eq!(
            unchanged_patch_message(&field_api, "issue", "PROJ-1"),
            "No changes detected: the edit leaves field 'Acceptance Criteria' (customfield_10088) \
             of issue PROJ-1 as it is, so nothing was sent."
        );
        assert_eq!(
            sent_patch_message_for(&field_api, "issue", "PROJ-1", UpdateOutcome::Unreported),
            "Updated field 'Acceptance Criteria' (customfield_10088) on issue PROJ-1."
        );
        let comment_api =
            crate::atlassian::jira_api::JiraCommentApi::new(client().unwrap(), "10010".to_string());
        assert_eq!(
            unchanged_patch_message(&comment_api, "comment", "PROJ-1"),
            "No changes detected: the edit leaves the body of comment 10010 on PROJ-1 as it is, \
             so nothing was sent."
        );
        assert_eq!(
            sent_patch_message_for(&comment_api, "comment", "PROJ-1", UpdateOutcome::Unreported),
            "Updated comment 10010 on PROJ-1."
        );
    }

    #[test]
    fn a_patch_promises_no_version_confluence_may_not_make() {
        assert_eq!(
            version_line(3, 4, false),
            "  Version: 3 (the update is sent as 4)"
        );
        assert_eq!(
            version_line(3, 4, true),
            "  Version: 3 (the update would be sent as 4)"
        );
        assert_eq!(
            sent_patch_message("page", "7", UpdateOutcome::Unreported),
            "Updated page 7."
        );
        assert_eq!(
            sent_patch_message("page", "7", UpdateOutcome::NewVersion(4)),
            "Updated page 7 (version 4)."
        );
        assert_eq!(
            sent_patch_message("page", "7", UpdateOutcome::KeptVersion(3)),
            "Confluence accepted the update of page 7 but made no new version: it is still at \
             version 3."
        );
    }

    #[test]
    fn an_edit_without_a_section_or_a_find_is_refused() {
        let mut args = parse(&["--section", "S"]).unwrap();
        args.section = None;
        let err = args.edit(PatchProduct::Jira).unwrap_err().to_string();
        assert_eq!(
            err,
            "Name the section to edit with --section, or the text to replace with --find"
        );
    }
}
