//! Plans what writing content to an existing Confluence page or blog post does.
//!
//! `confluence write`, `confluence blog write`, `confluence edit` and the
//! `confluence_write` and `confluence_blog_write` MCP tools all go through
//! [`plan_page_write`], so a document means the same thing on each of them: its
//! body and title are written, and frontmatter that a write cannot apply is
//! rejected rather than dropped. A document that describes another page, site
//! or content type is refused unless the caller allows it, and so is one read
//! at a version the page has since moved on from.
//!
//! Only [`name_refused_target`] sends a request. Callers read the page, plan
//! the write against it and send the result themselves.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashSet};

use anyhow::{bail, Result};

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_compare::{held_digest, same_body};
use crate::atlassian::api::{ContentItem, ContentMetadata, UpdateOutcome};
use crate::atlassian::confluence_api::{ConfluenceApi, ContentTypeHint};
use crate::atlassian::confluence_links::{body_warnings, check_attributes, LinkWrite};
use crate::atlassian::confluence_media::borrowed_media_warning;
use crate::atlassian::confluence_types::{
    check_page_title, ConfluenceContentType, PageStatus, HISTORICAL_STATUS,
};
use crate::atlassian::convert::markdown_to_adf;
use crate::atlassian::document::{
    split_frontmatter, ConfluenceFrontmatter, JfmDocument, JfmFrontmatter,
};
use crate::atlassian::inline_comment::{annotation_ids, keep_added_highlights, KeptHighlights};

/// Frontmatter keys a `type: confluence` document may carry.
pub(crate) const FRONTMATTER_KEYS: [&str; 11] = [
    "type",
    "content_type",
    "instance",
    "page_id",
    "title",
    "space_key",
    "status",
    "version",
    "parent_id",
    "digest",
    "comment_markers",
];

/// Refuses the keys of a `type: confluence` document's frontmatter that are
/// not [`FRONTMATTER_KEYS`], naming each with the known key it most likely
/// means. A create and a write both check a document this way, so neither
/// drops a misspelt key such as `parent` for `parent_id`.
pub(crate) fn check_frontmatter_keys(mapping: &serde_norway::Mapping) -> Result<()> {
    let unknown: Vec<String> = mapping
        .keys()
        .filter_map(|key| match key.as_str() {
            Some(name) if FRONTMATTER_KEYS.contains(&name) => None,
            Some(name) => Some(match closest_key(name) {
                Some(known) => format!("{name} (did you mean `{known}`?)"),
                None => name.to_string(),
            }),
            // A key such as `42` is named as the document writes it.
            None => Some(
                serde_norway::to_string(key)
                    .map_or_else(|_| format!("{key:?}"), |key| key.trim_end().to_string()),
            ),
        })
        .collect();
    if !unknown.is_empty() {
        bail!(
            "Unknown Confluence frontmatter key(s): {}. Supported keys are {}",
            unknown.join(", "),
            FRONTMATTER_KEYS.join(", ")
        );
    }
    Ok(())
}

/// The known frontmatter key an unknown `key` most likely means: one it
/// begins as a word of (`parent` for `parent_id`), or failing that the nearest
/// in spelling, when no more than a third of its letters differ.
fn closest_key(key: &str) -> Option<&'static str> {
    let wanted: Vec<char> = key
        .trim()
        .chars()
        .map(|c| match c {
            '-' | ' ' => '_',
            c => c.to_ascii_lowercase(),
        })
        .collect();
    if wanted.is_empty() {
        return None;
    }
    let prefix: String = wanted.iter().collect::<String>() + "_";
    if let Some(known) = FRONTMATTER_KEYS
        .into_iter()
        .find(|known| known.starts_with(&prefix))
    {
        return Some(known);
    }
    let limit = (wanted.len() / 3).max(1);
    FRONTMATTER_KEYS
        .into_iter()
        .map(|known| (edit_distance(&wanted, known), known))
        .filter(|(distance, _)| *distance <= limit)
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, known)| known)
}

/// The optimal string alignment distance from `a` to `b`: the insertions,
/// deletions, substitutions and swaps of neighbouring letters that turn one
/// into the other.
fn edit_distance(a: &[char], b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut rows = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in rows.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in rows[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (rows[i - 1][j] + 1)
                .min(rows[i][j - 1] + 1)
                .min(rows[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(rows[i - 2][j - 2] + 1);
            }
            rows[i][j] = best;
        }
    }
    rows[a.len()][b.len()]
}

/// Content addressed at an existing page: a converted body, with the
/// frontmatter it came with, if any.
#[derive(Debug, Clone)]
pub struct PageContent {
    /// Frontmatter of a JFM document; `None` for bare markdown or ADF.
    pub frontmatter: Option<JfmFrontmatter>,

    /// Converted body. Not yet validated against the ADF schema, but free of
    /// the attributes Confluence refuses (see [`check_attributes`]).
    pub adf: AdfDocument,

    /// Markdown the body was converted from, for validation diagnostics.
    pub source: Option<String>,

    /// Frontmatter keys the document spells out. An omitted field is left
    /// alone, while a field present but empty asks for a change.
    present: BTreeSet<String>,
}

impl PageContent {
    /// Parses a JFM document, rejecting frontmatter keys of a
    /// `type: confluence` document that no write would apply.
    ///
    /// A `type: jira` document parses too: [`plan_page_write`] decides whether
    /// it may be written to a page.
    pub fn from_document(input: &str) -> Result<Self> {
        let document = JfmDocument::parse(input)?;
        let (yaml, _) = split_frontmatter(input)?;
        let mapping: serde_norway::Mapping = match yaml {
            Some(yaml) => serde_norway::from_str(yaml).unwrap_or_default(),
            None => serde_norway::Mapping::new(),
        };
        let present: BTreeSet<String> = mapping
            .keys()
            .map(|key| match key.as_str() {
                Some(name) => name.to_string(),
                None => format!("{key:?}"),
            })
            .collect();

        if matches!(document.frontmatter, JfmFrontmatter::Confluence(_)) {
            check_frontmatter_keys(&mapping)?;
        }

        let adf = markdown_to_adf(&document.body)?;
        check_attributes(&adf)?;
        Ok(Self {
            frontmatter: Some(document.frontmatter),
            adf,
            source: Some(document.body),
            present,
        })
    }

    /// Converts markdown that carries no frontmatter.
    pub fn from_markdown(markdown: &str) -> Result<Self> {
        let adf = markdown_to_adf(markdown)?;
        check_attributes(&adf)?;
        Ok(Self {
            frontmatter: None,
            adf,
            source: Some(markdown.to_string()),
            present: BTreeSet::new(),
        })
    }

    /// Parses an ADF JSON body.
    pub fn from_adf_json(json: &str) -> Result<Self> {
        let adf = AdfDocument::from_json_str(json)?;
        check_attributes(&adf)?;
        Ok(Self {
            frontmatter: None,
            adf,
            source: None,
            present: BTreeSet::new(),
        })
    }

    /// The inline-comment mark IDs the body of `current` had when the document
    /// was read from it, as its `comment_markers` says; `None` when it does not
    /// say, or was not read from `current` on the site at `instance_url`.
    pub fn listed_comment_markers(
        &self,
        current: &ContentItem,
        instance_url: &str,
    ) -> Option<&[String]> {
        match &self.frontmatter {
            Some(JfmFrontmatter::Confluence(frontmatter)) => {
                listed_comment_markers(frontmatter, current, instance_url)
            }
            _ => None,
        }
    }

    /// The content with the highlights `current` has gained since the document
    /// was read put on its body (see [`keep_added_highlights`]), to be written
    /// in its place, and what was done.
    pub fn keeping_added_highlights(
        &self,
        current: &ContentItem,
        instance_url: &str,
    ) -> (Cow<'_, Self>, KeptHighlights) {
        let mut kept = keep_added_highlights(
            &self.adf,
            current.body_adf.as_ref(),
            self.listed_comment_markers(current, instance_url),
        );
        let content = match kept.body.take() {
            Some(adf) => Cow::Owned(Self {
                adf,
                ..self.clone()
            }),
            None => Cow::Borrowed(self),
        };
        (content, kept)
    }

    /// The writable status the document names, if any.
    pub fn status(&self) -> Option<PageStatus> {
        match &self.frontmatter {
            Some(JfmFrontmatter::Confluence(frontmatter)) => {
                frontmatter.status.as_deref().and_then(PageStatus::parse)
            }
            _ => None,
        }
    }

    /// Whether the document is a Confluence one with no `title` line.
    fn omits_title(&self) -> bool {
        matches!(self.frontmatter, Some(JfmFrontmatter::Confluence(_)))
            && !self.present.contains("title")
    }

    /// The title the document asks for, when it names one.
    pub fn title(&self) -> Option<&str> {
        self.frontmatter
            .as_ref()
            .map(JfmFrontmatter::title)
            .filter(|title| !title.trim().is_empty())
    }
}

/// The `comment_markers` of `frontmatter`, when the document was read from
/// `current` on the site at `instance_url`. The list of another document says
/// nothing of the marks this one never had.
pub(crate) fn listed_comment_markers<'a>(
    frontmatter: &'a ConfluenceFrontmatter,
    current: &ContentItem,
    instance_url: &str,
) -> Option<&'a [String]> {
    let ContentMetadata::Confluence { content_type, .. } = &current.metadata else {
        return None;
    };
    let instance = frontmatter.instance.trim();
    let same_target = frontmatter.page_id.trim() == current.id
        && frontmatter.content_type == *content_type
        && (instance.is_empty() || same_site(instance, instance_url));
    frontmatter
        .comment_markers
        .as_deref()
        .filter(|_| same_target)
}

/// What to do with a document that describes another page, site or content
/// type than the one being written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnMismatch {
    /// Fail. The string, if any, tells the user how to write it regardless.
    Refuse(Option<&'static str>),
    /// Write its title and body, and nothing else.
    Allow,
}

/// What to do with a document read at a version the page has moved on from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnStaleVersion {
    /// Fail. The string, if any, tells the user how to write it regardless.
    Refuse(Option<&'static str>),
    /// Overwrite the newer version.
    Overwrite,
}

/// A write to an existing page, checked against that page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageWritePlan {
    /// Title to set; `None` keeps the current one.
    pub title: Option<String>,

    /// The page's status, which the write keeps.
    pub status: PageStatus,

    /// The version of the page the write was planned against. The update is to
    /// be sent on that condition, so that a later change is not overwritten.
    pub base_version: Option<u32>,

    /// The page's title before the write.
    pub current_title: String,

    /// Warnings to show when the write is sent (including warnings about
    /// changes the write will make, such as overwriting a newer version or
    /// applying a mismatched document).
    pub warnings: Vec<String>,

    /// Subset of [`Self::warnings`] that still holds when an unchanged write is
    /// skipped (rust-works/jiraiya#815): an empty title kept as is, a document
    /// naming another site without a `page_id`, or any caller warning added
    /// through [`Self::push_warning`].
    pub skipped_warnings: Vec<String>,

    /// Those of [`Self::warnings`] that decline something the document asks
    /// for, rather than inform. `confluence edit` keeps its document when
    /// there are any (issue rust-works/jiraiya#616). What Confluence will
    /// change in a link, a table cell or an inline file is for
    /// [`body_warnings`] to say.
    pub not_applied: Vec<String>,

    /// Whether the write would leave the title and body as they are, so that
    /// there is nothing to send. The body is compared as ADF, setting aside
    /// what Confluence keeps for itself.
    pub unchanged: bool,
}

impl PageWritePlan {
    /// Adds a warning that holds whether the write is sent or skipped as
    /// unchanged.
    pub fn push_warning(&mut self, warning: String) {
        self.skipped_warnings.push(warning.clone());
        self.warnings.push(warning);
    }

    /// Whether the version `message` asks for the write even when it changes
    /// nothing: the message needs a version to go in, which a draft's write
    /// never makes.
    pub fn message_asks_for_a_version(&self, message: Option<&str>) -> bool {
        message.is_some() && self.status != PageStatus::Draft
    }

    /// The version number the update will carry, when the page has one.
    pub fn next_version(&self) -> Option<u32> {
        self.base_version
            .map(|version| self.status.next_version(version))
    }

    /// The title the page has after the write.
    pub fn resulting_title(&self) -> &str {
        self.title.as_deref().unwrap_or(&self.current_title)
    }

    /// Says what happens to the title.
    pub fn describe_title(&self) -> String {
        match &self.title {
            Some(title) => format!("{title} (was: {})", self.current_title),
            None => format!("{} (unchanged)", self.current_title),
        }
    }
}

/// Fails, unless `on_mismatch` allows it, when `content` describes something
/// other than the page or blog post `page_id` (as `target` says) on the site at
/// `instance_url`. Returns the differences that were allowed.
///
/// Fails too when the title the document asks for is longer than Confluence
/// allows.
///
/// Needs no request, so callers run it before making any. `instance_url` is
/// `None` while it is not yet known, which leaves the site unchecked.
pub fn check_target(
    content: &PageContent,
    page_id: &str,
    target: ConfluenceContentType,
    instance_url: Option<&str>,
    on_mismatch: OnMismatch,
) -> Result<Vec<String>> {
    let mismatches = match &content.frontmatter {
        Some(frontmatter) => target_mismatches(frontmatter, page_id, target, instance_url),
        None => Vec::new(),
    };
    match on_mismatch {
        OnMismatch::Refuse(hint) if !mismatches.is_empty() => {
            let hint = hint.map(|hint| {
                format!(". To write only its title and body to {target} {page_id} anyway, {hint}")
            });
            bail!(
                "Refusing to write {target} {page_id}: {}. Write the document where it belongs, \
                 or change or remove the frontmatter lines that differ{}",
                mismatches.join("; "),
                hint.unwrap_or_default()
            )
        }
        _ => {
            if let Some(title) = content.title() {
                check_page_title(title)?;
            }
            Ok(mismatches)
        }
    }
}

/// Whether `content` describes something other than the `target` content `id`.
///
/// [`check_target`] then refuses it for that, and not for a title that is too
/// long. A caller reads `id` only then, to tell which it is: see
/// [`name_refused_target`].
pub fn describes_other_target(
    content: &PageContent,
    id: &str,
    target: ConfluenceContentType,
) -> bool {
    content
        .frontmatter
        .as_ref()
        .is_some_and(|frontmatter| !target_mismatches(frontmatter, id, target, None).is_empty())
}

/// `refusal` of a document for another kind of content, or an error saying
/// what `id` is.
///
/// `refusal` is a [`check_target`] failure of writing `content` to the
/// `target` content `id` (see [`describes_other_target`]). When Confluence
/// says `id` is something else's, the error says what, with `hint`'s advice,
/// and what else would refuse the document there.
///
/// The refusal would otherwise be answered with how to write the document
/// anyway, which cannot work for an ID that is not `target` content. It stands
/// when Confluence does not say what the ID is.
pub async fn name_refused_target(
    refusal: anyhow::Error,
    content: &PageContent,
    api: &ConfluenceApi,
    target: ConfluenceContentType,
    id: &str,
    hint: ContentTypeHint,
) -> anyhow::Error {
    let Some(why) = api.other_target_named(target, id, hint).await else {
        return refusal;
    };
    let also = content
        .frontmatter
        .as_ref()
        .map(|frontmatter| target_mismatches(frontmatter, id, target.other(), None))
        .unwrap_or_default();
    if also.is_empty() {
        anyhow::anyhow!("{why}")
    } else {
        anyhow::anyhow!(
            "{why}. The document would be refused there too: {}",
            also.join("; ")
        )
    }
}

/// Plans writing `content` to `current`, the page or blog post `page_id` as it
/// stands.
///
/// Fails when the page is neither current nor a draft, or when the document
/// describes something else (see [`check_target`]), asks for a change to
/// `space_key`, `parent_id` or `status`, none of which a write can make, or
/// carries a `version` other than the page's, or a `digest` that is no longer
/// the live doc's (unless `on_stale` allows either).
pub fn plan_page_write(
    content: &PageContent,
    page_id: &str,
    current: &ContentItem,
    instance_url: &str,
    on_mismatch: OnMismatch,
    on_stale: OnStaleVersion,
) -> Result<PageWritePlan> {
    let (target, base_version, status) = match &current.metadata {
        ContentMetadata::Confluence {
            content_type,
            version,
            status,
            ..
        } => (*content_type, *version, status.as_deref()),
        ContentMetadata::Jira { .. } => (ConfluenceContentType::Page, None, None),
    };
    let mismatches = check_target(content, page_id, target, Some(instance_url), on_mismatch)?;

    let mut plan = PageWritePlan {
        title: None,
        status: PageStatus::of_content(target, page_id, status)?,
        base_version,
        current_title: current.title.clone(),
        warnings: Vec::new(),
        skipped_warnings: Vec::new(),
        not_applied: Vec::new(),
        unchanged: false,
    };
    plan.warnings
        .extend(body_warnings(&content.adf, LinkWrite::Update));
    let Some(frontmatter) = &content.frontmatter else {
        plan.unchanged = unchanged(&plan, content, current);
        return Ok(plan);
    };

    if !mismatches.is_empty() {
        plan.warnings.push(format!(
            "writing a document that does not describe {target} {page_id} ({}); only its title \
             and body are applied",
            mismatches.join("; ")
        ));
        let other_site = !frontmatter.instance().trim().is_empty()
            && !same_site(frontmatter.instance(), instance_url);
        let current_body = current
            .body_adf
            .as_ref()
            .and_then(|value| serde_json::from_value::<AdfDocument>(value.clone()).ok());
        plan.warnings.extend(borrowed_reference_warnings(
            &content.adf,
            current_body.as_ref(),
            page_id,
            target,
            other_site,
        ));
    } else if let JfmFrontmatter::Confluence(frontmatter) = frontmatter {
        check_metadata(frontmatter, &content.present, page_id, current)?;
        match check_version(frontmatter, target, page_id, base_version, on_stale)? {
            Some(warning) => plan.warnings.push(warning),
            None => plan
                .warnings
                .extend(check_digest(frontmatter, target, current, on_stale)?),
        }
        // Without a `page_id` the document is not tied to a page, so another
        // site is only worth mentioning.
        if !frontmatter.instance.trim().is_empty()
            && !same_site(&frontmatter.instance, instance_url)
        {
            plan.push_warning(format!(
                "the document's `instance` is {}, but the target is on {instance_url}",
                frontmatter.instance
            ));
        }
    }

    match content.title() {
        Some(title) if title != current.title => plan.title = Some(title.to_string()),
        Some(_) => {}
        // A document with no `title` line leaves the title alone.
        None if content.omits_title() => {}
        None => {
            let warning = "the document's title is empty; the current title is kept".to_string();
            // A title that was empty to begin with, as a draft's may be, was
            // not asked to change.
            if !current.title.trim().is_empty() {
                plan.not_applied.push(warning.clone());
            }
            plan.push_warning(warning);
        }
    }
    plan.unchanged = unchanged(&plan, content, current);

    Ok(plan)
}

/// Warnings for references in `body` that appear borrowed from another page or
/// site when writing under `--allow-mismatch`: `annotation` marks (inline
/// comment anchors) not present in `current_body`, and stored attachment media
/// not belonging to `target` `page_id` (or any stored attachment media when
/// `other_site` is true).
///
/// When `current_body` is `None` (as in an offline dry run), every `annotation`
/// mark in `body` is reported.
pub(crate) fn borrowed_reference_warnings(
    body: &AdfDocument,
    current_body: Option<&AdfDocument>,
    page_id: &str,
    target: ConfluenceContentType,
    other_site: bool,
) -> Vec<String> {
    let mut warnings = Vec::new();

    let current_annotations: HashSet<String> = current_body
        .map(annotation_ids)
        .unwrap_or_default()
        .into_iter()
        .collect();
    let borrowed_annotations: Vec<String> = annotation_ids(body)
        .into_iter()
        .filter(|id| !current_annotations.contains(id))
        .collect();
    if !borrowed_annotations.is_empty() {
        let on_target = if current_body.is_some() {
            format!(" not on {target} {page_id}")
        } else {
            String::new()
        };
        let warning = match borrowed_annotations.as_slice() {
            [only] => format!(
                "the body carries an `annotation` mark (id \"{only}\"){on_target}; it may belong \
                 to another page's inline comment — remove its `annotation-id` span if it does \
                 not belong here"
            ),
            [first, ..] => format!(
                "the body carries {} `annotation` marks (first id \"{first}\"){on_target}; they \
                 may belong to another page's inline comments — remove their `annotation-id` \
                 spans if they do not belong here",
                borrowed_annotations.len()
            ),
            [] => unreachable!(),
        };
        warnings.push(warning);
    }

    if let Some(media_warning) = borrowed_media_warning(body, target, page_id, other_site) {
        warnings.push(media_warning);
    }

    warnings
}

/// Says that a write to the `content_type` `id` was skipped because it would
/// change nothing, and how to write it anyway with `force_hint` (such as `pass
/// --allow-unchanged`).
pub fn unchanged_message(
    content_type: ConfluenceContentType,
    id: &str,
    force_hint: &str,
) -> String {
    format!(
        "No changes detected: {content_type} {id} already has this title and body, so nothing \
         was written. To send it anyway, {force_hint}"
    )
}

/// Says that Confluence accepted an update of the `noun` (`page` or `blog
/// post`) `id` without making a version of it, so that it is still at
/// `version` (rust-works/jiraiya#596).
pub fn no_new_version_message(noun: &str, id: &str, version: u32) -> String {
    format!(
        "Confluence accepted the update of {noun} {id} but made no new version: it is still at \
         version {version}"
    )
}

/// Refuses a blank version message.
pub fn check_version_message(message: Option<&str>) -> Result<()> {
    if message.is_some_and(|message| message.trim().is_empty()) {
        bail!("The version message is blank: give some text, or leave it out");
    }
    Ok(())
}

/// Warns, when there is a version `message` and `current` is a draft, that the
/// message is not kept: a draft has no version history, and publishing it does
/// not bring the message along.
pub fn draft_message_warning(message: Option<&str>, current: &ContentItem) -> Option<String> {
    message?;
    match &current.metadata {
        ContentMetadata::Confluence {
            content_type,
            status: Some(status),
            ..
        } if PageStatus::parse(status) == Some(PageStatus::Draft) => Some(format!(
            "{content_type} {} is a draft, which has no version history, so the version message \
             is not kept",
            current.id
        )),
        _ => None,
    }
}

/// What a report of an update that made no version, or of nothing sent, adds
/// about the version `message`: a sentence of its own, led by a space, or
/// nothing when there is none.
pub fn unrecorded_message_note(message: Option<&str>) -> &'static str {
    match message {
        Some(_) => " The version message was not recorded.",
        None => "",
    }
}

/// Says what became of an accepted write of the `content_type` `id`: that it
/// was updated, with the version made when Confluence said it, or that
/// Confluence made no new one.
pub fn written_message(
    content_type: ConfluenceContentType,
    id: &str,
    outcome: UpdateOutcome,
) -> String {
    match outcome {
        UpdateOutcome::NewVersion(version) => {
            format!("Updated {id} successfully (version {version}).")
        }
        UpdateOutcome::KeptVersion(version) => format!(
            "{}.",
            no_new_version_message(content_type.noun(), id, version)
        ),
        UpdateOutcome::Unreported => format!("Updated {id} successfully."),
    }
}

/// The first line of the dry run of a write that would be sent.
///
/// It is `would update`, with the versions when they are known. `unchanged` says
/// that the title and body are sent as they are, of which Confluence may make no
/// version.
pub fn would_update_verdict(base: Option<u32>, next: Option<u32>, unchanged: bool) -> String {
    let versions = match (base, next) {
        // A draft's write makes no version, whatever it sends.
        (Some(base), Some(next)) if base == next => {
            return "would update draft (no new version)".to_string()
        }
        (Some(base), Some(next)) => format!(" v{base} -> v{next}"),
        _ => String::new(),
    };
    let note = if unchanged {
        " (title and body unchanged: Confluence may make no new version)"
    } else {
        ""
    };
    format!("would update{versions}{note}")
}

/// The first line of the dry run of a write that would be skipped.
pub const NO_CHANGES_VERDICT: &str = "no changes";

/// The first line of a dry run that could not read the content to compare.
pub const UNKNOWN_VERDICT: &str = "unknown (not read: cannot say what would change)";

/// The first line of the dry run of a document that a write would refuse.
pub const INVALID_VERDICT: &str = "would fail: the document is not valid ADF";

/// Says that an interactive edit of the `content_type` `id` was not written.
///
/// It was not because it changes neither the title nor the body. The content may
/// have moved on while the editor was open, so this speaks of the edit alone.
pub fn unchanged_edit_message(content_type: ConfluenceContentType, id: &str) -> String {
    format!(
        "No changes detected: the edit changes neither the title nor the body of {content_type} \
         {id}, so no new version was written."
    )
}

/// Whether `plan`, writing `content` to `current`, keeps its title and body.
fn unchanged(plan: &PageWritePlan, content: &PageContent, current: &ContentItem) -> bool {
    plan.title.is_none()
        && current
            .body_adf
            .as_ref()
            .is_some_and(|stored| same_body(&content.adf, stored))
}

/// Ways in which `frontmatter` describes something other than the target.
fn target_mismatches(
    frontmatter: &JfmFrontmatter,
    page_id: &str,
    target: ConfluenceContentType,
    instance_url: Option<&str>,
) -> Vec<String> {
    let mut mismatches = Vec::new();
    let described = frontmatter.id().trim();
    match frontmatter {
        JfmFrontmatter::Jira(_) => mismatches.push(if described.is_empty() {
            "it is a `type: jira` document, not `type: confluence`".to_string()
        } else {
            format!("it is a `type: jira` document (issue {described}), not `type: confluence`")
        }),
        JfmFrontmatter::Confluence(confluence) => {
            if !described.is_empty() && described != page_id {
                mismatches.push(format!("its `page_id` is {described}, not {page_id}"));
            }
            // A document says it is a blog post's; one that does not, but names
            // content, is a page's. One with neither may be written anywhere.
            let says_type = !confluence.content_type.is_page() || !described.is_empty();
            if confluence.content_type != target && says_type {
                mismatches.push(match confluence.content_type {
                    ConfluenceContentType::BlogPost => {
                        format!("it is a blog post's document (`content_type: blogpost`), not a {target}'s")
                    }
                    ConfluenceContentType::Page => format!(
                        "it is a page's document (it has no `content_type: blogpost`), not a {target}'s"
                    ),
                });
            }
        }
    }

    let instance = frontmatter.instance().trim();
    if let Some(instance_url) = instance_url {
        // A page ID only identifies a page together with its site.
        if !described.is_empty() && !instance.is_empty() && !same_site(instance, instance_url) {
            mismatches.push(format!(
                "its `instance` is {instance}, but the target is on {instance_url}"
            ));
        }
    }
    mismatches
}

/// Rejects frontmatter that asks to change what a write cannot.
fn check_metadata(
    frontmatter: &ConfluenceFrontmatter,
    present: &BTreeSet<String>,
    page_id: &str,
    current: &ContentItem,
) -> Result<()> {
    let ContentMetadata::Confluence {
        content_type,
        space_key,
        status,
        parent_id,
        ..
    } = &current.metadata
    else {
        bail!("Page {page_id} was not read as a Confluence page");
    };
    let noun = content_type.noun();
    let mut refused = Vec::new();

    let wanted_space = frontmatter.space_key.trim();
    if !wanted_space.is_empty() && !wanted_space.eq_ignore_ascii_case(space_key) {
        refused.push(format!(
            "`space_key` is {wanted_space} but the {noun} is in space {space_key}; a write cannot \
             move a {noun} to another space"
        ));
    }

    if present.contains("parent_id") {
        let wanted = frontmatter
            .parent_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty());
        if wanted != parent_id.as_deref() {
            refused.push(match content_type {
                ConfluenceContentType::Page => format!(
                    "`parent_id` is {} but the page's parent is {}; a write does not move pages \
                     (use `jiraiya confluence move` or the `confluence_move` tool)",
                    wanted.unwrap_or("empty"),
                    parent_id.as_deref().unwrap_or("empty")
                ),
                ConfluenceContentType::BlogPost => format!(
                    "`parent_id` is {} but a blog post has no parent page; remove the line",
                    wanted.unwrap_or("empty")
                ),
            });
        }
    }

    if let (Some(wanted), Some(status)) = (frontmatter.status.as_deref(), status.as_deref()) {
        let wanted = wanted.trim();
        // A document read at an older version is left to the version check.
        let asks_for_status = !wanted.is_empty() && !wanted.eq_ignore_ascii_case(HISTORICAL_STATUS);
        if asks_for_status && !wanted.eq_ignore_ascii_case(status) {
            refused.push(format!(
                "`status` is {wanted} but the {noun} is {status}; a write does not change a \
                 {noun}'s status"
            ));
        }
    }

    if !refused.is_empty() {
        bail!(
            "The document asks for changes a write cannot make to {noun} {page_id}: {}. Restore \
             or remove those lines",
            refused.join("; ")
        );
    }
    Ok(())
}

/// Compares the version the document was read at with the page's (or blog
/// post's). Returns a warning when a stale document is to overwrite it anyway.
fn check_version(
    frontmatter: &ConfluenceFrontmatter,
    target: ConfluenceContentType,
    page_id: &str,
    current: Option<u32>,
    on_stale: OnStaleVersion,
) -> Result<Option<String>> {
    let (Some(read_at), Some(current)) = (frontmatter.version, current) else {
        return Ok(None);
    };
    if read_at == current {
        return Ok(None);
    }
    match on_stale {
        OnStaleVersion::Overwrite => Ok(Some(format!(
            "overwriting version {current} of {target} {page_id} with a document based on \
             version {read_at}"
        ))),
        OnStaleVersion::Refuse(hint) => {
            let hint = hint.map(|hint| {
                format!(". To overwrite version {current} with this document anyway, {hint}")
            });
            bail!(
                "Version conflict: the document is based on version {read_at}, but {target} \
                 {page_id} is at version {current}. Nothing was written: read the {target} again \
                 and reapply your change{}",
                hint.unwrap_or_default()
            )
        }
    }
}

/// Compares the `digest` that a read of a live doc gives with `current`, the
/// content as it is. A live doc's editor can publish what is typed without a
/// new version, so [`check_version`] does not tell that such a document is
/// stale (rust-works/jiraiya#736).
///
/// Returns a warning when a stale document is to overwrite the content anyway,
/// or when a document read at a version of a live doc gives no digest to
/// compare.
fn check_digest(
    frontmatter: &ConfluenceFrontmatter,
    target: ConfluenceContentType,
    current: &ContentItem,
    on_stale: OnStaleVersion,
) -> Result<Option<String>> {
    let noun = target.noun();
    let id = &current.id;
    let read = frontmatter.digest.as_deref().map(str::trim);
    let Some(read) = read.filter(|digest| !digest.is_empty()) else {
        // A document with no `version` does not say it was read from the
        // content.
        let live_doc = matches!(
            current.metadata,
            ContentMetadata::Confluence { live_doc: true, .. }
        );
        return Ok((live_doc && frontmatter.version.is_some()).then(|| {
            format!(
                "{noun} {id} is a live doc, whose editor can publish edits without a new \
                version, and the document gives no `digest`, so whether the {noun} was \
                edited since the document was read cannot be told: what it holds now is \
                replaced. Read the {noun} again to have that checked"
            )
        }));
    };
    if read == held_digest(Some(&current.title), current.body_adf.as_ref(), id) {
        return Ok(None);
    }
    match on_stale {
        OnStaleVersion::Overwrite => Ok(Some(format!(
            "overwriting {noun} {id}, whose title or body has changed since the document was \
             read, at the same version"
        ))),
        OnStaleVersion::Refuse(hint) => {
            let hint = hint.map(|hint| {
                format!(
                    ". To overwrite what the {noun} holds now with this document anyway, {hint}"
                )
            });
            bail!(
                "Stale document: the title or body of {noun} {id} is no longer what the \
                 document was read from (its `digest`), although the version is the same, as \
                 when a live doc is edited in its editor. Nothing was written: read the {noun} \
                 again and reapply your change{}",
                hint.unwrap_or_default()
            )
        }
    }
}

/// Whether two instance URLs name the same site. The scheme, the host's case,
/// a default port, a trailing slash and a trailing `/wiki` are ignored.
pub(crate) fn same_site(a: &str, b: &str) -> bool {
    site_of(a) == site_of(b)
}

/// The site an instance URL names, as [`same_site`] compares it: the host in
/// lower case, a port other than the default, and any context path.
pub(crate) fn site_of(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let rest = rest.strip_suffix("/wiki").unwrap_or(rest);
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = host.to_ascii_lowercase();
    let host = host
        .strip_suffix(":443")
        .or_else(|| host.strip_suffix(":80"))
        .unwrap_or(&host);
    format!("{host}{path}")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const SITE: &str = "https://org.atlassian.net";

    const DOCUMENT: &str = "---\ntype: confluence\ninstance: https://org.atlassian.net\npage_id: '12345'\ntitle: Old Title\nspace_key: ENG\nstatus: current\nversion: 3\nparent_id: '100'\n---\n\nBody\n";

    fn page() -> ContentItem {
        ContentItem {
            id: "12345".to_string(),
            title: "Old Title".to_string(),
            body_adf: None,
            metadata: ContentMetadata::Confluence {
                content_type: ConfluenceContentType::Page,
                space_key: "ENG".to_string(),
                status: Some("current".to_string()),
                version: Some(3),
                parent_id: Some("100".to_string()),
                live_doc: false,
            },
        }
    }

    fn content(from: &str, to: &str) -> PageContent {
        assert!(DOCUMENT.contains(from), "{from:?}");
        PageContent::from_document(&DOCUMENT.replacen(from, to, 1)).unwrap()
    }

    #[test]
    fn every_kind_of_content_refuses_a_control_character_confluence_refuses() {
        // Issue #253: Confluence refuses such a body with an HTTP 400.
        let body = "[docs](<https://example.com/a\u{b}b>)";
        let adf = r#"{"version":1,"type":"doc","content":[{"type":"codeBlock","attrs":{"language":"a\u000bb"}}]}"#;
        for result in [
            PageContent::from_document(&DOCUMENT.replacen("Body", body, 1)),
            PageContent::from_markdown(body),
            PageContent::from_adf_json(adf),
        ] {
            let err = result.unwrap_err().to_string();
            assert!(err.contains("holds U+000B in its"), "{err}");
        }
        // Text keeps them: Confluence drops them from it.
        PageContent::from_markdown("a\u{b}b").unwrap();
    }

    #[test]
    fn a_title_too_long_is_refused_before_a_request() {
        let long = content("title: Old Title", &format!("title: {}", "x".repeat(256)));
        for on_mismatch in [OnMismatch::Refuse(None), OnMismatch::Allow] {
            let error = check_target(
                &long,
                "12345",
                ConfluenceContentType::Page,
                None,
                on_mismatch,
            )
            .unwrap_err();
            assert!(error.to_string().contains("at most 255"), "{error}");
        }
        // A mismatch is reported first.
        let other = PageContent::from_document(
            &DOCUMENT
                .replace("'12345'", "'999'")
                .replace("Old Title", &"x".repeat(256)),
        )
        .unwrap();
        let error = check_target(
            &other,
            "12345",
            ConfluenceContentType::Page,
            None,
            OnMismatch::Refuse(None),
        )
        .unwrap_err();
        assert!(error.to_string().contains("`page_id` is 999"), "{error}");
        // The planner makes the same check.
        let error = plan_page_write(
            &long,
            "12345",
            &page(),
            SITE,
            OnMismatch::Refuse(None),
            OnStaleVersion::Refuse(None),
        )
        .unwrap_err();
        assert!(error.to_string().contains("at most 255"), "{error}");
    }

    fn plan(content: &PageContent, on_mismatch: OnMismatch) -> Result<PageWritePlan> {
        plan_page_write(
            content,
            "12345",
            &page(),
            SITE,
            on_mismatch,
            OnStaleVersion::Refuse(Some("pass --y")),
        )
    }

    fn refusal(from: &str, to: &str) -> String {
        plan(&content(from, to), OnMismatch::Refuse(Some("pass --x")))
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn a_cell_border_and_a_relative_site_address_are_reported() {
        // Issues #502 and #503: Confluence drops the one and rewrites the
        // other, and the write said nothing.
        let written = content(
            "Body",
            "[a](/wiki/spaces/ENG/overview)\n\n\
             ::::table\n:::tr\n:::td{border-size=2}\ncell\n:::\n:::\n::::\n",
        );
        let plan = plan(&written, OnMismatch::Refuse(None)).unwrap();
        assert_eq!(plan.warnings.len(), 2, "{:?}", plan.warnings);
        assert!(
            plan.warnings[0].contains("full address of the space"),
            "{:?}",
            plan.warnings
        );
        assert!(
            plan.warnings[1].contains("no border on a table cell"),
            "{:?}",
            plan.warnings
        );
    }

    #[test]
    fn an_inline_file_border_is_reported() {
        // Issue #697: Confluence drops it, and the write said nothing. Only an
        // `adf-unsupported` node gives an inline file a mark in JFM.
        let written = content(
            "Body",
            r##"a :adf-unsupported[]{json="{\"type\":\"mediaInline\",\"attrs\":{\"id\":\"f-1\",\"collection\":\"c\"},\"marks\":[{\"type\":\"border\",\"attrs\":{\"color\":\"#ff0000\",\"size\":2}}]}"}"##,
        );
        let plan = plan(&written, OnMismatch::Refuse(None)).unwrap();
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
        assert!(
            plan.warnings[0].contains("no border on an inline file"),
            "{:?}",
            plan.warnings
        );
    }

    #[test]
    fn media_confluence_replaces_is_reported() {
        // Issue #724: Confluence turns an external inline node into a macro.
        let written = content(
            "Body",
            "a :media-inline[]{type=external url=https://example.com/a.png} b",
        );
        let plan = plan(&written, OnMismatch::Refuse(None)).unwrap();
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
        assert!(
            plan.warnings[0].contains("`inline-external-image` macro"),
            "{:?}",
            plan.warnings
        );
    }

    #[test]
    fn a_link_confluence_drops_from_a_media_group_is_reported() {
        // Issue #738: the write succeeds, and the link is gone.
        let adf = r#"{"version":1,"type":"doc","content":[{"type":"mediaGroup","content":[
            {"type":"media","attrs":{"type":"file","id":"f-1","collection":"c"},
             "marks":[{"type":"link","attrs":{"href":"https://example.com"}}]}]}]}"#;
        let written = PageContent::from_adf_json(adf).unwrap();
        let plan = plan(&written, OnMismatch::Refuse(None)).unwrap();
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
        assert!(
            plan.warnings[0].contains("keeps no link on media in a `mediaGroup`"),
            "{:?}",
            plan.warnings
        );
    }

    #[test]
    fn a_link_title_is_reported_as_discarded() {
        // Issue #88: Confluence drops link titles, and the write said nothing.
        let titled = content(
            "Body",
            "See [a](https://example.com \"t\") and > [b](https://example.com/b \"u\")",
        );
        let plan = plan(&titled, OnMismatch::Refuse(None)).unwrap();
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
        assert!(
            plan.warnings[0].contains("link titles will not be stored"),
            "{:?}",
            plan.warnings
        );

        let plain = PageContent::from_markdown("[a](https://example.com)").unwrap();
        assert!(plan_page_write(
            &plain,
            "12345",
            &page(),
            SITE,
            OnMismatch::Refuse(None),
            OnStaleVersion::Refuse(None),
        )
        .unwrap()
        .warnings
        .is_empty());
    }

    #[test]
    fn an_href_confluence_replaces_is_reported() {
        // Issue #204: Confluence stores some hrefs as `#`.
        let plan = plan(
            &content("Body", "Call [the desk](tel:+1555) or [top](#top)"),
            OnMismatch::Refuse(None),
        )
        .unwrap();
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
        assert!(
            plan.warnings[0].contains("\"the desk\" as `#`"),
            "{:?}",
            plan.warnings
        );
    }

    #[test]
    fn a_bare_fragment_is_reported_as_an_update_stores_it() {
        // Issue #292: an update keeps a bare fragment, but drops U+FFFE and
        // U+FFFF from it.
        let plan = plan(
            &content("Body", "[gap](#a(b)) and [odd](#a\u{fffe}b)"),
            OnMismatch::Refuse(None),
        )
        .unwrap();
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
        assert!(
            plan.warnings[0].contains(
                "drop U+FFFE from the address of the link \"odd\", so it will point to \"#ab\""
            ),
            "{:?}",
            plan.warnings
        );
    }

    #[test]
    fn an_unchanged_document_changes_no_metadata() {
        let plan = plan(&content("Body", "Body"), OnMismatch::Refuse(None)).unwrap();
        assert_eq!(plan.title, None);
        assert_eq!(plan.resulting_title(), "Old Title");
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    }

    #[test]
    fn a_changed_title_is_applied() {
        let plan = plan(
            &content("title: Old Title", "title: New Title"),
            OnMismatch::Refuse(None),
        )
        .unwrap();
        assert_eq!(plan.title.as_deref(), Some("New Title"));
        assert_eq!(plan.describe_title(), "New Title (was: Old Title)");
    }

    #[test]
    fn an_empty_title_keeps_the_current_one_with_a_warning() {
        let plan = plan(
            &content("title: Old Title", "title: ''"),
            OnMismatch::Refuse(None),
        )
        .unwrap();
        assert_eq!(plan.title, None);
        assert!(plan.warnings[0].contains("title is empty"));
        // Issue rust-works/jiraiya#616: the document asked for it.
        assert_eq!(plan.not_applied, plan.warnings);
    }

    #[test]
    fn an_empty_title_of_content_without_one_declines_nothing() {
        let mut target = page();
        target.title = String::new();
        let plan = plan_on(&content("title: Old Title", "title: ''"), &target);
        assert!(plan.warnings[0].contains("title is empty"));
        assert!(plan.not_applied.is_empty(), "{:?}", plan.not_applied);
    }

    #[test]
    fn another_pages_document_is_refused_with_the_override_hint() {
        let message = refusal("page_id: '12345'", "page_id: '999'");
        assert!(message.contains("`page_id` is 999, not 12345"), "{message}");
        assert!(message.contains("pass --x"), "{message}");
    }

    #[test]
    fn a_refusal_without_a_hint_offers_no_override() {
        let message = plan(
            &content("page_id: '12345'", "page_id: '999'"),
            OnMismatch::Refuse(None),
        )
        .unwrap_err()
        .to_string();
        assert!(!message.contains("anyway"), "{message}");
    }

    #[test]
    fn a_document_from_another_site_is_refused() {
        let message = refusal(
            "instance: https://org.atlassian.net",
            "instance: https://other.atlassian.net",
        );
        assert!(message.contains("other.atlassian.net"), "{message}");
    }

    #[test]
    fn spellings_of_one_site_are_equal() {
        for instance in [
            "https://ORG.atlassian.net/",
            "http://org.atlassian.net",
            "https://org.atlassian.net:443",
            "https://org.atlassian.net/wiki/",
            "org.atlassian.net",
        ] {
            assert!(same_site(instance, SITE), "{instance}");
        }
        assert!(!same_site("https://org.atlassian.net.example.com", SITE));
        assert!(!same_site(
            "https://api.atlassian.com/ex/confluence/a",
            "https://api.atlassian.com/ex/confluence/b"
        ));
    }

    #[test]
    fn a_jira_document_is_refused_unless_allowed() {
        let jira = PageContent::from_document(
            "---\ntype: jira\ninstance: https://org.atlassian.net\nkey: PROJ-1\nsummary: Summary\n---\n\nBody\n",
        )
        .unwrap();
        let message = plan(&jira, OnMismatch::Refuse(None))
            .unwrap_err()
            .to_string();
        assert!(message.contains("`type: jira` document (issue PROJ-1)"));

        let allowed = plan(&jira, OnMismatch::Allow).unwrap();
        assert_eq!(allowed.title.as_deref(), Some("Summary"));
        assert!(allowed.warnings[0].contains("only its title and body"));
    }

    #[test]
    fn an_allowed_foreign_document_applies_only_title_and_body() {
        let foreign = PageContent::from_document(
            "---\ntype: confluence\ninstance: https://org.atlassian.net\npage_id: '999'\ntitle: Copy\nspace_key: OTHER\nstatus: draft\nparent_id: '7'\n---\n\nBody\n",
        )
        .unwrap();
        let plan = plan(&foreign, OnMismatch::Allow).unwrap();
        assert_eq!(plan.title.as_deref(), Some("Copy"));
        assert_eq!(plan.warnings.len(), 1);
    }

    #[test]
    fn allowing_a_mismatch_does_not_relax_checks_on_the_pages_own_document() {
        let changed = content("space_key: ENG", "space_key: OTHER");
        assert!(plan(&changed, OnMismatch::Allow).is_err());
    }

    #[test]
    fn changes_a_write_cannot_make_are_refused() {
        for (from, to, expected) in [
            ("space_key: ENG", "space_key: OPS", "space_key"),
            ("parent_id: '100'", "parent_id: '200'", "confluence move"),
            ("parent_id: '100'", "parent_id: ''", "parent_id"),
            ("parent_id: '100'", "parent_id:", "parent_id"),
            ("status: current", "status: draft", "status"),
        ] {
            let message = refusal(from, to);
            assert!(message.contains("cannot make"), "{to}: {message}");
            assert!(message.contains(expected), "{to}: {message}");
        }
    }

    #[test]
    fn omitted_metadata_is_left_alone() {
        for line in [
            "status: current\n",
            "parent_id: '100'\n",
            "version: 3\n",
            "instance: https://org.atlassian.net\n",
            "title: Old Title\n",
            "space_key: ENG\n",
        ] {
            let written = plan(&content(line, ""), OnMismatch::Refuse(None)).unwrap();
            assert!(
                written.warnings.is_empty(),
                "{line}: {:?}",
                written.warnings
            );
            assert_eq!(written.title, None, "{line}");
        }
        // With only a `type` line, the body is all a document writes.
        let bare = PageContent::from_document("---\ntype: confluence\n---\n\nNew body\n").unwrap();
        let written = plan(&bare, OnMismatch::Refuse(None)).unwrap();
        assert_eq!(written.title, None);
        assert!(written.warnings.is_empty(), "{:?}", written.warnings);
    }

    #[test]
    fn integer_ids_and_a_numeric_string_version_are_checked_like_strings() {
        let unquoted = DOCUMENT
            .replacen("page_id: '12345'", "page_id: 12345", 1)
            .replacen("parent_id: '100'", "parent_id: 100", 1)
            .replacen("version: 3", "version: '3'", 1);
        let written = plan(
            &PageContent::from_document(&unquoted).unwrap(),
            OnMismatch::Refuse(None),
        )
        .unwrap();
        assert!(written.warnings.is_empty(), "{:?}", written.warnings);

        let message = refusal("page_id: '12345'", "page_id: 999");
        assert!(message.contains("`page_id` is 999, not 12345"), "{message}");
        let message = refusal("parent_id: '100'", "parent_id: 7");
        assert!(message.contains("`parent_id` is 7"), "{message}");
        let message = plan(
            &content("version: 3", "version: '2'"),
            OnMismatch::Refuse(None),
        )
        .unwrap_err()
        .to_string();
        assert!(message.contains("based on version 2"), "{message}");
    }

    #[test]
    fn a_document_without_a_space_key_or_title_still_names_its_page_and_site() {
        // The keys that may be left out do not weaken the checks of the ones
        // that are there.
        let partial = |document: &str| PageContent::from_document(document).unwrap();
        let other_site =
            partial("---\ntype: confluence\ninstance: https://other.atlassian.net\npage_id: 12345\n---\n\nBody\n");
        let message = plan(&other_site, OnMismatch::Refuse(None))
            .unwrap_err()
            .to_string();
        assert!(message.contains("other.atlassian.net"), "{message}");

        let other_page = partial("---\ntype: confluence\npage_id: 999\n---\n\nBody\n");
        let message = plan(&other_page, OnMismatch::Refuse(None))
            .unwrap_err()
            .to_string();
        assert!(message.contains("`page_id` is 999"), "{message}");

        let other_space = partial("---\ntype: confluence\nspace_key: OPS\n---\n\nBody\n");
        let message = plan(&other_space, OnMismatch::Refuse(None))
            .unwrap_err()
            .to_string();
        assert!(message.contains("`space_key` is OPS"), "{message}");
    }

    #[test]
    fn space_keys_and_statuses_ignore_case() {
        plan(
            &content("space_key: ENG", "space_key: eng"),
            OnMismatch::Refuse(None),
        )
        .unwrap();
        plan(
            &content("status: current", "status: Current"),
            OnMismatch::Refuse(None),
        )
        .unwrap();
    }

    #[test]
    fn a_document_without_a_page_id_may_come_from_another_site() {
        let unbound = PageContent::from_document(
            "---\ntype: confluence\ninstance: https://other.atlassian.net\ntitle: Old Title\nspace_key: ENG\n---\n\nBody\n",
        )
        .unwrap();
        let plan = plan(&unbound, OnMismatch::Refuse(None)).unwrap();
        assert!(plan.warnings[0].contains("other.atlassian.net"));
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let err = PageContent::from_document(&DOCUMENT.replacen(
            "version: 3",
            "labels: [a]\nparent: '5'",
            1,
        ))
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("labels, parent (did you mean `parent_id`?)"),
            "{err}"
        );
        assert!(
            err.contains("Supported keys are type, content_type"),
            "{err}"
        );
    }

    #[test]
    fn an_unknown_key_suggests_the_key_it_most_likely_means() {
        for (key, known) in [
            ("parent", Some("parent_id")),
            ("space", Some("space_key")),
            ("content", Some("content_type")),
            ("page", Some("page_id")),
            ("Parent-ID", Some("parent_id")),
            ("spacekey", Some("space_key")),
            ("titel", Some("title")),
            ("verison", Some("version")),
            ("stats", Some("status")),
            ("labels", None),
            ("tags", None),
            ("id", None),
            ("  ", None),
        ] {
            assert_eq!(closest_key(key), known, "{key:?}");
        }
    }

    #[test]
    fn a_key_that_is_not_a_string_is_named_as_written() {
        let mapping: serde_norway::Mapping = serde_norway::from_str(
            "type: confluence
42: x
",
        )
        .unwrap();
        let err = check_frontmatter_keys(&mapping).unwrap_err().to_string();
        assert!(err.contains("key(s): 42."), "{err}");
    }

    #[test]
    fn content_without_frontmatter_keeps_the_title() {
        for content in [
            PageContent::from_markdown("Body").unwrap(),
            PageContent::from_adf_json(r#"{"version":1,"type":"doc","content":[]}"#).unwrap(),
        ] {
            let plan = plan(&content, OnMismatch::Refuse(None)).unwrap();
            assert_eq!(plan.title, None);
            assert!(plan.warnings.is_empty());
        }
    }

    #[test]
    fn the_write_is_based_on_the_version_read() {
        for document in [
            content("Body", "Body"),
            content("version: 3\n", ""),
            PageContent::from_markdown("Body").unwrap(),
        ] {
            let plan = plan(&document, OnMismatch::Refuse(None)).unwrap();
            assert_eq!(plan.base_version, Some(3));
        }
    }

    #[test]
    fn a_document_at_another_version_is_refused() {
        for version in ["version: 1", "version: 4"] {
            let message = plan(&content("version: 3", version), OnMismatch::Refuse(None))
                .unwrap_err()
                .to_string();
            assert!(message.starts_with("Version conflict"), "{message}");
            assert!(message.contains("is at version 3"), "{message}");
            assert!(message.contains("pass --y"), "{message}");
        }
    }

    #[test]
    fn a_stale_document_may_overwrite_with_a_warning() {
        let plan = plan_page_write(
            &content("version: 3", "version: 1"),
            "12345",
            &page(),
            SITE,
            OnMismatch::Refuse(None),
            OnStaleVersion::Overwrite,
        )
        .unwrap();
        assert_eq!(plan.base_version, Some(3));
        assert!(plan.warnings[0].contains("overwriting version 3"));
    }

    #[test]
    fn another_pages_version_is_not_compared() {
        let foreign = content(
            "page_id: '12345'\ntitle: Old Title\nspace_key: ENG\nstatus: current\nversion: 3",
            "page_id: '999'\ntitle: Old Title\nspace_key: ENG\nstatus: current\nversion: 40",
        );
        let plan = plan(&foreign, OnMismatch::Allow).unwrap();
        assert_eq!(plan.base_version, Some(3));
    }

    fn page_with_status(status: &str) -> ContentItem {
        let mut page = page();
        if let ContentMetadata::Confluence {
            status: current,
            version,
            ..
        } = &mut page.metadata
        {
            *current = Some(status.to_string());
            *version = Some(1);
        }
        page
    }

    fn plan_for(document: &PageContent, page: &ContentItem) -> Result<PageWritePlan> {
        plan_page_write(
            document,
            "12345",
            page,
            SITE,
            OnMismatch::Allow,
            OnStaleVersion::Overwrite,
        )
    }

    #[test]
    fn a_draft_is_written_as_a_draft_at_version_one() {
        let draft = content("status: current", "status: draft");
        let plan = plan_for(&draft, &page_with_status("draft")).unwrap();
        assert_eq!(plan.status, PageStatus::Draft);
        assert_eq!(plan.next_version(), Some(1));
    }

    #[test]
    fn a_current_page_gets_the_next_version() {
        let plan = plan(&content("Body", "Body"), OnMismatch::Refuse(None)).unwrap();
        assert_eq!(plan.status, PageStatus::Current);
        assert_eq!(plan.next_version(), Some(4));
    }

    #[test]
    fn pages_that_are_neither_current_nor_draft_are_not_written() {
        for status in ["trashed", "archived", "historical"] {
            for document in [
                PageContent::from_markdown("Body").unwrap(),
                // Read from the page as it stands.
                content("status: current", &format!("status: {status}")),
            ] {
                let message = plan_for(&document, &page_with_status(status))
                    .unwrap_err()
                    .to_string();
                assert!(
                    message.contains(&format!("is {status}, so nothing was written")),
                    "{message}"
                );
            }
        }
    }

    #[test]
    fn a_historical_version_is_stale_rather_than_a_status_change() {
        // As `confluence read --version 1` renders it.
        let old = content(
            "status: current\nversion: 3\nparent_id: '100'\n",
            "status: historical\nversion: 1\n",
        );
        let message = plan(&old, OnMismatch::Refuse(None))
            .unwrap_err()
            .to_string();
        assert!(message.starts_with("Version conflict"), "{message}");

        let plan = plan_page_write(
            &old,
            "12345",
            &page(),
            SITE,
            OnMismatch::Refuse(None),
            OnStaleVersion::Overwrite,
        )
        .unwrap();
        assert_eq!(plan.status, PageStatus::Current);
        assert_eq!(plan.next_version(), Some(4));
    }

    #[test]
    fn the_site_is_unchecked_until_known() {
        let other = content(
            "instance: https://org.atlassian.net",
            "instance: https://other.atlassian.net",
        );
        assert!(check_target(
            &other,
            "12345",
            ConfluenceContentType::Page,
            None,
            OnMismatch::Refuse(None)
        )
        .is_ok());
    }

    fn blog_post() -> ContentItem {
        let mut item = page();
        item.metadata = ContentMetadata::Confluence {
            content_type: ConfluenceContentType::BlogPost,
            space_key: "ENG".to_string(),
            status: Some("current".to_string()),
            version: Some(3),
            parent_id: None,
            live_doc: false,
        };
        item
    }

    const BLOG_DOCUMENT: &str = "---\ntype: confluence\ncontent_type: blogpost\ninstance: https://org.atlassian.net\npage_id: '12345'\ntitle: Old Title\nspace_key: ENG\nstatus: current\nversion: 3\n---\n\nBody\n";

    fn plan_against(
        document: &str,
        target: &ContentItem,
        on_mismatch: OnMismatch,
    ) -> Result<PageWritePlan> {
        plan_page_write(
            &PageContent::from_document(document).unwrap(),
            "12345",
            target,
            SITE,
            on_mismatch,
            OnStaleVersion::Refuse(None),
        )
    }

    #[test]
    fn a_blog_posts_document_is_written_to_the_blog_post() {
        let plan = plan_against(BLOG_DOCUMENT, &blog_post(), OnMismatch::Refuse(None)).unwrap();
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        assert_eq!(plan.base_version, Some(3));
    }

    #[test]
    fn a_blog_posts_document_is_refused_by_a_page() {
        let err = plan_against(BLOG_DOCUMENT, &page(), OnMismatch::Refuse(Some("pass --x")))
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("Refusing to write page 12345"), "{err}");
        assert!(
            err.contains("it is a blog post's document (`content_type: blogpost`), not a page's"),
            "{err}"
        );
        assert!(err.contains("pass --x"), "{err}");
    }

    #[test]
    fn a_pages_document_is_refused_by_a_blog_post() {
        let document = DOCUMENT.replace("parent_id: '100'\n", "");
        let err = plan_against(&document, &blog_post(), OnMismatch::Refuse(None))
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("Refusing to write blog post 12345"),
            "{err}"
        );
        assert!(err.contains("it is a page's document"), "{err}");
    }

    #[test]
    fn an_allowed_mismatch_of_content_type_writes_title_and_body() {
        let plan = plan_against(BLOG_DOCUMENT, &page(), OnMismatch::Allow).unwrap();
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
        assert!(plan.warnings[0].contains("does not describe page 12345"));
    }

    #[test]
    fn a_document_naming_no_content_may_be_written_to_a_blog_post() {
        let document =
            "---\ntype: confluence\ninstance: ''\ntitle: Fresh\nspace_key: ''\n---\n\nBody\n";
        let plan = plan_against(document, &blog_post(), OnMismatch::Refuse(None)).unwrap();
        assert_eq!(plan.title.as_deref(), Some("Fresh"));
    }

    #[test]
    fn check_target_compares_content_types_before_any_request() {
        let blog = PageContent::from_document(BLOG_DOCUMENT).unwrap();
        assert!(check_target(
            &blog,
            "12345",
            ConfluenceContentType::BlogPost,
            None,
            OnMismatch::Refuse(None)
        )
        .is_ok());
        assert!(check_target(
            &blog,
            "12345",
            ConfluenceContentType::Page,
            None,
            OnMismatch::Refuse(None)
        )
        .is_err());
    }

    #[test]
    fn a_stale_blog_post_document_names_the_blog_post() {
        let document = BLOG_DOCUMENT.replace("version: 3", "version: 2");
        let err = plan_against(&document, &blog_post(), OnMismatch::Refuse(None))
            .unwrap_err()
            .to_string();
        assert!(err.contains("but blog post 12345 is at version 3"), "{err}");
    }

    #[test]
    fn a_blog_post_has_no_parent_to_change() {
        let document = BLOG_DOCUMENT.replace("version: 3", "version: 3\nparent_id: '5'");
        let err = plan_against(&document, &blog_post(), OnMismatch::Refuse(None))
            .unwrap_err()
            .to_string();
        assert!(err.contains("a blog post has no parent page"), "{err}");
        assert!(!err.contains("confluence move"), "{err}");
    }

    #[test]
    fn a_trashed_blog_post_is_named_as_one() {
        let mut trashed = blog_post();
        trashed.metadata = ContentMetadata::Confluence {
            content_type: ConfluenceContentType::BlogPost,
            space_key: "ENG".to_string(),
            status: Some("trashed".to_string()),
            version: Some(3),
            parent_id: None,
            live_doc: false,
        };
        let err = plan_against(BLOG_DOCUMENT, &trashed, OnMismatch::Refuse(None))
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("Blog post 12345 is trashed"), "{err}");
        assert!(err.contains("only current and draft blog posts"), "{err}");
    }

    #[test]
    fn a_target_without_confluence_metadata_is_refused_as_unread() {
        let mut target = page();
        target.metadata = ContentMetadata::Jira {
            status: None,
            issue_type: None,
            assignee: None,
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: None,
            labels: vec![],
            parent: None,
        };
        let err = plan_against(DOCUMENT, &target, OnMismatch::Refuse(None))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Page 12345 was not read as a Confluence page"),
            "{err}"
        );
    }

    /// [`page`] holding the body `markdown`.
    fn page_with_body(markdown: &str) -> ContentItem {
        let mut target = page();
        target.body_adf = Some(serde_json::to_value(markdown_to_adf(markdown).unwrap()).unwrap());
        target
    }

    fn plan_on(content: &PageContent, target: &ContentItem) -> PageWritePlan {
        plan_page_write(
            content,
            "12345",
            target,
            SITE,
            OnMismatch::Allow,
            OnStaleVersion::Overwrite,
        )
        .unwrap()
    }

    #[test]
    fn a_document_with_the_pages_title_and_body_is_unchanged() {
        let content = PageContent::from_document(DOCUMENT).unwrap();
        let plan = plan_on(&content, &page_with_body("Body"));
        assert!(plan.unchanged);
        assert_eq!(plan.title, None);
    }

    #[test]
    fn bare_markdown_with_the_pages_body_is_unchanged() {
        let content = PageContent::from_markdown("Body\n").unwrap();
        assert!(plan_on(&content, &page_with_body("Body")).unchanged);
    }

    #[test]
    fn a_new_title_or_body_is_a_change() {
        let retitled = content("title: Old Title", "title: New Title");
        assert!(!plan_on(&retitled, &page_with_body("Body")).unchanged);

        let rewritten = content("\nBody\n", "\nNew body\n");
        assert!(!plan_on(&rewritten, &page_with_body("Body")).unchanged);
    }

    #[test]
    fn a_page_read_without_its_body_is_never_unchanged() {
        let content = PageContent::from_document(DOCUMENT).unwrap();
        assert!(!plan_on(&content, &page()).unchanged);
    }

    #[test]
    fn the_unchanged_message_names_the_content_and_the_way_round_it() {
        assert_eq!(
            unchanged_message(
                ConfluenceContentType::BlogPost,
                "7",
                "pass --allow-unchanged"
            ),
            "No changes detected: blog post 7 already has this title and body, so nothing \
             was written. To send it anyway, pass --allow-unchanged"
        );
    }

    #[test]
    fn a_write_that_made_no_version_is_not_called_an_update() {
        assert_eq!(
            written_message(ConfluenceContentType::Page, "7", UpdateOutcome::Unreported),
            "Updated 7 successfully."
        );
        assert_eq!(
            written_message(
                ConfluenceContentType::Page,
                "7",
                UpdateOutcome::NewVersion(3)
            ),
            "Updated 7 successfully (version 3)."
        );
        assert_eq!(
            written_message(
                ConfluenceContentType::BlogPost,
                "7",
                UpdateOutcome::KeptVersion(2)
            ),
            "Confluence accepted the update of blog post 7 but made no new version: it is still \
             at version 2."
        );
    }

    #[test]
    fn a_version_is_reported_only_when_the_answer_names_it() {
        use UpdateOutcome::{KeptVersion, NewVersion, Unreported};
        for (held, before, sent, outcome) in [
            (Some(7), 6, 7, NewVersion(7)),
            (Some(6), 6, 7, KeptVersion(6)),
            // No version in the answer.
            (None, 6, 7, Unreported),
            // A version that was neither sent nor there before.
            (Some(9), 6, 7, Unreported),
            // A draft stays at version 1.
            (Some(1), 1, 1, Unreported),
        ] {
            assert_eq!(
                UpdateOutcome::from_answer(held, before, sent),
                outcome,
                "{held:?} {before} {sent}"
            );
        }
    }

    #[test]
    fn a_dry_run_verdict_names_the_versions_it_knows() {
        assert_eq!(
            would_update_verdict(Some(6), Some(7), false),
            "would update v6 -> v7"
        );
        assert_eq!(
            would_update_verdict(Some(1), Some(1), false),
            "would update draft (no new version)"
        );
        assert_eq!(
            would_update_verdict(Some(1), Some(1), true),
            "would update draft (no new version)"
        );
        assert_eq!(would_update_verdict(None, None, false), "would update");
        assert!(would_update_verdict(Some(6), Some(7), true)
            .starts_with("would update v6 -> v7 (title and body unchanged"));
    }

    #[test]
    fn the_unchanged_edit_message_speaks_of_the_edit() {
        assert_eq!(
            unchanged_edit_message(ConfluenceContentType::Page, "7"),
            "No changes detected: the edit changes neither the title nor the body of page 7, \
             so no new version was written."
        );
    }

    /// A document read from page 12345 as `current`, planned over it as
    /// `then`.
    fn planned_over(
        current: &ContentItem,
        then: &ContentItem,
        on_stale: OnStaleVersion,
        edit: impl Fn(String) -> String,
    ) -> Result<PageWritePlan> {
        let site = "https://example.atlassian.net";
        let document = crate::atlassian::document::content_item_to_document(current, site)
            .unwrap()
            .render()
            .unwrap();
        let content = PageContent::from_document(&edit(document)).unwrap();
        plan_page_write(
            &content,
            "12345",
            then,
            site,
            OnMismatch::Refuse(None),
            on_stale,
        )
    }

    fn live_doc(title: &str, body: serde_json::Value) -> ContentItem {
        ContentItem {
            id: "12345".to_string(),
            title: title.to_string(),
            body_adf: Some(body),
            metadata: ContentMetadata::Confluence {
                content_type: ConfluenceContentType::Page,
                space_key: "ENG".to_string(),
                status: Some("current".to_string()),
                version: Some(1),
                parent_id: None,
                live_doc: true,
            },
        }
    }

    #[test]
    fn a_document_read_from_a_live_doc_is_held_to_its_digest() {
        // Issue rust-works/jiraiya#736.
        let text = |text: &str| crate::test_support::paragraph_body(text);
        let read = live_doc("Plan", text("Read."));
        let refuse = OnStaleVersion::Refuse(Some("pass --y"));
        for then in [
            live_doc("Plan", text("Typed since.")),
            live_doc("Renamed", text("Read.")),
        ] {
            let message = planned_over(&read, &then, refuse, |d| d)
                .unwrap_err()
                .to_string();
            assert!(
                message.starts_with("Stale document: the title or body of page 12345"),
                "{message}"
            );
            assert!(
                message.ends_with("with this document anyway, pass --y"),
                "{message}"
            );
            let plan = planned_over(&read, &then, OnStaleVersion::Overwrite, |d| d).unwrap();
            assert_eq!(
                plan.warnings,
                [
                    "overwriting page 12345, whose title or body has changed since the document \
                  was read, at the same version"
                ]
            );
        }

        // What the editor changes by itself, and a comment added since, are no
        // edit.
        let noise = serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "attrs": {"localId": "abc"}, "content": [
                {"type": "text", "text": "Re"},
                {"type": "text", "text": "ad.", "marks": [{"type": "annotation",
                    "attrs": {"id": "m", "annotationType": "inlineComment"}}]}]}]});
        for then in [read.clone(), live_doc("Plan", noise)] {
            let plan = planned_over(&read, &then, refuse, |d| d).unwrap();
            assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        }

        // What the user changes in the document is not compared.
        let plan = planned_over(&read, &read, refuse, |d| d.replace("Read.", "Mine.")).unwrap();
        assert!(!plan.unchanged);
    }

    #[test]
    fn a_read_of_a_live_doc_without_a_digest_is_written_with_a_warning() {
        let read = live_doc("Plan", crate::test_support::paragraph_body("Read."));
        let without = |line: &'static str| {
            move |document: String| {
                document
                    .split_inclusive('\n')
                    .filter(|l| !l.starts_with(line))
                    .collect::<String>()
            }
        };
        let refuse = OnStaleVersion::Refuse(None);
        let plan = planned_over(&read, &read, refuse, without("digest: ")).unwrap();
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
        assert!(
            plan.warnings[0].starts_with("page 12345 is a live doc"),
            "{:?}",
            plan.warnings
        );
        // A document with no `version` either does not claim to be a read.
        let plan = planned_over(&read, &read, refuse, |d| {
            without("version: ")(without("digest: ")(d))
        })
        .unwrap();
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    }

    #[test]
    fn only_a_read_of_a_live_doc_gives_a_digest() {
        let site = "https://example.atlassian.net";
        let mut item = live_doc("Plan", crate::test_support::paragraph_body("Read."));
        let render = |item: &ContentItem| {
            crate::atlassian::document::content_item_to_document(item, site)
                .unwrap()
                .render()
                .unwrap()
        };
        assert!(
            render(&item).contains("\nversion: 1\ndigest: sha256:"),
            "{}",
            render(&item)
        );
        let metadata = |status: &str, live_doc| ContentMetadata::Confluence {
            content_type: ConfluenceContentType::Page,
            space_key: "ENG".to_string(),
            status: Some(status.to_string()),
            version: Some(1),
            parent_id: None,
            live_doc,
        };
        item.metadata = metadata("current", false);
        assert!(!render(&item).contains("digest"), "{}", render(&item));

        // A read of an older version is not one of what the live doc holds.
        item.metadata = metadata("historical", true);
        assert!(!render(&item).contains("digest"), "{}", render(&item));
        let section = crate::atlassian::section_view::section_document(
            &ContentItem {
                body_adf: Some(crate::test_support::sectioned_body()),
                ..item
            },
            site,
            &crate::atlassian::adf_patch::SectionSelector {
                heading: "Install".to_string(),
                level: None,
                occurrence: None,
            },
        )
        .unwrap();
        assert!(!section.contains("digest"), "{section}");
    }

    #[test]
    fn a_blank_version_message_is_refused() {
        check_version_message(None).unwrap();
        check_version_message(Some("why")).unwrap();
        for blank in ["", "  ", "\n\t"] {
            let err = check_version_message(Some(blank)).unwrap_err();
            assert!(err.to_string().contains("is blank"), "{err}");
        }
    }

    #[test]
    fn a_message_for_a_draft_is_warned_about() {
        let draft = page_with_status("draft");
        let warning = draft_message_warning(Some("why"), &draft).unwrap();
        assert!(
            warning.contains("is a draft, which has no version history"),
            "{warning}"
        );
        assert_eq!(draft_message_warning(None, &draft), None);
        assert_eq!(
            draft_message_warning(Some("why"), &page_with_status("current")),
            None
        );
    }

    #[test]
    fn a_message_that_was_not_recorded_is_said_so() {
        assert_eq!(unrecorded_message_note(None), "");
        assert_eq!(
            unrecorded_message_note(Some("why")),
            " The version message was not recorded."
        );
    }

    #[test]
    fn write_only_warnings_are_omitted_from_skipped_warnings() {
        // Issue rust-works/jiraiya#815: a skipped unchanged write must not warn
        // about overwrites, replacements, applied mismatches or body rewrites
        // it did not perform, while still keeping those warnings for a write
        // that is sent (e.g. `--allow-unchanged`).
        let target = page_with_body("Body");

        // Stale version (`--ignore-version`).
        let stale = plan_on(&content("version: 3", "version: 1"), &target);
        assert!(stale.unchanged);
        assert!(
            stale
                .warnings
                .iter()
                .any(|w| w.contains("overwriting version 3")),
            "{:?}",
            stale.warnings
        );
        assert!(
            stale.skipped_warnings.is_empty(),
            "{:?}",
            stale.skipped_warnings
        );

        // Allowed mismatch (`--allow-mismatch`).
        let mismatch = plan_on(&content("page_id: '12345'", "page_id: '999'"), &target);
        assert!(mismatch.unchanged);
        assert!(
            mismatch
                .warnings
                .iter()
                .any(|w| w.contains("only its title and body are applied")),
            "{:?}",
            mismatch.warnings
        );
        assert!(
            mismatch.skipped_warnings.is_empty(),
            "{:?}",
            mismatch.skipped_warnings
        );

        // Live doc without a digest.
        let live = live_doc("Plan", crate::test_support::paragraph_body("Read."));
        let no_digest = planned_over(&live, &live, OnStaleVersion::Refuse(None), |d| {
            d.split_inclusive('\n')
                .filter(|l| !l.starts_with("digest: "))
                .collect()
        })
        .unwrap();
        assert!(no_digest.unchanged);
        assert!(
            no_digest
                .warnings
                .iter()
                .any(|w| w.contains("what it holds now is replaced")),
            "{:?}",
            no_digest.warnings
        );
        assert!(
            no_digest.skipped_warnings.is_empty(),
            "{:?}",
            no_digest.skipped_warnings
        );

        // Live doc with a stale digest (`--ignore-version`), whose title and
        // body happen to match what the live doc now holds.
        let stale_digest = planned_over(&live, &live, OnStaleVersion::Overwrite, |d| {
            d.split_inclusive('\n')
                .map(|l| {
                    if l.starts_with("digest: ") {
                        "digest: sha256:0000\n"
                    } else {
                        l
                    }
                })
                .collect()
        })
        .unwrap();
        assert!(stale_digest.unchanged);
        assert!(
            stale_digest
                .warnings
                .iter()
                .any(|w| w.contains("overwriting page 12345")),
            "{:?}",
            stale_digest.warnings
        );
        assert!(
            stale_digest.skipped_warnings.is_empty(),
            "{:?}",
            stale_digest.skipped_warnings
        );

        // Body rewrite warning on an unchanged body.
        let tel_body = "[desk](tel:+1555)";
        let body_warn = plan_on(&content("Body", tel_body), &page_with_body(tel_body));
        assert!(body_warn.unchanged);
        assert!(
            body_warn
                .warnings
                .iter()
                .any(|w| w.contains("\"desk\" as `#`")),
            "{:?}",
            body_warn.warnings
        );
        assert!(
            body_warn.skipped_warnings.is_empty(),
            "{:?}",
            body_warn.skipped_warnings
        );
    }

    #[test]
    fn always_applicable_warnings_stay_in_skipped_warnings() {
        let target = page_with_body("Body");

        // Empty title kept as is.
        let empty_title = plan_on(&content("title: Old Title", "title: ''"), &target);
        assert!(empty_title.unchanged);
        assert_eq!(empty_title.skipped_warnings, empty_title.warnings);
        assert!(empty_title.skipped_warnings[0].contains("title is empty"));

        // Mismatched instance without `page_id` is worded accurately whether
        // written or skipped.
        let other_site = PageContent::from_document(
            "---\ntype: confluence\ninstance: https://other.atlassian.net\ntitle: Old Title\nspace_key: ENG\n---\n\nBody\n",
        )
        .unwrap();
        let mut plan = plan_on(&other_site, &target);
        assert!(plan.unchanged);
        assert_eq!(plan.skipped_warnings, plan.warnings);
        assert!(
            plan.skipped_warnings[0].contains(
                "the document's `instance` is https://other.atlassian.net, but the target is on"
            ),
            "{:?}",
            plan.skipped_warnings
        );
        assert!(
            !plan.skipped_warnings[0].contains("being written to"),
            "{:?}",
            plan.skipped_warnings
        );

        // Caller warnings added via `push_warning` appear in both lists.
        plan.push_warning("draft warning".to_string());
        assert_eq!(
            plan.warnings.last().map(String::as_str),
            Some("draft warning")
        );
        assert_eq!(
            plan.skipped_warnings.last().map(String::as_str),
            Some("draft warning")
        );
    }

    #[test]
    fn allow_mismatch_warns_on_borrowed_annotations_and_media() {
        let mut target = page();
        target.body_adf = Some(
            serde_json::to_value(
                markdown_to_adf("[kept]{annotation-id=\"keep-1\" annotation-type=inlineComment}\n")
                    .unwrap(),
            )
            .unwrap(),
        );

        let doc = PageContent::from_document(
            "---\ntype: confluence\ninstance: https://org.atlassian.net\npage_id: '99999'\ntitle: Borrowed\nspace_key: ENG\n---\n\n\
             [kept]{annotation-id=\"keep-1\" annotation-type=inlineComment} and \
             [one]{annotation-id=\"from-other-1\" annotation-type=inlineComment} and \
             [two]{annotation-id=\"from-other-2\" annotation-type=inlineComment}\n\n\
             ![img](){type=file id=file-1 collection=contentId-99999}\n\n\
             ![own](){type=file id=file-own collection=contentId-12345}\n",
        )
        .unwrap();

        let plan = plan_page_write(
            &doc,
            "12345",
            &target,
            SITE,
            OnMismatch::Allow,
            OnStaleVersion::Refuse(None),
        )
        .unwrap();
        assert_eq!(plan.warnings.len(), 3, "{:?}", plan.warnings);
        assert!(plan.warnings[0].contains("does not describe page 12345"));
        assert!(
            plan.warnings[1]
                .contains("2 `annotation` marks (first id \"from-other-1\") not on page 12345"),
            "{}",
            plan.warnings[1]
        );
        assert!(
            plan.warnings[2].contains("file-1")
                && plan.warnings[2].contains("content 99999")
                && !plan.warnings[2].contains("file-own"),
            "{}",
            plan.warnings[2]
        );
        assert!(
            plan.skipped_warnings.is_empty(),
            "{:?}",
            plan.skipped_warnings
        );
    }

    #[test]
    fn allow_mismatch_single_borrowed_annotation_and_offline_mode() {
        let body = markdown_to_adf(
            "[one]{annotation-id=\"ann-1\" annotation-type=inlineComment}\n\n\
             ![img](){type=file id=file-1 collection=contentId-99999}\n",
        )
        .unwrap();

        // Online (with current body lacking ann-1): mentions "not on page 12345".
        let current = markdown_to_adf("Plain target body\n").unwrap();
        let online = borrowed_reference_warnings(
            &body,
            Some(&current),
            "12345",
            ConfluenceContentType::Page,
            false,
        );
        assert_eq!(online.len(), 2, "{online:?}");
        assert!(
            online[0].contains("an `annotation` mark (id \"ann-1\") not on page 12345"),
            "{}",
            online[0]
        );

        // Offline (no current body): omits "not on page 12345".
        let offline =
            borrowed_reference_warnings(&body, None, "12345", ConfluenceContentType::Page, false);
        assert_eq!(offline.len(), 2, "{offline:?}");
        assert!(
            offline[0].contains("an `annotation` mark (id \"ann-1\"); it may belong"),
            "{}",
            offline[0]
        );
    }

    #[test]
    fn allow_mismatch_without_borrowed_references_adds_no_extra_warning() {
        let mut target = page();
        target.body_adf = Some(serde_json::to_value(markdown_to_adf("Plain\n").unwrap()).unwrap());

        let doc = PageContent::from_document(
            "---\ntype: confluence\ninstance: https://org.atlassian.net\npage_id: '99999'\ntitle: Clean\nspace_key: ENG\n---\n\n\
             Just text and ![ext](https://example.com/pic.png)\n",
        )
        .unwrap();

        let plan = plan_page_write(
            &doc,
            "12345",
            &target,
            SITE,
            OnMismatch::Allow,
            OnStaleVersion::Refuse(None),
        )
        .unwrap();
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
        assert!(plan.warnings[0].contains("does not describe page 12345"));
    }

    #[test]
    fn allow_mismatch_cross_site_warns_even_when_numeric_page_id_matches() {
        let target = page();
        let doc = PageContent::from_document(
            "---\ntype: confluence\ninstance: https://other.atlassian.net\npage_id: '12345'\ntitle: Cross-site\nspace_key: ENG\n---\n\n\
             ![img](){type=file id=file-1 collection=contentId-12345}\n",
        )
        .unwrap();

        let plan = plan_page_write(
            &doc,
            "12345",
            &target,
            SITE,
            OnMismatch::Allow,
            OnStaleVersion::Refuse(None),
        )
        .unwrap();
        assert_eq!(plan.warnings.len(), 2, "{:?}", plan.warnings);
        assert!(
            plan.warnings[1].contains("another site"),
            "{}",
            plan.warnings[1]
        );
        assert!(plan.warnings[1].contains("file-1"), "{}", plan.warnings[1]);
    }
}
