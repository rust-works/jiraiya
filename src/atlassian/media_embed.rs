//! Embeds Jira and Confluence attachments as images in JFM bodies.
//!
//! JFM embeds an uploaded file as `![alt](){type=file id=<media-id> collection=…}`.
//! The `id` there is the file's Atlassian Media Services UUID, not the
//! attachment ID. Jira's REST API reveals it only through the redirect that
//! `GET /rest/api/3/attachment/content/{id}` answers with
//! ([`AtlassianClient::get_attachment_media_ref`]), with an empty collection.
//! Confluence reports it as the attachment's `fileId`, with the collection
//! `contentId-<page id>`. [`AttachmentStore`] hides the difference.
//!
//! This module closes that gap in three places:
//!
//! - [`describe_uploaded`] adds `media_id`, `collection` and a ready-made
//!   `jfm` snippet to freshly uploaded Jira attachments, and
//!   [`confluence_jfm`] the `jfm` snippet to a Confluence one.
//! - [`embed_images`] rewrites `![alt](attachment:<id-or-filename>)` in a JFM
//!   body into the media form before the body is converted to ADF.
//! - With [`EmbedOptions::upload_images`] it also uploads images referenced
//!   by a local path (`![alt](img/shot.png)`) and embeds them.
//!
//! `confluence push` publishes the local images of a whole folder of pages
//! ([`crate::atlassian::confluence_push`]); this module serves the tools that
//! write one body, or one section of it: a Jira description or comment, a
//! Confluence page or comment. Both decide which local files a document may
//! name with `resolve_image_file`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;

use crate::atlassian::attachment_refs::AttachmentRefs;
use crate::atlassian::attrs::{format_kv, parse_attrs, Attrs};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_api::{storable_attachment_name, ConfluenceApi};
use crate::atlassian::confluence_types::{ConfluenceAttachment, ConfluenceContentType};
use crate::atlassian::convert::read_image;
use crate::atlassian::directive::{
    find_closing_bracket, is_container_close, try_parse_container_open,
};
use crate::atlassian::fence::{classify_lines, FenceLine};
use crate::atlassian::jira_types::JiraAttachment;
use crate::atlassian::warnings;
use crate::utils::checked_file::{read_resolved, CheckedFile};
use crate::utils::path::display_path;

/// The prefix of an image target that names an attachment of the issue or
/// page being written.
pub const ATTACHMENT_SCHEME: &str = "attachment:";

/// The most attachment filenames an "unknown attachment" error lists.
const MAX_LISTED_FILENAMES: usize = 20;

/// The longest Media Services file ID accepted from a redirect.
const MAX_MEDIA_ID_LEN: usize = 64;

/// The extensions a local image may have to be uploaded, compared ignoring
/// case: a body names other local files only by mistake, or to have them
/// leave the machine.
const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "tif", "tiff", "ico", "avif", "heic",
];

/// The longest path tried before a `?` or `#` of an image target. No file has
/// a longer one, and the bound keeps a target full of them cheap to read.
const MAX_IMAGE_PATH_BYTES: usize = 4096;

/// The largest local image uploaded, in bytes.
const MAX_LOCAL_IMAGE_BYTES: u64 = 25 * 1024 * 1024;

/// The Media Services reference behind an attachment: what an ADF `media`
/// node names it by.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MediaRef {
    /// Media Services file UUID (the `id` of an ADF `media` node).
    pub media_id: String,
    /// Media Services collection: empty for a Jira attachment,
    /// `contentId-<page id>` for a Confluence one.
    pub collection: String,
}

/// Reads the `Location` of the attachment-content redirect.
///
/// It points at `https://api.media.atlassian.com/file/<media-id>/binary?…`:
/// the path segment after `file` is the media ID and the `collection` query
/// parameter (absent or empty for a Jira attachment) the collection.
///
/// # Errors
///
/// When the location is not an absolute URL or has no media ID. The error
/// never repeats the URL, whose query carries a short-lived access token.
pub fn parse_media_location(location: &str) -> Result<MediaRef> {
    let url = url::Url::parse(location.trim())
        .map_err(|_| anyhow!("the redirect location is not an absolute URL"))?;
    let segments: Vec<&str> = url
        .path_segments()
        .map(Iterator::collect)
        .unwrap_or_default();
    let media_id = segments
        .iter()
        .position(|segment| *segment == "file")
        .and_then(|index| segments.get(index + 1))
        .filter(|segment| is_media_id(segment))
        .ok_or_else(|| anyhow!("the redirect location has no `/file/<media-id>/` path"))?;
    let collection = url
        .query_pairs()
        .find(|(name, _)| name == "collection")
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default();
    Ok(MediaRef {
        media_id: (*media_id).to_string(),
        collection,
    })
}

/// Whether `segment` looks like a Media Services file ID (a UUID).
fn is_media_id(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= MAX_MEDIA_ID_LEN
        && segment.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// The JFM image that embeds `media`, e.g.
/// `![shot.png](){type=file id=0f6c… collection=}`.
#[must_use]
pub fn jfm_media_snippet(alt: &str, media: &MediaRef) -> String {
    format!(
        "![{}](){}",
        sanitize_alt(alt),
        media_attr_block(media, None)
    )
}

/// `alt` without the brackets that would end the alt text of `![alt](…)`.
fn sanitize_alt(alt: &str) -> String {
    alt.chars().filter(|c| !matches!(c, '[' | ']')).collect()
}

/// The `{type=file id=… collection=…}` block, keeping the other attributes
/// of `extra` (such as `width` or `layout`) after the media triple, in the
/// order they were written.
pub(crate) fn media_attr_block(media: &MediaRef, extra: Option<&Attrs>) -> String {
    let mut parts = vec![
        "type=file".to_string(),
        format_kv("id", &media.media_id),
        format_kv("collection", &media.collection),
    ];
    if let Some(extra) = extra {
        let mut seen: HashMap<&str, usize> = HashMap::new();
        for key in extra.keys_in_order() {
            if matches!(key, "type" | "id" | "collection") {
                continue;
            }
            let occurrence = seen.entry(key).or_insert(0);
            let values = extra.get_all(key);
            match values.get(*occurrence) {
                Some(value) => parts.push(format_kv(key, value)),
                None if extra.has_flag(key) => parts.push(key.to_string()),
                None => {}
            }
            *occurrence += 1;
        }
    }
    format!("{{{}}}", parts.join(" "))
}

// ── Finding images in a JFM body ────────────────────────────────────

/// One `![alt](target){attrs}` in a JFM body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImageRef<'a> {
    /// Byte offset of the leading `!`.
    pub start: usize,
    /// Byte offset just past the image, a trailing `{…}` block included.
    pub end: usize,
    /// The alt text between the brackets.
    pub alt: &'a str,
    /// The target between the parentheses, angle brackets removed. That of an
    /// `attachment:` reference is the address the conversion to ADF reads,
    /// its escapes resolved and its title left out.
    pub target: Cow<'a, str>,
    /// The title of an `attachment:` reference.
    pub title: Option<String>,
    /// The attribute block right after the image, if any.
    pub attrs: Option<Attrs>,
}

/// What an image target points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageTarget<'a> {
    /// `attachment:<id-or-filename>`: an attachment of the issue or page.
    Attachment(&'a str),
    /// A local file path (no URL scheme).
    LocalPath(&'a str),
    /// A URL, an anchor, or an already embedded `()` media node.
    Other,
}

/// What follows [`ATTACHMENT_SCHEME`] in `target`, when it starts with it. A
/// URL scheme ignores case.
pub(crate) fn attachment_spec(target: &str) -> Option<&str> {
    let (scheme, spec) = target.split_at_checked(ATTACHMENT_SCHEME.len())?;
    scheme
        .eq_ignore_ascii_case(ATTACHMENT_SCHEME)
        .then_some(spec)
}

/// Classifies an image target.
pub(crate) fn classify_target(target: &str) -> ImageTarget<'_> {
    let target = target.trim();
    if let Some(spec) = attachment_spec(target) {
        return ImageTarget::Attachment(spec.trim());
    }
    // `#top` is an anchor; `#1.png` can be a file.
    let anchor = target.starts_with('#') && !may_name_an_image(target);
    if target.is_empty() || anchor || has_url_scheme(target) {
        return ImageTarget::Other;
    }
    ImageTarget::LocalPath(target)
}

/// Whether `target` starts with a URL scheme such as `https:` or `data:`, or
/// is protocol-relative. A single letter before the colon is a Windows drive
/// (`C:\…`), not a scheme.
fn has_url_scheme(target: &str) -> bool {
    if target.starts_with("//") {
        return true;
    }
    let Some((scheme, _)) = target.split_once(':') else {
        return false;
    };
    scheme.len() > 1
        && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// Finds every image in `markdown` outside fenced code blocks, inline code
/// spans and captions.
pub(crate) fn find_image_refs(markdown: &str) -> Vec<ImageRef<'_>> {
    let lines: Vec<&str> = markdown.split_inclusive('\n').collect();
    let bare: Vec<&str> = lines
        .iter()
        .map(|line| line.trim_end_matches(['\n', '\r']))
        .collect();
    let kinds = classify_lines(&bare);
    let mut refs = Vec::new();
    let mut offset = 0;
    // What the line that opened a caption is indented and quoted by.
    let mut caption: Option<String> = None;
    for (line, kind) in lines.iter().zip(kinds) {
        if kind == FenceLine::Text {
            // A caption holds no image, so none there is embedded, or uploaded
            // for: the conversion keeps its alt text, and says so.
            let block = line.trim_start_matches([' ', '\t', '>']);
            // The space after a `>` is optional, so it does not tell lines apart.
            let lead = line[..line.len() - block.len()].replace("> ", ">");
            let block = block.trim_end();
            // One never closed ends with the quote or list item it is in: at a
            // line indented or quoted by less. A blank line can be part of a
            // list item, but not of a quote.
            caption = caption.filter(|opened| {
                let quotes = &opened[..opened.rfind('>').map_or(0, |at| at + 1)];
                lead.starts_with(opened.as_str()) || block.is_empty() && lead.starts_with(quotes)
            });
            if caption.is_some() {
                if is_container_close(block, 3) {
                    caption = None;
                }
            } else if try_parse_container_open(block).is_some_and(|(d, _)| d.name == "caption") {
                caption = Some(lead);
            } else {
                scan_line(line, offset, &mut refs);
            }
        }
        offset += line.len();
    }
    refs
}

/// Reads the image at `start` of `line` (the `!`), if the conversion to ADF
/// reads one there.
///
/// Its brackets must pair, or it must be a block of its own, where the alt text
/// may hold a lone `[`: a stray `![` among text is otherwise text, and takes no
/// later link or image for its own. A block of its own also takes an attribute
/// block that spaces set off; among text, that is text.
fn image_at(line: &str, start: usize) -> Option<ImageRef<'_>> {
    let mut image = parse_image_at(line, start)?;
    let before = &line[..start];
    let starts_line = before.chars().all(|c| " \t>-*+.)[0123456789".contains(c));
    if starts_line && image.attrs.is_none() {
        let rest = line[image.end..].trim_start();
        if let Some((end, attrs)) = parse_attrs(rest, 0) {
            if matches!(rest[end..].trim(), "" | "\\") {
                image.end = line.len() - rest.len() + end;
                image.attrs = Some(attrs);
            }
        }
    }
    let paired = find_closing_bracket(&line[start + 1..]) == Some(image.alt.len() + 1);
    let after = line[image.end..].trim();
    let block = starts_line
        && (matches!(after, "" | "\\") || before.ends_with('[') && after.starts_with("]("));
    (paired || block).then_some(image)
}

/// Collects the images of one line, outside code spans.
fn scan_line<'a>(line: &'a str, offset: usize, refs: &mut Vec<ImageRef<'a>>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'`' => i = skip_code_span(line, i),
            b'!' if bytes.get(i + 1) == Some(&b'[') => {
                if let Some(image) = image_at(line, i) {
                    i = image.end;
                    refs.push(ImageRef {
                        start: offset + image.start,
                        end: offset + image.end,
                        ..image
                    });
                } else {
                    i += 2;
                }
            }
            _ => i += 1,
        }
    }
}

/// The index just past the code span that opens at `start`, or past the
/// backtick run when it is not closed on the line.
fn skip_code_span(line: &str, start: usize) -> usize {
    let run = line[start..].chars().take_while(|c| *c == '`').count();
    let delimiter = &line[start..start + run];
    let after = start + run;
    line[after..]
        .find(delimiter)
        .map_or(after, |pos| after + pos + run)
}

/// Reads `![alt](target){attrs}` at `start` (the `!`). The offsets of the
/// result are relative to `line`.
fn parse_image_at(line: &str, start: usize) -> Option<ImageRef<'_>> {
    // Delimited as the conversion delimits it: alt text and a title can hold
    // brackets and parentheses.
    let image = read_image(&line[start..])?;
    let (end, attrs) = attrs_after(line, start + image.len);
    // A filename is matched against the attachments as the content holds it,
    // which is not how JFM writes `a (1).png`.
    if attachment_spec(image.url.trim()).is_some() {
        return Some(ImageRef {
            start,
            end,
            alt: image.alt,
            target: image.url,
            title: image.title.map(Cow::into_owned),
            attrs,
        });
    }
    // A path is taken as written, so that `\` can separate its folders.
    let paren_open = start + "![".len() + image.alt.len() + 1;
    let raw_target = line[paren_open + 1..start + image.len - 1].trim();
    let target = raw_target
        .strip_prefix('<')
        .and_then(|t| t.strip_suffix('>'))
        .unwrap_or(raw_target);
    Some(ImageRef {
        start,
        end,
        alt: image.alt,
        target: Cow::Borrowed(target),
        title: None,
        attrs,
    })
}

/// The attribute block at `end` of `line`, if any, and where the image ends.
fn attrs_after(line: &str, end: usize) -> (usize, Option<Attrs>) {
    let parsed = line[end..]
        .starts_with('{')
        .then(|| parse_attrs(line, end))
        .flatten();
    match parsed {
        Some((end, attrs)) => (end, Some(attrs)),
        None => (end, None),
    }
}

/// Whether `markdown` holds an image [`embed_images`] would rewrite: an
/// `attachment:` reference or, with `upload_images`, a local path.
///
/// Lets a caller skip the attachment listing, and so any request, for a body
/// with nothing to embed.
#[must_use]
pub fn has_embeddable_images(markdown: &str, upload_images: bool) -> bool {
    has_embeddable_images_outside(markdown, upload_images, &[])
}

/// [`has_embeddable_images`], not counting those in the parts `unwritten` of
/// `markdown` ([`LeftAsIs::unwritten`]).
pub(crate) fn has_embeddable_images_outside(
    markdown: &str,
    upload_images: bool,
    unwritten: &[Range<usize>],
) -> bool {
    find_image_refs(markdown)
        .iter()
        .filter(|image| !is_unwritten(image, unwritten))
        .any(|image| is_embeddable(image, upload_images))
}

/// Whether `image` is in one of the parts `unwritten`.
fn is_unwritten(image: &ImageRef<'_>, unwritten: &[Range<usize>]) -> bool {
    unwritten.iter().any(|part| part.contains(&image.start))
}

/// Whether [`embed_images`] would rewrite `image`.
fn is_embeddable(image: &ImageRef<'_>, upload_images: bool) -> bool {
    match classify_target(&image.target) {
        ImageTarget::Attachment(_) => true,
        ImageTarget::LocalPath(_) => upload_images,
        ImageTarget::Other => false,
    }
}

// ── Attachment stores ───────────────────────────────────────────────

/// An attachment an image can embed, from Jira or Confluence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbedAttachment {
    /// Attachment ID (Jira `246725`, Confluence `att12345`).
    pub id: String,
    /// File name (for Confluence, the attachment title).
    pub filename: String,
    /// File size in bytes, when known.
    pub size: Option<u64>,
    /// The media reference, when the listing already gives it (Confluence).
    pub media: Option<MediaRef>,
}

impl From<JiraAttachment> for EmbedAttachment {
    fn from(attachment: JiraAttachment) -> Self {
        Self {
            id: attachment.id,
            filename: attachment.filename,
            size: Some(attachment.size),
            media: None,
        }
    }
}

/// Where the attachments of the content being written live: a Jira issue or
/// a Confluence page.
pub trait AttachmentStore: Sync {
    /// Names the container in messages, e.g. `PROJ-123` or `page 12345`.
    fn container(&self) -> String;
    /// The media collection an embedded attachment of the container names.
    fn collection(&self) -> String {
        String::new()
    }
    /// Fails if [`Self::upload`] would refuse one of `files` for its name,
    /// given the `attachments` of the container. Each file is the image target
    /// the body names it by, and its file name. Asked of all of them before
    /// any is uploaded.
    ///
    /// # Errors
    ///
    /// For a name the container cannot take. The default takes every name.
    fn check_upload_names(
        &self,
        _files: &[(&str, &str)],
        _attachments: &[EmbedAttachment],
    ) -> Result<()> {
        Ok(())
    }
    /// Lists every attachment of the container.
    fn list(&self) -> impl Future<Output = Result<Vec<EmbedAttachment>>> + Send;
    /// Uploads `files` as new attachments, returned in the order of `files`.
    fn upload(
        &self,
        files: &[CheckedFile],
    ) -> impl Future<Output = Result<Vec<EmbedAttachment>>> + Send;
    /// Reads the media reference that embeds `attachment`.
    fn media_ref(
        &self,
        attachment: &EmbedAttachment,
    ) -> impl Future<Output = Result<MediaRef>> + Send;
}

/// The attachments of a Jira issue.
///
/// The media ID comes from the attachment-content redirect
/// ([`AtlassianClient::get_attachment_media_ref`]); the collection is empty.
pub struct JiraAttachmentStore<'a> {
    client: &'a AtlassianClient,
    issue_key: &'a str,
}

impl<'a> JiraAttachmentStore<'a> {
    /// A store for the attachments of `issue_key`.
    #[must_use]
    pub fn new(client: &'a AtlassianClient, issue_key: &'a str) -> Self {
        Self { client, issue_key }
    }
}

impl AttachmentStore for JiraAttachmentStore<'_> {
    fn container(&self) -> String {
        self.issue_key.to_string()
    }

    async fn list(&self) -> Result<Vec<EmbedAttachment>> {
        let attachments = self.client.get_attachments(self.issue_key).await?;
        Ok(attachments.into_iter().map(EmbedAttachment::from).collect())
    }

    async fn upload(&self, files: &[CheckedFile]) -> Result<Vec<EmbedAttachment>> {
        let created = self
            .client
            .upload_checked_attachments(self.issue_key, files)
            .await?;
        Ok(created.into_iter().map(EmbedAttachment::from).collect())
    }

    async fn media_ref(&self, attachment: &EmbedAttachment) -> Result<MediaRef> {
        self.client.get_attachment_media_ref(&attachment.id).await
    }
}

/// The attachments of a Confluence page or blog post.
///
/// Confluence gives the media ID as the attachment's `fileId`; the collection
/// is `contentId-<page id>`.
pub struct ConfluenceAttachmentStore<'a> {
    api: &'a ConfluenceApi,
    page_id: &'a str,
    content_type: ConfluenceContentType,
}

impl<'a> ConfluenceAttachmentStore<'a> {
    /// A store for the attachments of page `page_id`.
    #[must_use]
    pub fn new(api: &'a ConfluenceApi, page_id: &'a str) -> Self {
        Self {
            api,
            page_id,
            content_type: ConfluenceContentType::Page,
        }
    }

    /// The store, naming its content in messages as a `content_type`.
    #[must_use]
    pub fn of_type(mut self, content_type: ConfluenceContentType) -> Self {
        self.content_type = content_type;
        self
    }
}

/// The media collection of the attachments of Confluence page `page_id`.
#[must_use]
pub fn confluence_collection(page_id: &str) -> String {
    format!("contentId-{page_id}")
}

/// `attachment`, with the media reference its `fileId` gives.
fn confluence_embed_attachment(attachment: ConfluenceAttachment, page_id: &str) -> EmbedAttachment {
    EmbedAttachment {
        media: attachment.file_id.map(|media_id| MediaRef {
            media_id,
            collection: confluence_collection(page_id),
        }),
        id: attachment.id,
        filename: attachment.title,
        size: attachment.file_size,
    }
}

impl AttachmentStore for ConfluenceAttachmentStore<'_> {
    fn container(&self) -> String {
        format!("{} {}", self.content_type, self.page_id)
    }

    fn collection(&self) -> String {
        confluence_collection(self.page_id)
    }

    /// As [`ConfluenceApi::upload_attachment`] does: a name Confluence would
    /// store as given, which neither an attachment of the page nor another of
    /// the files has in any case.
    fn check_upload_names(
        &self,
        files: &[(&str, &str)],
        attachments: &[EmbedAttachment],
    ) -> Result<()> {
        let page = self.container();
        let mut targets: HashMap<String, &str> = HashMap::new();
        for &(target, filename) in files {
            let name = storable_attachment_name(filename).with_context(|| {
                format!("Cannot upload the image `{target}` to {page}. Nothing was uploaded")
            })?;
            let wanted = name.to_lowercase();
            if let Some(other) = attachments
                .iter()
                .find(|a| a.filename.to_lowercase() == wanted)
            {
                bail!(
                    "Cannot upload the image `{target}` to {page}: attachment {id} is already \
                     named {title:?}. Confluence matches names without regard to case and does \
                     not keep both: embed that one as `{ATTACHMENT_SCHEME}{id}`, update it to \
                     give it a new version, or rename the file. Nothing was uploaded.",
                    id = other.id,
                    title = other.filename
                );
            }
            if let Some(first) = targets.insert(wanted, target) {
                bail!(
                    "Cannot upload both `{first}` and `{target}` to {page}: Confluence keeps one \
                     attachment of a name, without regard to case. Rename one of the two files. \
                     Nothing was uploaded."
                );
            }
        }
        Ok(())
    }

    async fn list(&self) -> Result<Vec<EmbedAttachment>> {
        // A limit of 0 lists every attachment.
        let listed = self.api.list_attachments(self.page_id, None, 0).await?;
        Ok(listed
            .results
            .into_iter()
            .map(|a| confluence_embed_attachment(a, self.page_id))
            .collect())
    }

    async fn upload(&self, files: &[CheckedFile]) -> Result<Vec<EmbedAttachment>> {
        let mut created = Vec::with_capacity(files.len());
        for file in files {
            let attachment =
                match self
                    .api
                    .upload_checked_attachment(self.page_id, file, None, None, true)
                    .await
                {
                    Ok(attachment) => attachment,
                    Err(error) if created.is_empty() => return Err(error),
                    // The files before this one are on the page, and the caller
                    // gets none of them back to report.
                    Err(error) => {
                        return Err(error.context(format!(
                        "Uploading {} failed. {} of {} image(s) had already been uploaded to {} \
                         and stay there: {}",
                        file.path().file_name().unwrap_or_default().to_string_lossy(),
                        created.len(),
                        files.len(),
                        self.container(),
                        names_and_ids(&created)
                    )))
                    }
                };
            created.push(confluence_embed_attachment(attachment, self.page_id));
        }
        Ok(created)
    }

    async fn media_ref(&self, attachment: &EmbedAttachment) -> Result<MediaRef> {
        if let Some(media) = &attachment.media {
            return Ok(media.clone());
        }
        let fetched = self.api.get_attachment(&attachment.id).await?;
        let page_id = fetched.page_id.clone();
        let page_id = page_id.as_deref().unwrap_or(self.page_id);
        confluence_embed_attachment(fetched, page_id)
            .media
            .ok_or_else(|| {
                anyhow!(
                    "Confluence gives no file ID for attachment {}",
                    attachment.id
                )
            })
    }
}

/// `name (id …)` for each of `attachments`, to say which files were uploaded.
fn names_and_ids(attachments: &[EmbedAttachment]) -> String {
    let named: Vec<String> = attachments
        .iter()
        .map(|a| format!("{} (id {})", a.filename, a.id))
        .collect();
    named.join(", ")
}

// ── Resolving attachments ───────────────────────────────────────────

/// The attachment `spec` names: an attachment ID, else an exact filename.
///
/// Several attachments of one filename resolve to the newest (the highest ID:
/// Jira numbers attachments in ascending order), with a warning. Confluence
/// holds one attachment per filename on a page, so a Confluence filename never
/// matches twice.
pub(crate) fn resolve_attachment<'a>(
    attachments: &'a [EmbedAttachment],
    container: &str,
    spec: &str,
) -> Result<(&'a EmbedAttachment, Option<String>)> {
    if spec.is_empty() {
        bail!(
            "`{ATTACHMENT_SCHEME}` needs an attachment ID or filename, e.g. `attachment:shot.png`"
        );
    }
    if let Some(attachment) = attachments.iter().find(|a| a.id == spec) {
        return Ok((attachment, None));
    }
    let matches: Vec<&EmbedAttachment> =
        attachments.iter().filter(|a| a.filename == spec).collect();
    match matches.as_slice() {
        [] => Err(unknown_attachment_error(attachments, container, spec)),
        [only] => Ok((only, None)),
        several => {
            let newest = newest_attachment(several.iter().copied())
                .ok_or_else(|| anyhow!("No attachment matches `{spec}`"))?;
            let warning = format!(
                "`{ATTACHMENT_SCHEME}{spec}` matches {} attachments on {container}; \
                 embedding the newest (id {})",
                several.len(),
                newest.id
            );
            Ok((newest, Some(warning)))
        }
    }
}

/// The attachment with the highest ID, the digits of the ID compared as a
/// number (`10010` after `9999`).
fn newest_attachment<'a>(
    attachments: impl Iterator<Item = &'a EmbedAttachment>,
) -> Option<&'a EmbedAttachment> {
    attachments.max_by_key(|a| {
        let digits: String = a.id.chars().filter(char::is_ascii_digit).collect();
        (digits.parse::<u64>().unwrap_or(0), a.id.clone())
    })
}

/// The error for an `attachment:` reference that matches nothing.
fn unknown_attachment_error(
    attachments: &[EmbedAttachment],
    container: &str,
    spec: &str,
) -> anyhow::Error {
    if attachments.is_empty() {
        return anyhow!(
            "Unknown attachment `{ATTACHMENT_SCHEME}{spec}`: {container} has no attachments \
             (upload the file first, or embed a local path with `upload_images`). Nothing was \
             sent"
        );
    }
    let mut names: Vec<&str> = attachments.iter().map(|a| a.filename.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    let more = names.len().saturating_sub(MAX_LISTED_FILENAMES);
    names.truncate(MAX_LISTED_FILENAMES);
    let suffix = if more > 0 {
        format!(", … and {more} more")
    } else {
        String::new()
    };
    anyhow!(
        "Unknown attachment `{ATTACHMENT_SCHEME}{spec}`: no attachment of {container} has that \
         ID or filename. Nothing was sent. Attachments: {}{suffix}",
        names.join(", ")
    )
}

// ── Upload results ──────────────────────────────────────────────────

/// An uploaded attachment, and what it takes to embed it in JFM.
#[derive(Debug, Clone, Serialize)]
pub struct EmbeddableAttachment<T> {
    /// The attachment as the API returned it.
    #[serde(flatten)]
    pub attachment: T,
    /// Media Services file UUID, or `None` when it could not be read.
    pub media_id: Option<String>,
    /// Media Services collection (empty for a Jira attachment,
    /// `contentId-<page id>` for a Confluence one), or `None` when the media
    /// ID could not be read.
    pub collection: Option<String>,
    /// The JFM image that embeds it, e.g.
    /// `![shot.png](){type=file id=… collection=}`.
    pub jfm: Option<String>,
}

impl<T> EmbeddableAttachment<T> {
    /// `attachment`, with the outcome of its media lookup. A failed lookup
    /// is reported as a warning ([`warnings::report`]).
    fn new(attachment: T, id: &str, filename: &str, media: Result<MediaRef>) -> Self {
        match media {
            Ok(media) => Self {
                jfm: Some(jfm_media_snippet(filename, &media)),
                media_id: Some(media.media_id),
                collection: Some(media.collection),
                attachment,
            },
            Err(err) => {
                warnings::report(format!(
                    "Could not read the media ID of attachment {id} ({filename}): {err:#}. The \
                     upload succeeded; embed it with `![alt]({ATTACHMENT_SCHEME}{id})`."
                ));
                Self {
                    attachment,
                    media_id: None,
                    collection: None,
                    jfm: None,
                }
            }
        }
    }
}

/// Reads the media reference of each uploaded Jira attachment.
///
/// A failed lookup does not fail the upload: that attachment gets no
/// `media_id`, and a warning names the `attachment:` form to embed it with.
pub async fn describe_uploaded(
    client: &AtlassianClient,
    attachments: Vec<JiraAttachment>,
) -> Vec<EmbeddableAttachment<JiraAttachment>> {
    let mut described = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        let media = client.get_attachment_media_ref(&attachment.id).await;
        let id = attachment.id.clone();
        let filename = attachment.filename.clone();
        described.push(EmbeddableAttachment::new(attachment, &id, &filename, media));
    }
    described
}

/// The JFM image that embeds Confluence attachment `attachment` of page
/// `page_id`, e.g. `![shot.png](){type=file id=<fileId> collection=contentId-<page_id>}`.
///
/// `None` when Confluence gave no `fileId` (as Server and Data Center do not).
#[must_use]
pub fn confluence_jfm(attachment: &ConfluenceAttachment, page_id: &str) -> Option<String> {
    let page_id = attachment.page_id.as_deref().unwrap_or(page_id);
    let embed = confluence_embed_attachment(attachment.clone(), page_id);
    embed
        .media
        .filter(|media| !media.media_id.is_empty())
        .map(|media| jfm_media_snippet(&embed.filename, &media))
}

// ── Rewriting a JFM body ────────────────────────────────────────────

/// Asked before local images are uploaded, with the container they go to
/// (`PROJ-1`, `page 12345`) and the files; `false` stops the call before
/// anything is uploaded or written.
pub type ApproveUploads<'a> = &'a (dyn Fn(&str, &[PathBuf]) -> Result<bool> + Sync);

/// Options for [`embed_images`].
#[derive(Clone, Copy, Default)]
pub struct EmbedOptions<'a> {
    /// Upload the images a local path names, and embed them. Off by default:
    /// an upload writes to the issue or page.
    pub upload_images: bool,
    /// The directory a relative image path resolves against: that of the
    /// body file. A local image must stay inside it; `None`
    /// (an inline body or stdin) accepts no local image.
    pub base_dir: Option<&'a Path>,
    /// Resolve the references without uploading anything: local images stay
    /// as they are, and a warning lists them.
    pub dry_run: bool,
    /// Asked before the first upload, when set: a command that confirms its
    /// write asks here too, because the upload happens before that question.
    pub approve_uploads: Option<ApproveUploads<'a>>,
}

impl std::fmt::Debug for EmbedOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbedOptions")
            .field("upload_images", &self.upload_images)
            .field("base_dir", &self.base_dir)
            .field("dry_run", &self.dry_run)
            .field("approve_uploads", &self.approve_uploads.is_some())
            .finish()
    }
}

/// The result of [`embed_images`].
#[derive(Debug, Clone, Default)]
pub struct EmbedOutcome {
    /// The body, every resolvable image rewritten to the media form.
    pub markdown: String,
    /// What the caller should be told: an ambiguous filename, a skipped
    /// upload.
    pub warnings: Vec<String>,
    /// The attachments uploaded for local images.
    pub uploaded: Vec<EmbedAttachment>,
    /// The files a preflight pass ([`embed_body`]) left to be uploaded.
    pending: Vec<PathBuf>,
}

/// Rewrites the `attachment:` references (and, with
/// [`EmbedOptions::upload_images`], the local image paths) of a JFM body into
/// embedded media, using the attachments of `store`.
///
/// Every `attachment:` reference and local path is checked before anything is
/// uploaded, so a bad one fails the call without writing. A local image whose
/// filename and size match an attachment reuses it instead of uploading it
/// again, and a file named twice is uploaded once. The body comes back
/// unchanged, without any request, when there is nothing to embed.
///
/// # Errors
///
/// For an `attachment:` reference that matches nothing, a local image that
/// cannot be read, or a failed listing, upload or media lookup.
pub async fn embed_images<S: AttachmentStore>(
    store: &S,
    markdown: &str,
    options: EmbedOptions<'_>,
) -> Result<EmbedOutcome> {
    let root = resolve_base_dir(options.base_dir);
    let left = LeftAsIs::default();
    embed_images_as(store, markdown, options, root.as_deref(), false, &left).await
}

/// What [`embed_body_over`] leaves as it is.
#[derive(Debug, Clone, Default)]
pub struct LeftAsIs {
    /// The `attachment:` references the content written over holds: one of
    /// these that matches no attachment is left, with a warning, as often as
    /// the content holds it.
    pub held: AttachmentRefs,
    /// The parts of the body, as byte ranges, that will not be written:
    /// nothing is embedded in them, or uploaded for them.
    pub unwritten: Vec<Range<usize>>,
}

/// The directory the local images of a body must stay inside, resolved once
/// for a whole call, before any request: resolved again for each image, one
/// since replaced by a link would be followed out. `None` when there is none,
/// or it cannot be resolved, and no local image is accepted then.
fn resolve_base_dir(base_dir: Option<&Path>) -> Option<PathBuf> {
    base_dir.and_then(|dir| std::fs::canonicalize(dir).ok())
}

/// [`embed_images`], or with `preflight` the same checks and rewriting without
/// an upload: each file that would be uploaded is embedded as a stand-in, so
/// the body has the shape it will be written in, and is listed in `pending`.
///
/// What `left` names is left as it is ([`LeftAsIs`]).
async fn embed_images_as<S: AttachmentStore>(
    store: &S,
    markdown: &str,
    options: EmbedOptions<'_>,
    root: Option<&Path>,
    preflight: bool,
    left: &LeftAsIs,
) -> Result<EmbedOutcome> {
    let mut images = find_image_refs(markdown);
    images.retain(|image| !is_unwritten(image, &left.unwritten));
    if !images
        .iter()
        .any(|image| is_embeddable(image, options.upload_images))
    {
        return Ok(EmbedOutcome {
            markdown: markdown.to_string(),
            ..EmbedOutcome::default()
        });
    }

    let container = store.container();
    let attachments = store.list().await?;
    let mut warnings = Vec::new();

    // The `attachment:` references first, so a bad one fails before any upload.
    let mut resolved: HashMap<usize, EmbedAttachment> = HashMap::new();
    let mut kept: HashMap<&str, usize> = HashMap::new();
    for (index, image) in images.iter().enumerate() {
        if let ImageTarget::Attachment(spec) = classify_target(&image.target) {
            match resolve_attachment(&attachments, &container, spec) {
                Ok((attachment, warning)) => {
                    resolved.insert(index, attachment.clone());
                    warnings.extend(warning);
                    if let Some(title) = image.title.as_deref().filter(|title| !title.is_empty()) {
                        warnings.push(format!(
                            "An image has no title in ADF, so {title:?} is dropped from the \
                             image {}",
                            image.target
                        ));
                    }
                }
                Err(err) => {
                    let url = image.target.trim();
                    let count = kept.entry(url).or_default();
                    *count += 1;
                    if *count > left.held.count(url) {
                        return Err(err);
                    }
                    if *count == 1 {
                        warnings.push(format!(
                            "`{url}` matches no attachment of {container}; it is left as the \
                             content holds it, a broken image"
                        ));
                    }
                }
            }
        }
    }

    let mut uploaded: Vec<EmbedAttachment> = Vec::new();
    let mut pending: Vec<PathBuf> = Vec::new();
    let mut media_refs: HashMap<String, MediaRef> = HashMap::new();
    if options.upload_images {
        let local = upload_local_images(
            store,
            &images,
            &attachments,
            options,
            root,
            preflight.then_some(&mut pending),
            &mut warnings,
        )
        .await?;
        for (index, attachment) in local {
            let is_new = !attachments.iter().any(|a| a.id == attachment.id)
                && !uploaded.iter().any(|a| a.id == attachment.id);
            if is_new && !preflight {
                uploaded.push(attachment.clone());
            }
            // A stand-in has no attachment to read the reference from.
            if let Some(media) = attachment.media.as_ref().filter(|_| preflight) {
                media_refs.insert(attachment.id.clone(), media.clone());
            }
            resolved.insert(index, attachment);
        }
    }

    let mut rewritten = String::with_capacity(markdown.len());
    let mut copied_to = 0;
    for (index, image) in images.iter().enumerate() {
        let Some(attachment) = resolved.get(&index) else {
            continue;
        };
        let media = if let Some(media) = media_refs.get(&attachment.id) {
            media.clone()
        } else {
            let media = store.media_ref(attachment).await.with_context(|| {
                format!(
                    "Failed to read the media ID of attachment {} for the image `{}`",
                    attachment.id, image.target
                )
            })?;
            media_refs.insert(attachment.id.clone(), media.clone());
            media
        };
        rewritten.push_str(&markdown[copied_to..image.start]);
        rewritten.push_str(&format!("![{}]()", image.alt));
        rewritten.push_str(&media_attr_block(&media, image.attrs.as_ref()));
        copied_to = image.end;
    }
    rewritten.push_str(&markdown[copied_to..]);

    Ok(EmbedOutcome {
        markdown: rewritten,
        warnings,
        uploaded,
        pending,
    })
}

/// A body [`embed_body`] has embedded the images of.
#[derive(Debug, Clone, Default)]
pub struct EmbeddedBody {
    /// The body to write.
    pub markdown: String,
    /// How many files were uploaded for it.
    pub uploaded: usize,
}

/// Embeds the images of a JFM body for a write tool or command, reporting any
/// warning through [`warnings::report`] and what it uploaded as a note
/// ([`warnings::note`]).
///
/// `body_path` is the file the body was read from, against whose directory a
/// relative image path resolves; `None` or `-` for an inline body or stdin,
/// which can embed no local image. `approve_uploads`, when set, is asked
/// before anything is uploaded ([`EmbedOptions::approve_uploads`]). The body
/// comes back unchanged, without any request, when there is nothing to embed.
///
/// Before anything is uploaded, and before `approve_uploads` is asked, `check`
/// is given the body as it will be written, with a stand-in for each image
/// still to be uploaded: it makes every check of the write that needs no
/// upload, and its error stops the call with nothing uploaded. It is not
/// called when there is nothing to upload, or in a dry run.
///
/// # Errors
///
/// As [`embed_images`], or the error of `check`.
pub async fn embed_body<S, F, Fut>(
    store: &S,
    body: String,
    body_path: Option<&Path>,
    upload_images: bool,
    dry_run: bool,
    approve_uploads: Option<ApproveUploads<'_>>,
    check: F,
) -> Result<EmbeddedBody>
where
    S: AttachmentStore,
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let left = LeftAsIs::default();
    embed_body_over(
        store,
        body,
        body_path,
        upload_images,
        dry_run,
        approve_uploads,
        &left,
        check,
    )
    .await
}

/// [`embed_body`], leaving what `left` names as it is.
///
/// As an edit of content does: one of the `attachment:` references it holds
/// that matches no attachment does not fail the call, and nothing is embedded
/// in the parts of the body that will not be written.
///
/// # Errors
///
/// As [`embed_body`].
#[allow(clippy::too_many_arguments)]
pub async fn embed_body_over<S, F, Fut>(
    store: &S,
    body: String,
    body_path: Option<&Path>,
    upload_images: bool,
    dry_run: bool,
    approve_uploads: Option<ApproveUploads<'_>>,
    left: &LeftAsIs,
    check: F,
) -> Result<EmbeddedBody>
where
    S: AttachmentStore,
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    if !has_embeddable_images_outside(&body, upload_images, &left.unwritten) {
        return Ok(EmbeddedBody {
            markdown: body,
            uploaded: 0,
        });
    }
    let base_dir = body_base_dir(body_path);
    let root = resolve_base_dir(base_dir.as_deref());
    let root = root.as_deref();
    let options = EmbedOptions {
        upload_images,
        base_dir: base_dir.as_deref(),
        dry_run,
        approve_uploads,
    };
    let mut outcome = None;
    if upload_images && !dry_run {
        let preflight = embed_images_as(store, &body, options, root, true, left).await?;
        if preflight.pending.is_empty() {
            // Nothing to upload, so this is the body to write.
            outcome = Some(preflight);
        } else {
            check(preflight.markdown).await?;
        }
    }
    let outcome = match outcome {
        Some(outcome) => outcome,
        None => embed_images_as(store, &body, options, root, false, left).await?,
    };
    for warning in outcome.warnings {
        warnings::report(warning);
    }
    Ok(EmbeddedBody {
        markdown: outcome.markdown,
        uploaded: outcome.uploaded.len(),
    })
}

/// A local image file the body names.
struct LocalImage {
    path: PathBuf,
    filename: String,
    size: u64,
}

/// Uploads (or reuses) the local images of `images`, returning the attachment
/// each image, by index, resolves to. A dry run uploads nothing and lists the
/// images it would upload in a warning. A preflight pass, which gives
/// `preflight` to list the files in, uploads nothing either, and resolves each
/// of their images to a stand-in.
async fn upload_local_images<S: AttachmentStore>(
    store: &S,
    images: &[ImageRef<'_>],
    attachments: &[EmbedAttachment],
    options: EmbedOptions<'_>,
    root: Option<&Path>,
    preflight: Option<&mut Vec<PathBuf>>,
    warnings: &mut Vec<String>,
) -> Result<Vec<(usize, EmbedAttachment)>> {
    let container = &store.container();
    let mut resolved = Vec::new();
    let mut by_path: HashMap<PathBuf, EmbedAttachment> = HashMap::new();
    let mut pending: Vec<(usize, LocalImage)> = Vec::new();
    // What to upload, by its path. A pass that uploads reads each file as soon
    // as it is checked, before anyone is asked about it, and sends what it
    // read: the file system is not looked at again.
    let sending = preflight.is_none() && !options.dry_run;
    let mut contents: HashMap<PathBuf, CheckedFile> = HashMap::new();

    for (index, image) in images.iter().enumerate() {
        let ImageTarget::LocalPath(raw) = classify_target(&image.target) else {
            continue;
        };
        let mut local = local_image(raw, options.base_dir, root)?;
        if let Some(existing) = by_path.get(&local.path) {
            resolved.push((index, existing.clone()));
            continue;
        }
        if contents.contains_key(&local.path) {
            pending.push((index, local));
            continue;
        }
        let read = sending.then(|| read_image_file(&local.path));
        // The size of what was read, so that reuse is decided by the same
        // bytes. A file that cannot be read can still be reused, as nothing of
        // it is sent.
        if let Some(Ok(file)) = &read {
            local.size = file.content().len() as u64;
        }
        let reusable = newest_attachment(
            attachments
                .iter()
                .filter(|a| a.filename == local.filename && a.size == Some(local.size)),
        );
        if let Some(existing) = reusable {
            by_path.insert(local.path.clone(), existing.clone());
            resolved.push((index, existing.clone()));
        } else {
            if let Some(read) = read {
                contents.insert(local.path.clone(), read?);
            }
            pending.push((index, local));
        }
    }

    // Each file once; a later reference to it reuses the first upload.
    let mut files: Vec<PathBuf> = Vec::new();
    let mut names: Vec<(&str, &str)> = Vec::new();
    for (index, local) in &pending {
        if !files.contains(&local.path) {
            files.push(local.path.clone());
            names.push((&images[*index].target, &local.filename));
        }
    }
    if files.is_empty() {
        return Ok(resolved);
    }
    // One file refused after others were uploaded would leave those behind.
    store.check_upload_names(&names, attachments)?;
    if let Some(listed) = preflight {
        for (index, local) in pending {
            let number = files.iter().position(|path| *path == local.path);
            let id = format!("pending-upload-{}", number.unwrap_or_default());
            let attachment = EmbedAttachment {
                media: Some(MediaRef {
                    media_id: id.clone(),
                    collection: store.collection(),
                }),
                id,
                filename: local.filename,
                size: Some(local.size),
            };
            resolved.push((index, attachment));
        }
        *listed = files;
        return Ok(resolved);
    }
    if options.dry_run {
        let names: Vec<String> = files.iter().map(|p| display_path(p)).collect();
        warnings.push(format!(
            "Dry run: would upload {} local image(s) to {container}: {}",
            names.len(),
            names.join(", ")
        ));
        return Ok(resolved);
    }

    if let Some(approve) = options.approve_uploads {
        if !approve(container, &files)? {
            bail!(
                "Declined uploading {} local image(s) to {container}: nothing was uploaded or \
                 written",
                files.len()
            );
        }
    }
    let checked = files
        .iter()
        .map(|path| {
            contents
                .remove(path)
                .ok_or_else(|| anyhow!("Image {} was not read", display_path(path)))
        })
        .collect::<Result<Vec<_>>>()?;
    let created = store.upload(&checked).await?;
    // Said at once: the files stay uploaded whatever fails from here on.
    if !created.is_empty() {
        warnings::note(format!(
            "Uploaded {} image(s) to {container}: {}",
            created.len(),
            names_and_ids(&created)
        ));
    }
    if created.len() != files.len() {
        bail!(
            "Got {} attachment(s) back for {} uploaded image(s) on {container}",
            created.len(),
            files.len()
        );
    }
    for (path, attachment) in files.into_iter().zip(created) {
        by_path.insert(path, attachment);
    }
    for (index, local) in pending {
        let attachment = by_path
            .get(&local.path)
            .ok_or_else(|| anyhow!("Uploaded image {} is missing", display_path(&local.path)))?;
        resolved.push((index, attachment.clone()));
    }
    Ok(resolved)
}

/// Resolves a local image path against `base_dir` and reads its metadata
/// ([`resolve_image_file`], with `base_dir` as the directory to stay inside).
/// The file must also be inside `root`, `base_dir` as [`resolve_base_dir`]
/// found it when the call began.
fn local_image(raw: &str, base_dir: Option<&Path>, root: Option<&Path>) -> Result<LocalImage> {
    const BODY_DIR: &str = "the body file's directory";
    let Some(base) = base_dir else {
        // Nothing to look up: this only refuses a rooted path, encoded or not.
        check_relative_image_path(&image_path_meant(raw, |_| false), BODY_DIR, BODY_DIR)?;
        bail!(
            "Cannot resolve the relative image path `{raw}`: give the body as a file \
             (`body_path`/`content_path`, or a file argument) so it resolves against the \
             file's directory"
        );
    };
    let file = resolve_image_file(
        raw,
        &ImageDir {
            base,
            root: base,
            base_name: BODY_DIR,
            root_name: BODY_DIR,
        },
    )?;
    if !root.is_some_and(|root| file.path.starts_with(root)) {
        bail!("Refusing the local image `{raw}`: {BODY_DIR} was replaced while the command ran");
    }
    let filename = file
        .path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| anyhow!("Image path {} has no filename", file.written.display()))?;
    Ok(LocalImage {
        path: file.path,
        filename,
        size: file.size,
    })
}

/// Where the local images a document names may come from, and what messages
/// call those directories.
pub(crate) struct ImageDir<'a> {
    /// The directory a relative path resolves against: the document's own.
    pub base: &'a Path,
    /// The directory the resolved file must stay inside.
    pub root: &'a Path,
    /// What messages call `base`.
    pub base_name: &'static str,
    /// What messages call `root`.
    pub root_name: &'static str,
}

/// A file [`resolve_image_file`] allows to be uploaded.
pub(crate) struct ImageFile {
    /// The path as joined to the base directory.
    pub written: PathBuf,
    /// The path resolved, to open and upload.
    pub path: PathBuf,
    /// The size in bytes.
    pub size: u64,
}

/// Whether `path` starts at a root or, on Windows, at a drive or share.
/// Joining it to a directory replaces the directory, and looking a share up
/// reaches another machine.
pub(crate) fn is_rooted(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
}

fn check_relative_image_path(raw: &str, base_name: &str, root_name: &str) -> Result<()> {
    if is_rooted(Path::new(raw)) {
        bail!(
            "Refusing the absolute image path `{raw}`: a local image must be given relative \
             to {base_name}, and stay inside {root_name}"
        );
    }
    Ok(())
}

/// Decodes the `%XX` escapes of `input`. `None` when it holds no `%`, has one
/// followed by two characters that are not both hex digits, or does not decode
/// to UTF-8.
pub(crate) fn percent_decode(input: &str) -> Option<String> {
    if !input.contains('%') {
        return None;
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The path an image target means.
///
/// It is `written`, percent-decoded as [`decoded_path_meant`] says, when that
/// is rooted (for the caller to refuse) or names an image. Otherwise a `?` or
/// `#` may start a query or fragment: of the parts of `written` before one, the
/// longest that names an image, each read the same way, so that a file whose
/// name holds `#` or `?` can have a query after it. When none names one, it is
/// the shortest with an image extension, for the caller to say is missing, or
/// else all of `written`.
///
/// A path with a `..` after its first `?` or `#` ([`climbs_after_mark`]) is not
/// taken for naming an image: Windows removes `..` before looking a path up, so
/// that `shot.png#/../other.png` would name `other.png` there.
///
/// A path "names an image" when it has an image extension and something is at
/// it. `names_a_file` says whether something is. It is never given a rooted
/// path, since on Windows looking a share up reaches another machine, nor a
/// name without an image extension.
fn image_path_meant(written: &str, mut names_a_file: impl FnMut(&str) -> bool) -> Cow<'_, str> {
    let rooted = |path: &str| is_rooted(Path::new(path));
    let whole = decoded_path_meant(written, &mut names_a_file);
    if rooted(&whole) || (!climbs_after_mark(&whole) && names_an_image(&whole, &mut names_a_file)) {
        return whole;
    }
    let mut shortest = None;
    for part in before_query_or_fragment(written) {
        let path = decoded_path_meant(part, &mut names_a_file);
        if rooted(&path) || (!climbs_after_mark(&path) && names_an_image(&path, &mut names_a_file))
        {
            return path;
        }
        if has_image_extension(Path::new(&*path)) {
            shortest = Some(path);
        }
    }
    shortest.unwrap_or(whole)
}

/// The path `written` means with no query or fragment in it. Editors often
/// write a space as `%20`.
///
/// It is `written` when that names an image ([`names_an_image`]). Otherwise it
/// is what `written` percent-decodes to, once, when that is rooted or names an
/// image. Otherwise it is `written`.
fn decoded_path_meant<'a>(
    written: &'a str,
    names_a_file: &mut impl FnMut(&str) -> bool,
) -> Cow<'a, str> {
    let Some(decoded) = percent_decode(written) else {
        return Cow::Borrowed(written);
    };
    if !names_an_image(written, names_a_file)
        && (is_rooted(Path::new(&decoded)) || names_an_image(&decoded, names_a_file))
    {
        Cow::Owned(decoded)
    } else {
        Cow::Borrowed(written)
    }
}

/// Whether `path` is not rooted, has an image extension and names something.
fn names_an_image(path: &str, names_a_file: &mut impl FnMut(&str) -> bool) -> bool {
    !is_rooted(Path::new(path)) && has_image_extension(Path::new(path)) && names_a_file(path)
}

/// Whether what follows the first `?` or `#` of `path` has a `..` component.
/// `\` separates on every platform here, so that all read a document alike.
fn climbs_after_mark(path: &str) -> bool {
    path.split_once(['?', '#'])
        .is_some_and(|(_, after)| after.split(['/', '\\']).any(|part| part == ".."))
}

/// `target` cut before each `?` or `#` in it, the longest first.
fn before_query_or_fragment(target: &str) -> impl Iterator<Item = &str> {
    target
        .rmatch_indices(['?', '#'])
        .map(|(end, _)| &target[..end])
        .filter(|part| part.len() <= MAX_IMAGE_PATH_BYTES)
}

/// Whether `target`, or a part of it before a `?` or `#`, ends like an image.
fn may_name_an_image(target: &str) -> bool {
    std::iter::once(target)
        .chain(before_query_or_fragment(target))
        .any(|path| has_image_extension(Path::new(path)))
}

/// The file the image path `written` names, if it may be uploaded.
///
/// A percent-encoded path, and one with a query or fragment, is first read as
/// [`image_path_meant`] says, and every rule below applies to the path so read.
///
/// The path comes from a document, which may be text someone else wrote (an
/// issue read back, a pasted template, a downloaded page), so only an image
/// inside `dir` is uploaded: a relative path with an image extension
/// ([`IMAGE_EXTENSIONS`]), naming a regular file (not a symbolic link) that,
/// resolved, stays inside `dir.root`, of at most [`MAX_LOCAL_IMAGE_BYTES`].
/// The path and its extension are checked before the file system is looked at.
/// The extension is a check of the name, not of the content.
///
/// Every command that uploads a file because a document names it must take the
/// path, as the document has it, through here, and send what
/// [`read_image_file`] reads from [`ImageFile::path`]: the path may lead
/// elsewhere by the time the upload is made.
///
/// # Errors
///
/// For a path that breaks one of the rules, or names no readable file.
pub(crate) fn resolve_image_file(written: &str, dir: &ImageDir<'_>) -> Result<ImageFile> {
    let raw = &*image_path_meant(written, |path| {
        std::fs::symlink_metadata(dir.base.join(path)).is_ok()
    });
    let raw_path = Path::new(raw);
    check_relative_image_path(raw, dir.base_name, dir.root_name)?;
    let not_an_image = || {
        anyhow!(
            "Refusing to upload `{raw}`: a local image must have one of the extensions {}",
            IMAGE_EXTENSIONS.join(", ")
        )
    };
    if !has_image_extension(raw_path) {
        return Err(not_an_image());
    }
    let path = dir.base.join(raw_path);
    let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
        let missing = error.kind() == std::io::ErrorKind::NotFound;
        let message = format!("Failed to read image file {}", path.display());
        if missing {
            anyhow!("{message}: it does not exist")
        } else {
            anyhow::Error::new(error).context(message)
        }
    })?;
    if metadata.file_type().is_symlink() {
        bail!(
            "Refusing the symbolic link {} as a local image",
            path.display()
        );
    }
    if !metadata.is_file() {
        bail!("Image path {} is not a regular file", path.display());
    }
    let root = std::fs::canonicalize(dir.root)
        .with_context(|| format!("Failed to resolve directory {}", display_path(dir.root)))?;
    let canonical = std::fs::canonicalize(&path)
        .with_context(|| format!("Failed to resolve image file {}", path.display()))?;
    if !canonical.starts_with(&root) {
        bail!(
            "Refusing the local image `{raw}`: it resolves outside {} {}",
            dir.root_name,
            display_path(&root)
        );
    }
    // A Windows short name such as `KEYS~1.PNG` can end differently from the
    // name of the file it opens.
    if !has_image_extension(&canonical) {
        return Err(not_an_image());
    }
    if metadata.len() > MAX_LOCAL_IMAGE_BYTES {
        bail!(
            "Refusing to upload {}: {} bytes is more than the {} MiB a local image may have",
            path.display(),
            metadata.len(),
            MAX_LOCAL_IMAGE_BYTES / (1024 * 1024)
        );
    }
    Ok(ImageFile {
        written: path,
        path: canonical,
        size: metadata.len(),
    })
}

/// Reads the image at `path`, an [`ImageFile::path`], from the file that was
/// checked and no other ([`read_resolved`]).
///
/// # Errors
///
/// When it cannot be read, no longer is where it was checked, or has grown past
/// [`MAX_LOCAL_IMAGE_BYTES`].
pub(crate) fn read_image_file(path: &Path) -> Result<CheckedFile> {
    let content = read_resolved(path, MAX_LOCAL_IMAGE_BYTES)
        .with_context(|| format!("Failed to read image file {}", display_path(path)))?
        .ok_or_else(|| {
            anyhow!(
                "Refusing to upload {}: it is more than the {} MiB a local image may have",
                display_path(path),
                MAX_LOCAL_IMAGE_BYTES / (1024 * 1024)
            )
        })?;
    Ok(CheckedFile::new(path.to_path_buf(), content))
}

/// Whether `path` ends in one of [`IMAGE_EXTENSIONS`], case ignored.
fn has_image_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            IMAGE_EXTENSIONS
                .iter()
                .any(|image| ext.eq_ignore_ascii_case(image))
        })
}

/// The directory relative image paths of a body file resolve against: the
/// file's own. `None` for stdin (`-`) or an inline body.
#[must_use]
pub fn body_base_dir(body_path: Option<&Path>) -> Option<PathBuf> {
    let path = body_path.filter(|p| !p.as_os_str().is_empty() && *p != Path::new("-"))?;
    let parent = path.parent()?;
    Some(if parent.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        parent.to_path_buf()
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::atlassian::convert::{adf_to_markdown, markdown_to_adf};

    const MEDIA_ID: &str = "3f1c9a2e-5b7d-4e8f-9a0b-1c2d3e4f5a6b";

    fn attachment(id: &str, filename: &str, size: u64) -> JiraAttachment {
        JiraAttachment {
            id: id.to_string(),
            filename: filename.to_string(),
            mime_type: "image/png".to_string(),
            size,
            content_url: format!("https://org.atlassian.net/attachment/content/{id}"),
        }
    }

    fn embed(id: &str, filename: &str) -> EmbedAttachment {
        EmbedAttachment {
            id: id.to_string(),
            filename: filename.to_string(),
            size: Some(1),
            media: None,
        }
    }

    fn media_location(media_id: &str) -> String {
        format!(
            "https://api.media.atlassian.com/file/{media_id}/binary?token=SECRET-TOKEN&client=abc&collection=&max-age=2592000"
        )
    }

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap()
    }

    fn with_upload(dir: &Path, dry_run: bool) -> EmbedOptions<'_> {
        EmbedOptions {
            upload_images: true,
            base_dir: Some(dir),
            dry_run,
            approve_uploads: None,
        }
    }

    async fn mount_attachments(server: &MockServer, attachments: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"fields": {"attachment": attachments}})),
            )
            .mount(server)
            .await;
    }

    async fn mount_media_redirect(server: &MockServer, attachment_id: &str, media_id: &str) {
        Mock::given(method("GET"))
            .and(path(format!(
                "/rest/api/3/attachment/content/{attachment_id}"
            )))
            .respond_with(
                ResponseTemplate::new(303).insert_header("Location", media_location(media_id)),
            )
            .mount(server)
            .await;
    }

    async fn refuse_uploads(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/attachments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(0)
            .mount(server)
            .await;
    }

    async fn mount_upload_of_x(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/attachments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "300", "filename": "x.png", "mimeType": "image/png", "size": 3, "content": "https://x/300"}
            ])))
            .expect(1)
            .mount(server)
            .await;
    }

    // ── parse_media_location ────────────────────────────────────────

    #[test]
    fn parse_media_location_with_empty_collection() {
        let media = parse_media_location(&media_location(MEDIA_ID)).unwrap();
        assert_eq!(media.media_id, MEDIA_ID);
        assert_eq!(media.collection, "");
    }

    #[test]
    fn parse_media_location_with_collection() {
        let media = parse_media_location(&format!(
            "https://api.media.atlassian.com/file/{MEDIA_ID}/binary?collection=contentId-123&token=x"
        ))
        .unwrap();
        assert_eq!(media.media_id, MEDIA_ID);
        assert_eq!(media.collection, "contentId-123");
    }

    #[test]
    fn parse_media_location_without_collection() {
        let media = parse_media_location(&format!(
            "https://api.media.atlassian.com/file/{MEDIA_ID}/binary?token=x"
        ))
        .unwrap();
        assert_eq!(media.collection, "");
    }

    #[test]
    fn parse_media_location_rejects_relative_url() {
        let err = parse_media_location(&format!("/file/{MEDIA_ID}/binary")).unwrap_err();
        assert!(err.to_string().contains("not an absolute URL"));
    }

    #[test]
    fn parse_media_location_rejects_missing_file_segment() {
        let err = parse_media_location("https://api.media.atlassian.com/upload?token=SECRET-TOKEN")
            .unwrap_err();
        assert!(err.to_string().contains("/file/<media-id>/"));
    }

    #[test]
    fn parse_media_location_rejects_non_uuid_media_id() {
        let err = parse_media_location(
            "https://api.media.atlassian.com/file/not a uuid!/binary?token=SECRET-TOKEN",
        )
        .unwrap_err();
        assert!(err.to_string().contains("/file/<media-id>/"));
    }

    #[test]
    fn parse_media_location_errors_never_echo_the_token() {
        for bad in [
            "https://api.media.atlassian.com/nope?token=SECRET-TOKEN",
            "not a url token=SECRET-TOKEN",
        ] {
            let err = parse_media_location(bad).unwrap_err();
            assert!(!format!("{err:#}").contains("SECRET-TOKEN"));
        }
    }

    // ── snippets ────────────────────────────────────────────────────

    #[test]
    fn jfm_media_snippet_writes_an_empty_collection() {
        let media = MediaRef {
            media_id: MEDIA_ID.to_string(),
            collection: String::new(),
        };
        assert_eq!(
            jfm_media_snippet("dcs33220_01.png", &media),
            format!("![dcs33220_01.png](){{type=file id={MEDIA_ID} collection=}}")
        );
    }

    #[test]
    fn jfm_media_snippet_strips_brackets_from_alt() {
        let media = MediaRef {
            media_id: MEDIA_ID.to_string(),
            collection: "c".to_string(),
        };
        assert!(jfm_media_snippet("a[1].png", &media).starts_with("![a1.png]()"));
    }

    #[test]
    fn media_attr_block_keeps_other_attributes_in_order() {
        let media = MediaRef {
            media_id: "m".to_string(),
            collection: "c".to_string(),
        };
        let (_, attrs) = parse_attrs("{layout=wide id=old width=300 border-color=red}", 0).unwrap();
        assert_eq!(
            media_attr_block(&media, Some(&attrs)),
            "{type=file id=m collection=c layout=wide width=300 border-color=red}"
        );
    }

    // ── classify_target / find_image_refs ───────────────────────────

    #[test]
    fn classify_target_variants() {
        assert_eq!(
            classify_target("attachment:246725"),
            ImageTarget::Attachment("246725")
        );
        assert_eq!(
            classify_target("attachment: shot.png "),
            ImageTarget::Attachment("shot.png")
        );
        assert_eq!(
            classify_target("img/x.png"),
            ImageTarget::LocalPath("img/x.png")
        );
        assert_eq!(
            classify_target("C:\\shots\\x.png"),
            ImageTarget::LocalPath("C:\\shots\\x.png")
        );
        assert_eq!(classify_target("https://e.com/x.png"), ImageTarget::Other);
        assert_eq!(classify_target("//e.com/x.png"), ImageTarget::Other);
        assert_eq!(
            classify_target("data:image/png;base64,AA"),
            ImageTarget::Other
        );
        assert_eq!(classify_target("#anchor"), ImageTarget::Other);
        assert_eq!(
            classify_target("#1.png?v=1"),
            ImageTarget::LocalPath("#1.png?v=1")
        );
        assert_eq!(classify_target(""), ImageTarget::Other);
    }

    #[test]
    fn find_image_refs_reads_alt_target_and_attrs() {
        let md = "Intro\n\n![Shot](attachment:a.png){width=400 layout=wide}\n";
        let refs = find_image_refs(md);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].alt, "Shot");
        assert_eq!(refs[0].target, "attachment:a.png");
        assert_eq!(refs[0].attrs.as_ref().unwrap().get("width"), Some("400"));
        assert_eq!(
            &md[refs[0].start..refs[0].end],
            "![Shot](attachment:a.png){width=400 layout=wide}"
        );
    }

    #[test]
    fn find_image_refs_skips_code() {
        let md = "```\n![a](attachment:in-fence.png)\n```\n\
                  `![b](attachment:in-span.png)` and ![c](attachment:real.png)\n\
                  ~~~~md\n![d](attachment:tilde.png)\n~~~~\n";
        let targets: Vec<_> = find_image_refs(md).into_iter().map(|r| r.target).collect();
        assert_eq!(targets, vec!["attachment:real.png"]);
    }

    #[test]
    fn find_image_refs_reads_crlf_bodies() {
        let md = "```\r\n![a](attachment:in-fence.png)\r\n```\r\n![c](attachment:real.png)\r\n";
        let refs = find_image_refs(md);
        assert_eq!(refs.len(), 1);
        assert_eq!(&md[refs[0].start..refs[0].end], "![c](attachment:real.png)");
    }

    #[test]
    fn find_image_refs_handles_angle_brackets_nested_parens_and_several_per_line() {
        let md = "![a](<my shot.png>) ![b](img/x (1).png) ![c]()\n";
        let targets: Vec<_> = find_image_refs(md).into_iter().map(|r| r.target).collect();
        assert_eq!(targets, vec!["my shot.png", "img/x (1).png", ""]);
    }

    #[test]
    fn has_embeddable_images_respects_upload_flag() {
        assert!(has_embeddable_images("![a](attachment:1)", false));
        assert!(!has_embeddable_images("![a](img/x.png)", false));
        assert!(has_embeddable_images("![a](img/x.png)", true));
        assert!(!has_embeddable_images("![a](https://e.com/x.png)", true));
        assert!(!has_embeddable_images(
            "![a](){type=file id=x collection=}",
            true
        ));
    }

    // ── resolve_attachment ──────────────────────────────────────────

    #[test]
    fn resolve_attachment_by_id() {
        let list = vec![embed("246725", "a.png"), embed("2", "b.png")];
        let (found, warning) = resolve_attachment(&list, "PROJ-1", "246725").unwrap();
        assert_eq!(found.filename, "a.png");
        assert!(warning.is_none());
    }

    #[test]
    fn resolve_attachment_by_filename() {
        let list = vec![embed("1", "a.png"), embed("2", "b.png")];
        let (found, warning) = resolve_attachment(&list, "PROJ-1", "b.png").unwrap();
        assert_eq!(found.id, "2");
        assert!(warning.is_none());
    }

    #[test]
    fn resolve_attachment_ambiguous_filename_takes_newest_with_warning() {
        let list = vec![
            embed("9", "a.png"),
            embed("100", "a.png"),
            embed("12", "a.png"),
        ];
        let (found, warning) = resolve_attachment(&list, "PROJ-1", "a.png").unwrap();
        assert_eq!(found.id, "100");
        let warning = warning.unwrap();
        assert!(warning.contains("matches 3 attachments"));
        assert!(warning.contains("id 100"));
    }

    #[test]
    fn resolve_attachment_unknown_lists_available_files() {
        let list = vec![embed("1", "a.png"), embed("2", "b.png")];
        let err = resolve_attachment(&list, "PROJ-1", "c.png").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Unknown attachment `attachment:c.png`"));
        assert!(msg.contains("Nothing was sent"));
        assert!(msg.contains("a.png, b.png"));
    }

    #[test]
    fn resolve_attachment_unknown_on_issue_without_attachments() {
        let err = resolve_attachment(&[], "PROJ-1", "c.png").unwrap_err();
        assert!(err.to_string().contains("PROJ-1 has no attachments"));
    }

    #[test]
    fn resolve_attachment_rejects_empty_spec() {
        let err = resolve_attachment(&[embed("1", "a.png")], "PROJ-1", "").unwrap_err();
        assert!(err
            .to_string()
            .contains("needs an attachment ID or filename"));
    }

    #[test]
    fn newest_attachment_compares_digits_numerically() {
        let list = [embed("att99", "a.png"), embed("att100", "a.png")];
        assert_eq!(newest_attachment(list.iter()).unwrap().id, "att100");
    }

    // ── body_base_dir ───────────────────────────────────────────────

    #[test]
    fn body_base_dir_variants() {
        assert_eq!(body_base_dir(None), None);
        assert_eq!(body_base_dir(Some(Path::new("-"))), None);
        assert_eq!(
            body_base_dir(Some(Path::new("body.md"))),
            Some(PathBuf::from("."))
        );
        assert_eq!(
            body_base_dir(Some(Path::new("notes/body.md"))),
            Some(PathBuf::from("notes"))
        );
    }

    // ── round trip ──────────────────────────────────────────────────

    #[test]
    fn media_with_an_empty_collection_round_trips() {
        let jfm = format!("![shot.png](){{type=file id={MEDIA_ID} collection=}}\n");
        let adf = markdown_to_adf(&jfm).unwrap();
        let media = &adf.content[0].content.as_ref().unwrap()[0];
        assert_eq!(media.attrs.as_ref().unwrap()["collection"], "");
        assert_eq!(media.attrs.as_ref().unwrap()["id"], MEDIA_ID);

        let back = adf_to_markdown(&adf).unwrap();
        assert!(
            back.contains(&format!("id={MEDIA_ID} collection=")),
            "{back}"
        );
        assert_eq!(markdown_to_adf(&back).unwrap(), adf);
    }

    #[test]
    fn media_with_a_quoted_empty_collection_reads_the_same() {
        let bare = format!("![s](){{type=file id={MEDIA_ID} collection= width=300}}\n");
        let quoted = format!("![s](){{type=file id={MEDIA_ID} collection=\"\" width=300}}\n");
        let adf = markdown_to_adf(&quoted).unwrap();
        assert_eq!(adf, markdown_to_adf(&bare).unwrap());
        let media = &adf.content[0].content.as_ref().unwrap()[0];
        assert_eq!(media.attrs.as_ref().unwrap()["collection"], "");
        assert_eq!(media.attrs.as_ref().unwrap()["width"], 300);
    }

    // ── describe_uploaded ───────────────────────────────────────────

    #[tokio::test]
    async fn describe_uploaded_adds_media_fields() {
        let server = MockServer::start().await;
        mount_media_redirect(&server, "10001", MEDIA_ID).await;
        let (described, warnings) = warnings::collect(describe_uploaded(
            &client(&server),
            vec![attachment("10001", "shot.png", 4)],
        ))
        .await;
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(described[0].media_id.as_deref(), Some(MEDIA_ID));
        assert_eq!(described[0].collection.as_deref(), Some(""));
        assert_eq!(
            described[0].jfm.as_deref(),
            Some(format!("![shot.png](){{type=file id={MEDIA_ID} collection=}}").as_str())
        );
        let json = serde_json::to_value(&described[0]).unwrap();
        assert_eq!(json["filename"], "shot.png");
        assert_eq!(json["media_id"], MEDIA_ID);
    }

    #[tokio::test]
    async fn describe_uploaded_failed_lookup_warns_instead_of_failing() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/attachment/content/10001"))
            .respond_with(ResponseTemplate::new(404).set_body_string("gone"))
            .mount(&server)
            .await;
        let (described, warnings) = warnings::collect(describe_uploaded(
            &client(&server),
            vec![attachment("10001", "shot.png", 4)],
        ))
        .await;
        assert_eq!(described.len(), 1);
        assert!(described[0].media_id.is_none());
        assert!(described[0].jfm.is_none());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("attachment:10001"));
    }

    // ── embed_images (Jira) ─────────────────────────────────────────

    #[tokio::test]
    async fn embed_images_without_references_makes_no_request() {
        let server = MockServer::start().await;
        let client = client(&server);
        let md = "Plain ![x](https://e.com/x.png) text\n";
        let outcome = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            md,
            EmbedOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(outcome.markdown, md);
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn embed_images_resolves_attachment_by_filename_and_id() {
        let server = MockServer::start().await;
        mount_attachments(
            &server,
            serde_json::json!([
                {"id": "246725", "filename": "dcs33220_01.png", "mimeType": "image/png", "size": 10, "content": "https://x/1"},
                {"id": "246726", "filename": "other.png", "mimeType": "image/png", "size": 10, "content": "https://x/2"}
            ]),
        )
        .await;
        mount_media_redirect(&server, "246725", MEDIA_ID).await;
        let other_media = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        mount_media_redirect(&server, "246726", other_media).await;

        let md = "Before\n\n![Step 1](attachment:dcs33220_01.png)\n\n![b](attachment:246726){width=300}\n\n```\n![c](attachment:ignored.png)\n```\n";
        let client = client(&server);
        let outcome = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            md,
            EmbedOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            outcome.markdown,
            format!(
                "Before\n\n![Step 1](){{type=file id={MEDIA_ID} collection=}}\n\n\
                 ![b](){{type=file id={other_media} collection= width=300}}\n\n\
                 ```\n![c](attachment:ignored.png)\n```\n"
            )
        );
        assert!(outcome.warnings.is_empty());
        assert!(outcome.uploaded.is_empty());

        let adf = markdown_to_adf(&outcome.markdown).unwrap();
        let first = &adf.content[1].content.as_ref().unwrap()[0];
        assert_eq!(first.node_type, "media");
        assert_eq!(first.attrs.as_ref().unwrap()["id"], MEDIA_ID);
        assert_eq!(first.attrs.as_ref().unwrap()["collection"], "");
    }

    /// The image the conversion writes for media of the external `url`.
    fn written_image(url: &str) -> String {
        let adf = serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
                {"type": "media", "attrs": {"type": "external", "url": url}}
            ]}
        ]});
        let adf = serde_json::from_value(adf).unwrap();
        crate::atlassian::convert::adf_to_markdown(&adf).unwrap()
    }

    #[test]
    fn find_image_refs_gives_the_attachment_url_the_content_holds() {
        for url in [
            "attachment:screenshot (1).png",
            "attachment:a)b.png",
            "attachment:a(b.png",
            "attachment:say \"x\".png",
            "attachment:a \"x\"",
            "attachment:back\\slash.png",
        ] {
            let markdown = written_image(url);
            let images = find_image_refs(&markdown);
            assert_eq!(images.len(), 1, "{markdown}");
            assert_eq!(images[0].target, url, "{markdown}");
            assert_eq!(images[0].end, markdown.trim_end().len(), "{markdown}");
        }
    }

    #[test]
    fn read_image_reads_only_an_image() {
        for text in ["[a](b)", "![a]", "![a](b"] {
            assert!(read_image(text).is_none(), "{text}");
        }
    }

    /// An image among other text is embedded as inline media, the uploaded
    /// local one as well (rust-works/jiraiya#947).
    #[tokio::test]
    async fn embed_images_among_text_become_inline_media() {
        let server = MockServer::start().await;
        mount_attachments(
            &server,
            serde_json::json!([{"id": "100", "filename": "a.png", "mimeType": "image/png",
                                "size": 1, "content": "https://x/100"}]),
        )
        .await;
        mount_upload_of_x(&server).await;
        mount_media_redirect(&server, "100", MEDIA_ID).await;
        mount_media_redirect(&server, "300", MEDIA_ID).await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.png"), b"png").unwrap();
        let client = client(&server);

        let outcome = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            "a ![one](attachment:a.png){width=20} b\n\n- ![two](x.png) c\n",
            with_upload(dir.path(), false),
        )
        .await
        .unwrap();

        let doc = serde_json::to_value(markdown_to_adf(&outcome.markdown).unwrap()).unwrap();
        assert_eq!(
            doc["content"][0]["content"][1],
            serde_json::json!({"type": "mediaInline", "attrs": {
                "type": "image", "id": MEDIA_ID, "collection": "", "alt": "one", "width": 20
            }})
        );
        assert_eq!(
            doc["content"][1]["content"][0]["content"][0]["content"][0]["type"], "mediaInline",
            "{doc}"
        );

        // On a line of its own, what spaces set off is the image's too.
        let outcome = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            "![a [b](attachment:a.png) {width=20}\n",
            EmbedOptions::default(),
        )
        .await
        .unwrap();
        let doc = serde_json::to_value(markdown_to_adf(&outcome.markdown).unwrap()).unwrap();
        assert_eq!(doc["content"][0]["type"], "mediaSingle", "{doc}");
        assert_eq!(
            doc["content"][0]["content"][0]["attrs"]["width"], 20,
            "{doc}"
        );
    }

    #[test]
    fn find_image_refs_leaves_captions_and_stray_openers_alone() {
        for markdown in [
            "![a](){type=file id=1}\n:::caption\n![c](x.png) and ![d](attachment:d.png)\n:::\n",
            "> ![a](){type=file id=1}\n> :::caption\n> ![c](x.png)\n> :::\n",
            "- ![a](){type=file id=1}\n  :::caption\n  ![c](x.png)\n  :::\n",
            "> ![a](){type=file id=1}\n> :::caption\n>\n> ![c](x.png)\n> :::\n",
        ] {
            let targets: Vec<_> = find_image_refs(markdown)
                .into_iter()
                .map(|r| r.target)
                .collect();
            assert_eq!(targets, [""], "{markdown}");
        }
        let targets = |markdown: &str| -> Vec<String> {
            find_image_refs(markdown)
                .into_iter()
                .map(|r| r.target.into_owned())
                .collect()
        };
        assert!(targets("Wow![ see [docs](attachment:x) ok").is_empty());
        assert!(targets("![ see [docs](x.png) ok").is_empty());
        assert_eq!(
            targets("Note![1 then ![a](attachment:a.png)"),
            ["attachment:a.png"]
        );
        // On a line of its own, an unmatched `[` is still part of the alt text.
        assert_eq!(targets("- ![a [b](x.png){width=2}\n"), ["x.png"]);
        // One never closed ends with what it is in.
        assert_eq!(
            targets("> ![a](y.png)\n> :::caption\n> text\n\n![e](z.png)\n"),
            ["y.png", "z.png"]
        );
        // A list item ends at a line indented by less, and a quote at a blank
        // line too.
        for (markdown, expected) in [
            (
                "- ![a](){type=file id=1}\n  :::caption\n  c\n\n![e](x.png)\n\n\
                 | h |\n|---|\n| ![d](d.png) |\n",
                &["", "x.png", "d.png"][..],
            ),
            (
                "- ![a](){type=file id=1}\n  :::caption\n  c\n- ![e](x.png)\n",
                &["", "x.png"],
            ),
            (
                "- - ![a](){type=file id=1}\n    :::caption\n    c\n\n  ![e](x.png)\n",
                &["", "x.png"],
            ),
            (
                "> - ![a](){type=file id=1}\n>   :::caption\n>   c\n>\n> ![e](x.png)\n",
                &["", "x.png"],
            ),
            ("> :::caption\n> c\n\n> ![e](x.png)\n", &["x.png"]),
            // Neither a blank line in the item nor the optional space after a
            // `>` ends it.
            (
                "- ![a](){type=file id=1}\n  :::caption\n\n  ![c](x.png)\n  :::\n",
                &[""],
            ),
            (
                "> ![a](){type=file id=1}\n> :::caption\n>![c](x.png)\n> :::\n",
                &[""],
            ),
        ] {
            assert_eq!(targets(markdown), expected, "{markdown}");
        }
        // And the images after a caption are found again.
        assert_eq!(
            targets("![a](y.png)\n:::caption\n![c](x.png)\n:::\n![e](z.png)\n"),
            ["y.png", "z.png"]
        );
    }

    #[test]
    fn find_image_refs_reads_block_images_as_the_conversion_does() {
        // Issue rust-works/jiraiya#947. How many images the conversion reads as
        // a block of their own: external ones, and embedded ones.
        fn blocks(markdown: &str) -> (usize, usize) {
            fn count(node: &serde_json::Value, found: &mut (usize, usize)) {
                if node["type"] == "media" {
                    match node["attrs"]["type"].as_str() {
                        Some("external") => found.0 += 1,
                        _ => found.1 += 1,
                    }
                }
                for child in node["content"].as_array().into_iter().flatten() {
                    count(child, found);
                }
            }
            let adf = crate::atlassian::convert::markdown_to_adf(markdown).unwrap();
            let mut found = (0, 0);
            count(&serde_json::to_value(adf).unwrap(), &mut found);
            found
        }
        for shape in [
            "![a](x.png)",
            "![a](x.png) {width=2}",
            "![a](x.png){width=2} \\",
            "![a](x.png \"a ) b\") {width=2}",
            "![a](x.png\\))",
            "![a](<x y.png>)",
            "![see [x](y)](z.png)",
            "![see [x](y)](attachment:z.png)",
            "![a [b](x.png) {width=2}",
            "![a [b](attachment:x.png) {width=2}",
            "![a [b](x.png)  {width=2} \\",
            "![a ![c](d.png)](x.png)",
            "![a `](q)` b](x.png)",
            "[![see [x](y)](z.png)](https://example.com)",
            // Text follows, so none of these is a block.
            "![a](x.png) {width=2} more",
            "![a [b](x.png) {width=2} more",
            "![a](x.png) {not attrs",
        ] {
            for frame in ["{}\n", "- {}\n", "1. {}\n", "> {}\n", "- a\n\n  {}\n"] {
                let markdown = frame.replace("{}", shape);
                let (external, _) = blocks(&markdown);
                let refs = find_image_refs(&markdown);
                if external == 0 {
                    assert!(refs.len() <= 1, "{markdown}");
                    continue;
                }
                assert_eq!((external, refs.len()), (1, 1), "{markdown}");
                // What is embedded in its place is a block too.
                let mut embedded = markdown.clone();
                let image = &refs[0];
                let attrs = image.attrs.as_ref().map_or("", |_| " width=2");
                embedded.replace_range(
                    image.start..image.end,
                    &format!("![](){{type=file id=1{attrs}}}"),
                );
                assert_eq!(blocks(&embedded), (0, 1), "{embedded}");
            }
        }
        // Among text, what spaces set off is text.
        let refs = find_image_refs("see ![a](x.png) {width=2}\n");
        assert!(matches!(refs.as_slice(), [image] if image.attrs.is_none()));
    }

    #[tokio::test]
    async fn embed_images_resolves_a_filename_jfm_writes_with_escapes() {
        let server = MockServer::start().await;
        mount_attachments(
            &server,
            serde_json::json!([
                {"id": "1", "filename": "screenshot (1).png", "mimeType": "image/png", "size": 10, "content": "https://x/1"}
            ]),
        )
        .await;
        mount_media_redirect(&server, "1", MEDIA_ID).await;
        let client = client(&server);
        let store = JiraAttachmentStore::new(&client, "PROJ-1");
        let written = written_image("attachment:screenshot (1).png");
        assert!(written.contains(r"\("), "{written}");
        let titled = written.replace(".png", ".png \"A title\"");
        for (markdown, warned) in [(&written, false), (&titled, true)] {
            let outcome = embed_images(&store, markdown, EmbedOptions::default())
                .await
                .unwrap();
            assert_eq!(
                outcome.markdown,
                format!("![](){{type=file id={MEDIA_ID} collection=}}\n")
            );
            assert_eq!(
                !outcome.warnings.is_empty(),
                warned,
                "{:?}",
                outcome.warnings
            );
        }
    }

    #[tokio::test]
    async fn embed_images_unknown_attachment_fails_before_any_upload() {
        let server = MockServer::start().await;
        mount_attachments(&server, serde_json::json!([])).await;
        refuse_uploads(&server).await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.png"), b"png").unwrap();

        let client = client(&server);
        let err = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            "![a](attachment:missing.png)\n![b](x.png)\n",
            with_upload(dir.path(), false),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Unknown attachment"));
    }

    #[tokio::test]
    async fn embed_images_uploads_local_images_once() {
        let server = MockServer::start().await;
        mount_attachments(&server, serde_json::json!([])).await;
        mount_upload_of_x(&server).await;
        mount_media_redirect(&server, "300", MEDIA_ID).await;

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("img")).unwrap();
        std::fs::write(dir.path().join("img").join("x.png"), b"png").unwrap();

        let client = client(&server);
        let outcome = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            "![one](img/x.png)\n\n![two](img/x.png)\n",
            with_upload(dir.path(), false),
        )
        .await
        .unwrap();
        let embedded = format!("(){{type=file id={MEDIA_ID} collection=}}");
        assert_eq!(
            outcome.markdown,
            format!("![one]{embedded}\n\n![two]{embedded}\n")
        );
        assert_eq!(outcome.uploaded.len(), 1);
        assert_eq!(outcome.uploaded[0].id, "300");
    }

    #[tokio::test]
    async fn embed_images_reuses_attachment_with_same_name_and_size() {
        let server = MockServer::start().await;
        mount_attachments(
            &server,
            serde_json::json!([
                {"id": "7", "filename": "x.png", "mimeType": "image/png", "size": 3, "content": "https://x/7"},
                {"id": "8", "filename": "x.png", "mimeType": "image/png", "size": 999, "content": "https://x/8"}
            ]),
        )
        .await;
        refuse_uploads(&server).await;
        mount_media_redirect(&server, "7", MEDIA_ID).await;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.png"), b"png").unwrap();

        let client = client(&server);
        let outcome = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            "![x](x.png)\n",
            with_upload(dir.path(), false),
        )
        .await
        .unwrap();
        assert!(outcome.markdown.contains(MEDIA_ID));
        assert!(outcome.uploaded.is_empty());
    }

    #[tokio::test]
    async fn embed_images_dry_run_uploads_nothing() {
        let server = MockServer::start().await;
        mount_attachments(&server, serde_json::json!([])).await;
        refuse_uploads(&server).await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.png"), b"png").unwrap();

        let client = client(&server);
        let outcome = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            "![x](x.png)\n",
            with_upload(dir.path(), true),
        )
        .await
        .unwrap();
        assert_eq!(outcome.markdown, "![x](x.png)\n");
        assert!(outcome.warnings[0].contains("Dry run: would upload 1 local image(s)"));
        let shown = display_path(&std::fs::canonicalize(dir.path().join("x.png")).unwrap());
        assert!(
            outcome.warnings[0].ends_with(&shown) && !outcome.warnings[0].contains(r"\\?\"),
            "{:?}",
            outcome.warnings
        );
    }

    #[tokio::test]
    async fn embed_images_relative_path_without_base_dir_errors() {
        let server = MockServer::start().await;
        mount_attachments(&server, serde_json::json!([])).await;
        let client = client(&server);
        let err = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            "![x](img/x.png)\n",
            EmbedOptions {
                upload_images: true,
                base_dir: None,
                dry_run: false,
                approve_uploads: None,
            },
        )
        .await
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("Cannot resolve the relative image path"));
    }

    #[tokio::test]
    async fn embed_images_missing_local_file_errors() {
        let server = MockServer::start().await;
        mount_attachments(&server, serde_json::json!([])).await;
        let dir = tempfile::tempdir().unwrap();
        let client = client(&server);
        let err = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            "![x](nope.png)\n",
            with_upload(dir.path(), false),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Failed to read image file"));
    }

    /// The error `embed_images` gives for `body` with local images uploaded
    /// from `base`, checking that nothing was uploaded.
    async fn refused_upload(base: &Path, body: &str) -> String {
        let server = MockServer::start().await;
        mount_attachments(&server, serde_json::json!([])).await;
        refuse_uploads(&server).await;
        let client = client(&server);
        let err = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            body,
            with_upload(base, false),
        )
        .await
        .unwrap_err();
        format!("{err:#}")
    }

    #[tokio::test]
    async fn embed_images_refuses_an_absolute_path() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("x.png");
        std::fs::write(&image, b"png").unwrap();
        let body = format!("![x]({})\n", image.display());
        let err = refused_upload(dir.path(), &body).await;
        assert!(err.contains("Refusing the absolute image path"), "{err}");
    }

    #[tokio::test]
    async fn embed_images_refuses_an_absolute_path_without_a_body_file() {
        let server = MockServer::start().await;
        mount_attachments(&server, serde_json::json!([])).await;
        refuse_uploads(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("x.png");
        std::fs::write(&image, b"png").unwrap();
        let client = client(&server);
        let err = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            &format!("![x]({})\n", image.display()),
            EmbedOptions {
                upload_images: true,
                ..EmbedOptions::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("Refusing the absolute image path"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn embed_images_refuses_a_path_leading_out_of_the_body_directory() {
        let dir = tempfile::tempdir().unwrap();
        let body_dir = dir.path().join("body");
        std::fs::create_dir(&body_dir).unwrap();
        std::fs::write(dir.path().join("outside.png"), b"png").unwrap();
        let err = refused_upload(&body_dir, "![x](../outside.png)\n").await;
        assert!(
            err.contains("resolves outside the body file's directory"),
            "{err}"
        );
        let root = display_path(&std::fs::canonicalize(&body_dir).unwrap());
        assert!(err.ends_with(&root) && !err.contains(r"\\?\"), "{err}");
    }

    #[tokio::test]
    async fn embed_images_accepts_dot_dot_that_stays_inside() {
        let server = MockServer::start().await;
        mount_attachments(&server, serde_json::json!([])).await;
        mount_upload_of_x(&server).await;
        mount_media_redirect(&server, "300", MEDIA_ID).await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("img")).unwrap();
        std::fs::write(dir.path().join("x.png"), b"png").unwrap();
        let client = client(&server);
        let outcome = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            "![x](img/../x.png)\n",
            with_upload(dir.path(), false),
        )
        .await
        .unwrap();
        assert!(outcome.markdown.contains(MEDIA_ID));
    }

    #[tokio::test]
    async fn embed_images_refuses_a_file_that_is_not_an_image_before_reading_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("credentials"), b"secret").unwrap();
        let err = refused_upload(dir.path(), "![x](credentials)\n").await;
        assert!(err.contains("must have one of the extensions"), "{err}");
        // A missing file is refused for its name, not looked up.
        let err = refused_upload(dir.path(), "![x](nope.txt)\n").await;
        assert!(err.contains("must have one of the extensions"), "{err}");
    }

    #[tokio::test]
    async fn embed_images_takes_an_image_extension_in_any_case() {
        let server = MockServer::start().await;
        mount_attachments(&server, serde_json::json!([])).await;
        refuse_uploads(&server).await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("X.PNG"), b"png").unwrap();
        let client = client(&server);
        let outcome = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            "![x](X.PNG)\n",
            with_upload(dir.path(), true),
        )
        .await
        .unwrap();
        assert!(
            outcome.warnings[0].contains("X.PNG"),
            "{:?}",
            outcome.warnings
        );
    }

    #[tokio::test]
    async fn embed_images_refuses_a_file_over_the_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let file = std::fs::File::create(dir.path().join("big.png")).unwrap();
        file.set_len(MAX_LOCAL_IMAGE_BYTES + 1).unwrap();
        let err = refused_upload(dir.path(), "![x](big.png)\n").await;
        assert!(err.contains("MiB a local image may have"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn embed_images_refuses_a_symbolic_link() {
        let dir = tempfile::tempdir().unwrap();
        let body_dir = dir.path().join("body");
        std::fs::create_dir(&body_dir).unwrap();
        std::fs::write(dir.path().join("secret"), b"secret").unwrap();
        std::os::unix::fs::symlink(dir.path().join("secret"), body_dir.join("x.png")).unwrap();
        let err = refused_upload(&body_dir, "![x](x.png)\n").await;
        assert!(err.contains("Refusing the symbolic link"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn embed_images_refuses_a_directory_link_leading_out() {
        let dir = tempfile::tempdir().unwrap();
        let body_dir = dir.path().join("body");
        let outside = dir.path().join("outside");
        std::fs::create_dir(&body_dir).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("x.png"), b"png").unwrap();
        std::os::unix::fs::symlink(&outside, body_dir.join("img")).unwrap();
        let err = refused_upload(&body_dir, "![x](img/x.png)\n").await;
        assert!(
            err.contains("resolves outside the body file's directory"),
            "{err}"
        );
    }

    /// A junction needs no privilege to make, unlike a symbolic link.
    #[cfg(windows)]
    #[tokio::test]
    async fn embed_images_refuses_a_junction_leading_out() {
        let dir = tempfile::tempdir().unwrap();
        let body_dir = dir.path().join("body");
        let outside = dir.path().join("outside");
        std::fs::create_dir(&body_dir).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("x.png"), b"png").unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(body_dir.join("img"))
            .arg(&outside)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        let err = refused_upload(&body_dir, "![x](img/x.png)\n").await;
        assert!(
            err.contains("resolves outside the body file's directory"),
            "{err}"
        );
        assert!(!err.contains(r"\\?\"), "{err}");
    }

    /// A short name keeps three characters of a longer extension, so
    /// `KEYS~1.PNG` opens `keys.pngx`: only the resolved name says so.
    #[cfg(windows)]
    #[tokio::test]
    async fn embed_images_refuses_a_short_name_of_another_kind_of_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("keys.pngx"), b"secret").unwrap();
        if !dir.path().join("KEYS~1.PNG").is_file() {
            // A volume can have 8.3 names turned off. CI's must not, or the
            // check goes untested without anyone seeing.
            assert!(
                std::env::var_os("CI").is_none(),
                "no 8.3 names in {}",
                dir.path().display()
            );
            return;
        }
        let err = refused_upload(dir.path(), "![x](KEYS~1.PNG)\n").await;
        assert!(err.contains("must have one of the extensions"), "{err}");
    }

    // ── Percent-encoded image paths (issue #916) ────────────────────

    /// What a dry run of `body`, with local images from `base`, would upload.
    async fn would_upload(base: &Path, body: &str) -> String {
        let server = MockServer::start().await;
        mount_attachments(&server, serde_json::json!([])).await;
        refuse_uploads(&server).await;
        let client = client(&server);
        let outcome = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            body,
            with_upload(base, true),
        )
        .await
        .unwrap();
        outcome.warnings.join("\n")
    }

    #[tokio::test]
    async fn embed_images_uploads_a_percent_encoded_path_to_jira() {
        let server = MockServer::start().await;
        mount_attachments(&server, serde_json::json!([])).await;
        mount_upload_of_x(&server).await;
        mount_media_redirect(&server, "300", MEDIA_ID).await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("my img")).unwrap();
        std::fs::write(dir.path().join("my img/my shot.png"), b"png").unwrap();
        let client = client(&server);
        let outcome = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            "![s](my%20img/my%20shot.png) ![s](<my img/my shot.png>)\n",
            with_upload(dir.path(), false),
        )
        .await
        .unwrap();
        // One file, so one upload, under its decoded name.
        assert_eq!(outcome.markdown.matches(MEDIA_ID).count(), 2);
        assert_eq!(uploaded_names(&server).await, ["my shot.png"]);
    }

    #[tokio::test]
    async fn embed_images_uploads_a_percent_encoded_path_to_confluence() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345/attachments"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/12345/child/attachment"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{
                    "id": "att2",
                    "title": "my shot.png",
                    "extensions": {"mediaType": "image/png", "fileSize": 3, "fileId": "f-2"},
                    "container": {"id": "12345"}
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("my shot.png"), b"png").unwrap();
        let api = confluence_api(&server);
        let outcome = embed_images(
            &ConfluenceAttachmentStore::new(&api, "12345"),
            "![s](my%20shot.png)\n",
            with_upload(dir.path(), false),
        )
        .await
        .unwrap();
        assert!(outcome.markdown.contains("id=f-2"), "{}", outcome.markdown);
        assert_eq!(uploaded_names(&server).await, ["my shot.png"]);
    }

    /// The file names of the multipart uploads `server` was sent.
    async fn uploaded_names(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::POST)
            .flat_map(|r| {
                String::from_utf8_lossy(&r.body)
                    .split("filename=\"")
                    .skip(1)
                    .filter_map(|rest| rest.split_once('"').map(|(name, _)| name.to_string()))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[tokio::test]
    async fn embed_images_takes_a_file_literally_named_with_an_escape() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("my%20shot.png"), b"png").unwrap();
        for decoded_too in [false, true] {
            if decoded_too {
                std::fs::write(dir.path().join("my shot.png"), b"png").unwrap();
            }
            let uploads = would_upload(dir.path(), "![s](my%20shot.png)\n").await;
            assert!(uploads.contains("my%20shot.png"), "{uploads}");
        }
    }

    /// `photo%2Epng` has no image extension as written, so it is decoded even
    /// beside a file of that very name. With nothing to decode to, the refusal
    /// names it as written.
    #[tokio::test]
    async fn embed_images_decodes_a_name_that_only_decoded_has_an_image_extension() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("photo%2Epng"), b"literal").unwrap();
        std::fs::write(dir.path().join("photo.png"), b"png").unwrap();
        let uploads = would_upload(dir.path(), "![s](photo%2Epng)\n").await;
        assert!(uploads.contains("photo.png"), "{uploads}");
        assert!(!uploads.contains("photo%2Epng"), "{uploads}");

        std::fs::remove_file(dir.path().join("photo.png")).unwrap();
        let err = refused_upload(dir.path(), "![s](photo%2Epng)\n").await;
        assert!(
            err.contains("Refusing to upload `photo%2Epng`")
                && err.contains("must have one of the extensions"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn embed_images_decodes_a_path_only_once() {
        let dir = tempfile::tempdir().unwrap();
        // What a second decoding would find.
        std::fs::write(dir.path().join("my shot.png"), b"png").unwrap();
        let err = refused_upload(dir.path(), "![s](my%2520shot.png)\n").await;
        assert!(err.contains("my%2520shot.png: it does not exist"), "{err}");

        std::fs::write(dir.path().join("my%20shot.png"), b"png").unwrap();
        let uploads = would_upload(dir.path(), "![s](my%2520shot.png)\n").await;
        assert!(uploads.contains("my%20shot.png"), "{uploads}");
    }

    #[tokio::test]
    async fn embed_images_applies_every_rule_to_a_decoded_path() {
        const OUTSIDE: &str = "resolves outside the body file's directory";
        const ABSOLUTE: &str = "Refusing the absolute image path";
        const EXTENSION: &str = "must have one of the extensions";
        let dir = tempfile::tempdir().unwrap();
        let body_dir = dir.path().join("body");
        std::fs::create_dir(&body_dir).unwrap();
        std::fs::write(dir.path().join("outside.png"), b"png").unwrap();
        for name in [".env", "my notes.txt", "credentials"] {
            std::fs::write(body_dir.join(name), b"secret").unwrap();
        }
        let inside = body_dir.join("x.png");
        std::fs::write(&inside, b"png").unwrap();
        let absolute = inside.display().to_string().replace(['/', '\\'], "%2F");
        for (target, refusal) in [
            ("..%2Foutside.png", OUTSIDE),
            ("%2E%2E/outside.png", OUTSIDE),
            ("%2E%2E%2Foutside%2Epng", OUTSIDE),
            (absolute.as_str(), ABSOLUTE),
            ("%2Fnowhere%2Fpic.png", ABSOLUTE),
            ("%2F%2Fhost.invalid%2Fshare%2Fpic.png", ABSOLUTE),
            ("%2Eenv", EXTENSION),
            ("my%20notes.txt", EXTENSION),
            ("x.png%2F..%2Fcredentials", EXTENSION),
        ] {
            let err = refused_upload(&body_dir, &format!("![x]({target})\n")).await;
            assert!(err.contains(refusal), "{target}: {err}");
        }
    }

    #[tokio::test]
    async fn embed_images_refuses_an_encoded_absolute_path_without_a_body_file() {
        let server = MockServer::start().await;
        mount_attachments(&server, serde_json::json!([])).await;
        let client = client(&server);
        let err = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            "![x](%2Fnowhere%2Fpic.png)\n",
            EmbedOptions {
                upload_images: true,
                ..EmbedOptions::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("Refusing the absolute image path"),
            "{err:#}"
        );
    }

    /// The error for a rooted path is the same whether or not it was looked up,
    /// so what is looked up is watched here: on Windows, looking a share up
    /// reaches another machine.
    #[test]
    fn image_path_meant_never_looks_up_a_rooted_path() {
        let mut targets = vec!["/nowhere/my%20shot.png", "%2Fnowhere%2Fshot.png"];
        if cfg!(windows) {
            targets.extend([
                r"\\host.invalid\share\my%20shot.png",
                "//host.invalid/share/my%20shot.png",
                "%5C%5Chost.invalid%5Cshare%5Cshot.png",
                r"C:my%20shot.png",
                r"\img\my%20shot.png",
                r"\\?\C:\my%20shot.png",
            ]);
        }
        let targets = targets.iter().flat_map(|target| {
            ["", "?v=1", "#top", "?v=100%"].map(|suffix| format!("{target}{suffix}"))
        });
        for written in targets {
            let written = written.as_str();
            let mut looked_up = Vec::new();
            let meant = image_path_meant(written, |path| {
                looked_up.push(path.to_string());
                false
            });
            assert!(
                looked_up.iter().all(|path| !is_rooted(Path::new(path))),
                "{written}: {looked_up:?}"
            );
            assert!(is_rooted(Path::new(&*meant)), "{written}: {meant}");
        }
    }

    /// Windows finds `other.png` at `shot.png#/../other.png` with no
    /// `shot.png#` there, so what "is there" is made up to be read alike
    /// everywhere.
    #[test]
    fn image_path_meant_does_not_climb_out_of_a_query_or_fragment() {
        let meant =
            |written: &str| image_path_meant(written, |path| !path.contains('%')).into_owned();
        for written in [
            "shot.png#/../other.png",
            r"shot.png#\..\other.png",
            "shot.png?v=/../other.png",
            "shot.png?v=%2F..%2Fother.png",
            "shot.png?v=%5C..%5Cother.png",
            "shot.png?v=1#/../other.png",
        ] {
            assert_eq!(meant(written), "shot.png", "{written}");
        }
        assert_eq!(meant("shot#2.png?v=/../other.png"), "shot#2.png");
        // No part before the `#` is an image, so there is no other reading.
        assert_eq!(meant("c#/../other.png"), "c#/../other.png");
    }

    #[test]
    fn before_query_or_fragment_skips_parts_too_long_to_name_a_file() {
        let long = "a".repeat(MAX_IMAGE_PATH_BYTES + 1);
        let target = format!("x.png?{long}#top");
        assert_eq!(
            before_query_or_fragment(&target).collect::<Vec<_>>(),
            ["x.png"]
        );
    }

    #[tokio::test]
    async fn embed_images_dry_run_still_refuses_a_path_leading_out() {
        let server = MockServer::start().await;
        mount_attachments(&server, serde_json::json!([])).await;
        let dir = tempfile::tempdir().unwrap();
        let body_dir = dir.path().join("body");
        std::fs::create_dir(&body_dir).unwrap();
        std::fs::write(dir.path().join("outside.png"), b"png").unwrap();
        let client = client(&server);
        let err = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            "![x](../outside.png)\n",
            with_upload(&body_dir, true),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("resolves outside"), "{err:#}");
    }

    #[tokio::test]
    async fn embed_images_asks_before_uploading_and_stops_on_no() {
        let server = MockServer::start().await;
        mount_attachments(&server, serde_json::json!([])).await;
        refuse_uploads(&server).await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.png"), b"png").unwrap();
        let asked = std::sync::Mutex::new(Vec::new());
        let approve = |container: &str, files: &[PathBuf]| {
            asked
                .lock()
                .unwrap()
                .push((container.to_string(), files.to_vec()));
            Ok(false)
        };
        let client = client(&server);
        let err = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            "![x](x.png)\n",
            EmbedOptions {
                approve_uploads: Some(&approve),
                ..with_upload(dir.path(), false)
            },
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("nothing was uploaded or written"),
            "{err:#}"
        );
        let asked = asked.into_inner().unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].0, "PROJ-1");
        assert_eq!(
            asked[0].1,
            vec![std::fs::canonicalize(dir.path().join("x.png")).unwrap()]
        );
    }

    #[tokio::test]
    async fn embed_images_uploads_after_a_yes() {
        let server = MockServer::start().await;
        mount_attachments(&server, serde_json::json!([])).await;
        mount_upload_of_x(&server).await;
        mount_media_redirect(&server, "300", MEDIA_ID).await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.png"), b"png").unwrap();
        let approve = |_: &str, _: &[PathBuf]| Ok(true);
        let client = client(&server);
        let outcome = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            "![x](x.png)\n",
            EmbedOptions {
                approve_uploads: Some(&approve),
                ..with_upload(dir.path(), false)
            },
        )
        .await
        .unwrap();
        assert_eq!(outcome.uploaded.len(), 1);
    }

    #[tokio::test]
    async fn embed_images_asks_nothing_when_every_image_is_reused() {
        let server = MockServer::start().await;
        mount_attachments(
            &server,
            serde_json::json!([
                {"id": "7", "filename": "x.png", "mimeType": "image/png", "size": 3, "content": "https://x/7"}
            ]),
        )
        .await;
        refuse_uploads(&server).await;
        mount_media_redirect(&server, "7", MEDIA_ID).await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.png"), b"png").unwrap();
        let approve = |_: &str, _: &[PathBuf]| -> Result<bool> { panic!("asked") };
        let client = client(&server);
        let outcome = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            "![x](x.png)\n",
            EmbedOptions {
                approve_uploads: Some(&approve),
                ..with_upload(dir.path(), false)
            },
        )
        .await
        .unwrap();
        assert!(outcome.markdown.contains(MEDIA_ID));
    }

    #[tokio::test]
    async fn embed_body_skips_bodies_without_images() {
        let server = MockServer::start().await;
        let client = client(&server);
        let store = JiraAttachmentStore::new(&client, "PROJ-1");
        let body = embed_body(
            &store,
            "plain".to_string(),
            None,
            true,
            false,
            None,
            |_| async { Ok(()) },
        )
        .await
        .unwrap();
        assert_eq!(body.markdown, "plain");
        assert_eq!(body.uploaded, 0);
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn embed_body_reports_what_it_uploaded() {
        let server = MockServer::start().await;
        mount_attachments(&server, serde_json::json!([])).await;
        mount_upload_of_x(&server).await;
        mount_media_redirect(&server, "300", MEDIA_ID).await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.png"), b"png").unwrap();
        let body_path = dir.path().join("body.md");

        let client = client(&server);
        let store = JiraAttachmentStore::new(&client, "PROJ-1");
        let (body, warnings, notes) = warnings::collect_with_notes(embed_body(
            &store,
            "![x](x.png)\n".to_string(),
            Some(&body_path),
            true,
            false,
            None,
            |_| async { Ok(()) },
        ))
        .await;
        let body = body.unwrap();
        assert!(body.markdown.contains(MEDIA_ID));
        assert_eq!(body.uploaded, 1);
        // Issue #889: a successful upload is a note, not a warning.
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(notes, ["Uploaded 1 image(s) to PROJ-1: x.png (id 300)"]);
    }

    /// Issue #891: the check sees the body as it will be written, before any
    /// upload or question, and its error stops the call.
    #[tokio::test]
    async fn embed_body_checks_the_body_before_uploading() {
        let server = MockServer::start().await;
        mount_attachments(&server, serde_json::json!([])).await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.png"), b"png").unwrap();
        let body_path = dir.path().join("body.md");
        let asked = std::sync::atomic::AtomicBool::new(false);
        let approve = |_: &str, _: &[PathBuf]| {
            asked.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(true)
        };

        let client = client(&server);
        let store = JiraAttachmentStore::new(&client, "PROJ-1");
        let mut checked = String::new();
        let seen = &mut checked;
        let err = embed_body(
            &store,
            "![x](x.png){width=50%} and ![y](x.png)\n".to_string(),
            Some(&body_path),
            true,
            false,
            Some(&approve),
            |preview| async move {
                *seen = preview;
                anyhow::bail!("refused")
            },
        )
        .await
        .unwrap_err();

        assert_eq!(err.to_string(), "refused");
        // A stand-in for each image, one per file.
        assert_eq!(
            checked.matches("id=pending-upload-0").count(),
            2,
            "{checked}"
        );
        assert!(checked.contains("width=50%"), "{checked}");
        assert!(!asked.load(std::sync::atomic::Ordering::SeqCst));
        let requests = server.received_requests().await.unwrap();
        assert!(requests
            .iter()
            .all(|r| r.method == wiremock::http::Method::GET));
    }

    // ── Confluence ──────────────────────────────────────────────────

    fn confluence_api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(client(server))
    }

    #[tokio::test]
    async fn confluence_store_lists_every_attachment_with_media_from_file_id() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345/attachments"))
            .and(query_param("cursor", "next-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{"id": "att2", "title": "b.png", "fileSize": 4, "fileId": "f-2"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345/attachments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{"id": "att1", "title": "a.png", "fileSize": 3, "fileId": "f-1"}],
                "_links": {"next": "/wiki/api/v2/pages/12345/attachments?cursor=next-1"}
            })))
            .mount(&server)
            .await;

        let api = confluence_api(&server);
        let store = ConfluenceAttachmentStore::new(&api, "12345");
        let list = store.list().await.unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].filename, "a.png");
        assert_eq!(
            list[1].media,
            Some(MediaRef {
                media_id: "f-2".to_string(),
                collection: "contentId-12345".to_string(),
            })
        );
        assert_eq!(store.container(), "page 12345");
    }

    #[tokio::test]
    async fn confluence_store_media_ref_fetches_a_missing_file_id() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/attachments/att7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "att7", "title": "x.png", "pageId": "12345", "fileId": "f-7"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let api = confluence_api(&server);
        let store = ConfluenceAttachmentStore::new(&api, "12345");
        let media = store.media_ref(&embed("att7", "x.png")).await.unwrap();
        assert_eq!(media.media_id, "f-7");
        assert_eq!(media.collection, "contentId-12345");
    }

    #[tokio::test]
    async fn confluence_store_media_ref_without_file_id_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/attachments/att7"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "att7", "title": "x.png"
            })))
            .mount(&server)
            .await;
        let api = confluence_api(&server);
        let store = ConfluenceAttachmentStore::new(&api, "12345");
        let err = store.media_ref(&embed("att7", "x.png")).await.unwrap_err();
        assert!(err.to_string().contains("no file ID for attachment att7"));
    }

    #[tokio::test]
    async fn embed_images_with_confluence_resolves_and_uploads() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345/attachments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{"id": "att1", "title": "existing.png", "fileSize": 3, "fileId": "f-1"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/12345/child/attachment"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{
                    "id": "att2",
                    "title": "new.png",
                    "extensions": {"mediaType": "image/png", "fileSize": 3, "fileId": "f-2"},
                    "container": {"id": "12345"}
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("new.png"), b"png").unwrap();

        let api = confluence_api(&server);
        let store = ConfluenceAttachmentStore::new(&api, "12345");
        let outcome = embed_images(
            &store,
            "![a](attachment:existing.png)\n\n![b](new.png)\n",
            with_upload(dir.path(), false),
        )
        .await
        .unwrap();
        assert_eq!(
            outcome.markdown,
            "![a](){type=file id=f-1 collection=contentId-12345}\n\n\
             ![b](){type=file id=f-2 collection=contentId-12345}\n"
        );
        assert_eq!(outcome.uploaded.len(), 1);
        assert_eq!(outcome.uploaded[0].id, "att2");
    }

    #[test]
    fn confluence_jfm_embeds_the_file_id_in_the_pages_collection() {
        let attachment = ConfluenceAttachment {
            id: "att2".to_string(),
            title: "new.png".to_string(),
            media_type: Some("image/png".to_string()),
            file_size: Some(3),
            download_url: None,
            version: Some(1),
            page_id: Some("12345".to_string()),
            file_id: Some("f-2".to_string()),
        };
        assert_eq!(
            confluence_jfm(&attachment, "99").as_deref(),
            Some("![new.png](){type=file id=f-2 collection=contentId-12345}")
        );
        let without_page = ConfluenceAttachment {
            page_id: None,
            ..attachment.clone()
        };
        assert_eq!(
            confluence_jfm(&without_page, "99").as_deref(),
            Some("![new.png](){type=file id=f-2 collection=contentId-99}")
        );
        let without_file_id = ConfluenceAttachment {
            file_id: None,
            ..attachment
        };
        assert_eq!(confluence_jfm(&without_file_id, "99"), None);
    }

    /// A page holding `attachments`, which takes any upload as `att2`,
    /// `new.png`.
    async fn confluence_page(attachments: serde_json::Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345/attachments"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": attachments})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/12345/child/attachment"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{
                    "id": "att2",
                    "title": "new.png",
                    "extensions": {"mediaType": "image/png", "fileSize": 3, "fileId": "f-2"},
                    "container": {"id": "12345"}
                }]
            })))
            .mount(&server)
            .await;
        server
    }

    /// Embeds `body`, beside the 3-byte `files`, on the page `server` holds,
    /// and returns the error, having checked that nothing was asked or sent.
    async fn refused_for_a_name(server: &MockServer, files: &[&str], body: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        for file in files {
            let file = dir.path().join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, b"png").unwrap();
        }
        let body_path = dir.path().join("body.md");
        let asked = std::sync::atomic::AtomicBool::new(false);
        let approve = |_: &str, _: &[PathBuf]| {
            asked.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(true)
        };

        let api = confluence_api(server);
        let store = ConfluenceAttachmentStore::new(&api, "12345");
        let err = embed_body(
            &store,
            body.to_string(),
            Some(&body_path),
            true,
            false,
            Some(&approve),
            |_| async { Ok(()) },
        )
        .await
        .unwrap_err();

        assert!(!asked.load(std::sync::atomic::Ordering::SeqCst), "{err:#}");
        let requests = server.received_requests().await.unwrap();
        assert!(
            requests
                .iter()
                .all(|r| r.method == wiremock::http::Method::GET),
            "{err:#}"
        );
        format!("{err:#}")
    }

    /// Issue #891: an upload is refused for a name the page has, so it is
    /// found before the other files are uploaded.
    #[tokio::test]
    async fn confluence_refuses_a_name_the_page_has_before_uploading() {
        let server = confluence_page(serde_json::json!([
            {"id": "att1", "title": "Shot.png", "fileSize": 9, "fileId": "f-1"}
        ]))
        .await;
        let err = refused_for_a_name(
            &server,
            &["new.png", "shot.png"],
            "![n](new.png)\n\n![s](shot.png)\n",
        )
        .await;
        assert!(err.contains("`shot.png`"), "{err}");
        assert!(err.contains("att1 is already named \"Shot.png\""), "{err}");
        assert!(err.ends_with("Nothing was uploaded."), "{err}");
    }

    #[tokio::test]
    async fn confluence_refuses_two_files_of_one_name_before_uploading() {
        let server = confluence_page(serde_json::json!([])).await;
        let err = refused_for_a_name(
            &server,
            &["a/shot.png", "b/Shot.png"],
            "![a](a/shot.png)\n\n![b](b/Shot.png)\n",
        )
        .await;
        assert!(err.contains("`a/shot.png` and `b/Shot.png`"), "{err}");
        assert!(err.ends_with("Nothing was uploaded."), "{err}");
    }

    /// A backslash is part of a Unix file name, and Confluence takes it for
    /// a path separator.
    #[cfg(unix)]
    #[tokio::test]
    async fn confluence_refuses_a_name_it_cannot_store_before_uploading() {
        let server = confluence_page(serde_json::json!([])).await;
        let err = refused_for_a_name(
            &server,
            &["new.png", "c\\d.png"],
            "![n](new.png)\n\n![s](c\\d.png)\n",
        )
        .await;
        assert!(err.contains("Invalid attachment filename"), "{err}");
        assert!(err.contains("Nothing was uploaded"), "{err}");
    }

    /// Jira keeps every attachment of a name, so none is refused for it.
    #[tokio::test]
    async fn jira_takes_a_name_the_issue_has() {
        let server = MockServer::start().await;
        mount_attachments(
            &server,
            serde_json::json!([{"id": "1", "filename": "x.png", "size": 9,
                "mimeType": "image/png", "content": "https://x/1"}]),
        )
        .await;
        mount_upload_of_x(&server).await;
        mount_media_redirect(&server, "300", MEDIA_ID).await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.png"), b"png").unwrap();
        let client = client(&server);
        let store = JiraAttachmentStore::new(&client, "PROJ-1");
        let outcome = embed_images(&store, "![x](x.png)\n", with_upload(dir.path(), false))
            .await
            .unwrap();
        assert_eq!(outcome.uploaded.len(), 1);
    }

    /// A later file of a Confluence upload can fail after earlier ones are on
    /// the page, so the error names those and does not say otherwise.
    #[tokio::test]
    async fn a_failed_confluence_upload_names_the_files_it_left() {
        let server = confluence_page(serde_json::json!([
            {"id": "att1", "title": "b.png", "fileSize": 9, "fileId": "f-1"}
        ]))
        .await;
        let dir = tempfile::tempdir().unwrap();
        let files = [dir.path().join("new.png"), dir.path().join("b.png")];
        for file in &files {
            std::fs::write(file, b"png").unwrap();
        }
        let api = confluence_api(&server);
        let store = ConfluenceAttachmentStore::new(&api, "12345");
        let files = files.map(|path| CheckedFile::new(path, b"png".to_vec()));

        let err = format!("{:#}", store.upload(&files).await.unwrap_err());
        assert!(err.contains("new.png (id att2)"), "{err}");
        assert!(err.contains("already named \"b.png\""), "{err}");
        assert!(!err.contains("Nothing was uploaded"), "{err}");

        // With nothing uploaded before it, there is nothing to name.
        let err = format!("{:#}", store.upload(&files[1..]).await.unwrap_err());
        assert!(!err.contains("new.png"), "{err}");
    }

    // ── What is uploaded is what was checked (issue #930) ────────────

    /// A body's directory holding `img/x.png`, and another directory beside it
    /// holding an `x.png` that must not be uploaded.
    fn body_and_outside_dirs() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let body_dir = dir.path().join("body");
        std::fs::create_dir_all(body_dir.join("img")).unwrap();
        std::fs::create_dir(dir.path().join("outside")).unwrap();
        std::fs::write(body_dir.join("img/x.png"), b"png").unwrap();
        std::fs::write(dir.path().join("outside/x.png"), b"SECRET").unwrap();
        (dir, body_dir)
    }

    /// The bodies of the POST requests `server` got, as text.
    async fn posted(server: &MockServer) -> String {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::POST)
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect()
    }

    /// Uploads `img/x.png` to a Jira issue, changing the files with `change`
    /// when asked to approve the upload, and checks that what was sent is what
    /// the file held before.
    async fn assert_sends_what_was_checked(change: impl Fn(&Path) + Sync) {
        let server = MockServer::start().await;
        mount_attachments(&server, serde_json::json!([])).await;
        mount_upload_of_x(&server).await;
        mount_media_redirect(&server, "300", MEDIA_ID).await;
        let (dir, body_dir) = body_and_outside_dirs();
        let approve = |_: &str, _: &[PathBuf]| {
            change(dir.path());
            Ok(true)
        };
        let client = client(&server);
        embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            "![x](img/x.png)\n",
            EmbedOptions {
                approve_uploads: Some(&approve),
                ..with_upload(&body_dir, false)
            },
        )
        .await
        .unwrap();

        let sent = posted(&server).await;
        assert!(sent.contains("filename=\"x.png\""), "{sent}");
        assert!(sent.contains("\r\n\r\npng\r\n"), "{sent}");
        assert!(!sent.contains("SECRET"), "{sent}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_image_replaced_by_a_link_leading_out_after_approval_is_not_followed() {
        assert_sends_what_was_checked(|dir| {
            let image = dir.join("body/img/x.png");
            std::fs::remove_file(&image).unwrap();
            std::os::unix::fs::symlink(dir.join("outside/x.png"), &image).unwrap();
            assert_eq!(std::fs::read(&image).unwrap(), b"SECRET");
        })
        .await;
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn a_directory_replaced_by_a_link_leading_out_after_approval_is_not_followed() {
        assert_sends_what_was_checked(|dir| {
            let (link, target) = (dir.join("body").join("img"), dir.join("outside"));
            std::fs::rename(&link, dir.join("moved")).unwrap();
            link_dir(&target, &link);
            assert_eq!(std::fs::read(link.join("x.png")).unwrap(), b"SECRET");
        })
        .await;
    }

    #[tokio::test]
    async fn an_image_rewritten_past_the_limit_after_approval_is_sent_as_it_was() {
        assert_sends_what_was_checked(|dir| {
            let image = dir.join("body/img/x.png");
            std::fs::write(&image, b"SECRET").unwrap();
            let grown = std::fs::OpenOptions::new().write(true).open(&image);
            grown.unwrap().set_len(MAX_LOCAL_IMAGE_BYTES + 1).unwrap();
        })
        .await;
    }

    /// Puts a link to the directory `target` at `link`; on Windows a
    /// junction, which needs no privilege to make.
    #[cfg(any(unix, windows))]
    fn link_dir(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            let made = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .args([link, target])
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
        }
    }

    /// The preflight check makes requests, so the body's directory can be
    /// replaced during it, before the pass that reads and uploads.
    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn a_body_directory_replaced_by_a_link_during_the_check_is_not_followed() {
        let server = MockServer::start().await;
        mount_attachments(&server, serde_json::json!([])).await;
        refuse_uploads(&server).await;
        let (dir, body_dir) = body_and_outside_dirs();
        std::fs::create_dir(dir.path().join("outside/img")).unwrap();
        std::fs::write(dir.path().join("outside/img/x.png"), b"SECRET").unwrap();
        let approve = |_: &str, _: &[PathBuf]| -> Result<bool> { panic!("asked") };

        let client = client(&server);
        let err = embed_body(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            "![x](img/x.png)\n".to_string(),
            Some(&body_dir.join("body.md")),
            true,
            false,
            Some(&approve),
            |_| async {
                std::fs::rename(&body_dir, dir.path().join("moved")).unwrap();
                link_dir(&dir.path().join("outside"), &body_dir);
                Ok(())
            },
        )
        .await
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("the body file's directory was replaced"),
            "{err:#}"
        );
        assert_eq!(posted(&server).await, "");
    }

    #[tokio::test]
    async fn a_confluence_upload_sends_what_the_image_held_when_approved() {
        let server = confluence_page(serde_json::json!([])).await;
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("new.png");
        std::fs::write(&image, b"png").unwrap();
        let approve = |_: &str, _: &[PathBuf]| {
            std::fs::write(&image, b"SECRET").unwrap();
            Ok(true)
        };
        let api = confluence_api(&server);
        embed_images(
            &ConfluenceAttachmentStore::new(&api, "12345"),
            "![x](new.png)\n",
            EmbedOptions {
                approve_uploads: Some(&approve),
                ..with_upload(dir.path(), false)
            },
        )
        .await
        .unwrap();

        let sent = posted(&server).await;
        assert!(sent.contains("\r\n\r\npng\r\n"), "{sent}");
        assert!(!sent.contains("SECRET"), "{sent}");
    }

    /// A file named twice is read once, however it is named.
    #[tokio::test]
    async fn an_image_named_twice_is_read_and_uploaded_once() {
        let server = MockServer::start().await;
        mount_attachments(&server, serde_json::json!([])).await;
        mount_upload_of_x(&server).await;
        mount_media_redirect(&server, "300", MEDIA_ID).await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.png"), b"png").unwrap();
        let client = client(&server);
        let outcome = embed_images(
            &JiraAttachmentStore::new(&client, "PROJ-1"),
            "![a](x.png) ![b](./x.png)\n",
            with_upload(dir.path(), false),
        )
        .await
        .unwrap();
        assert_eq!(outcome.markdown.matches(MEDIA_ID).count(), 2);
        assert_eq!(uploaded_names(&server).await, ["x.png"]);
    }

    #[test]
    fn an_image_that_grew_past_the_limit_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("x.png");
        std::fs::File::create(&image)
            .unwrap()
            .set_len(MAX_LOCAL_IMAGE_BYTES + 1)
            .unwrap();
        let err = read_image_file(&std::fs::canonicalize(&image).unwrap()).unwrap_err();
        assert!(err.to_string().contains("more than the 25 MiB"), "{err:#}");
    }

    /// Reusing an attachment sends nothing of the file, so it needs no read;
    /// uploading one does, and fails before anyone is asked.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreadable_image_can_be_reused_but_not_uploaded() {
        use std::os::unix::fs::PermissionsExt;

        let server = MockServer::start().await;
        mount_attachments(
            &server,
            serde_json::json!([
                {"id": "7", "filename": "x.png", "mimeType": "image/png", "size": 3, "content": "https://x/7"}
            ]),
        )
        .await;
        mount_media_redirect(&server, "7", MEDIA_ID).await;
        refuse_uploads(&server).await;
        let dir = tempfile::tempdir().unwrap();
        for name in ["x.png", "y.png"] {
            let file = dir.path().join(name);
            std::fs::write(&file, b"png").unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        let approve = |_: &str, _: &[PathBuf]| -> Result<bool> { panic!("asked") };
        let client = client(&server);
        let store = JiraAttachmentStore::new(&client, "PROJ-1");
        let options = EmbedOptions {
            approve_uploads: Some(&approve),
            ..with_upload(dir.path(), false)
        };

        let outcome = embed_images(&store, "![x](x.png)\n", options)
            .await
            .unwrap();
        assert!(outcome.markdown.contains(MEDIA_ID));
        let err = embed_images(&store, "![y](y.png)\n", options)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("Failed to read image file"),
            "{err:#}"
        );
    }

    #[test]
    fn the_attachment_scheme_ignores_case() {
        for target in ["attachment:a.png", "Attachment: a.png", "ATTACHMENT:a.png"] {
            assert!(
                matches!(classify_target(target), ImageTarget::Attachment("a.png")),
                "{target}"
            );
        }
        assert!(matches!(
            classify_target("https://e.com/attachment:a"),
            ImageTarget::Other
        ));
    }
}
