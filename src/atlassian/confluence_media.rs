//! Guards a write, a create or a comment against media whose attachment
//! Confluence cannot find, or could not find once sent.
//!
//! When Confluence converts a stored page or comment to ADF and cannot find the
//! attachment a `media` or `mediaInline` names (it is in the trash, deleted,
//! or on a page the reader cannot view), it gives the node the `id`
//! [`UNKNOWN_MEDIA_ID`] and an empty `collection`. Nothing in the node says
//! which attachment it was: an image keeps no name at all, and an inline file
//! only an editor-only `__fileName`, without the page the file is on.
//!
//! Writing such a node back as ADF makes Confluence store it as
//! `<ri:attachment ri:filename="UNKNOWN_ATTACHMENT">`, so the reference is
//! lost: restoring the attachment no longer brings the media back
//! (rust-works/jiraiya#483). On a write to an existing page or blog post,
//! [`resolve_write_media`] therefore reads the content's XHTML storage format
//! and matches unchanged `id=UNKNOWN_MEDIA_ID` nodes against its
//! `<ri:attachment>` elements, rebuilding them on send so same-page and
//! cross-page references stay intact (rust-works/jiraiya#532). Any unknown
//! node that cannot be matched — and any unknown node in a create
//! (rust-works/jiraiya#530) or a comment (rust-works/jiraiya#580) — is refused
//! unless the caller allows unlinking it.
//!
//! A create has a second kind of media to lose: any that names a stored file,
//! as a healthy read of another page does with `collection=contentId-…`. The
//! new page or blog post has no attachments, and Confluence keeps such media
//! on a create by file name alone, as an attachment of the new content,
//! whatever the `collection` says, so a read of it gives
//! [`UNKNOWN_MEDIA_ID`] until a file of that name is uploaded there
//! (rust-works/jiraiya#581). A write to a page that exists, and a comment on
//! one, instead keep a link to the file where it is, so only
//! [`check_unknown_media`] for a create refuses it.

use std::collections::BTreeMap;
use std::ops::Range;

use anyhow::{bail, Context, Result};
use serde_json::{Map, Value};

use crate::atlassian::adf::{is_editor_attr, AdfDocument, AdfNode};
use crate::atlassian::adf_attr_schema::media_names_a_file;
use crate::atlassian::api::{AtlassianApi, ContentItem};
use crate::atlassian::confluence_types::{CommentKind, ConfluenceContentType};

/// The `id` Confluence gives a media node whose attachment it cannot find.
pub const UNKNOWN_MEDIA_ID: &str = "UNKNOWN_MEDIA_ID";

/// The file name Confluence stores for media whose reference it could not
/// keep. A later read may give it as `__fileName`, though no file has it.
pub const UNKNOWN_ATTACHMENT: &str = "UNKNOWN_ATTACHMENT";

/// What to do with a body that holds media whose attachment Confluence cannot
/// find or, for a create, could not find on the new content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnUnknownMedia {
    /// Fail. The string, if any, tells the user how to write it regardless.
    Refuse(Option<&'static str>),
    /// Send it, with a warning naming the media Confluence cannot link.
    Unlink,
}

/// What sends a body to Confluence, which says what to do instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyWrite {
    /// A write of a document (`write`, `edit`, the MCP write tools).
    Document,
    /// The publish of a draft, which sends its body as read.
    Publish,
    /// The move of an inline comment, which writes the body back with the
    /// comment's mark moved.
    Reanchor,
    /// The change of a page's owner, which sends its body back as read.
    OwnerChange,
    /// The create of a page or blog post, published or as a draft, from a
    /// body the caller gives.
    Create,
    /// The create of a page from a template's body.
    TemplateCreate,
}

impl BodyWrite {
    /// The verb of the refusal.
    fn verb(self) -> &'static str {
        match self {
            Self::Publish => "publish",
            Self::Document | Self::Reanchor => "write",
            Self::OwnerChange => "change the owner of",
            Self::Create | Self::TemplateCreate => "create",
        }
    }

    /// Whether the content is new: it has a title but no ID, and no reference
    /// or attachment of its own yet.
    fn creates(self) -> bool {
        matches!(self, Self::Create | Self::TemplateCreate)
    }

    /// What to do instead, given the words for the attachment(s) and the
    /// media, and the noun of the content.
    fn remedy(self, attachment: &str, it: &str, noun: &str) -> String {
        match self {
            Self::Document => {
                format!(
                    "Restore {attachment} and read the {noun} again, or remove {it} from the body"
                )
            }
            Self::Publish => format!("Restore {attachment} first, or remove {it} from the draft"),
            Self::Reanchor | Self::OwnerChange => {
                format!("Restore {attachment} first, or remove {it} from the {noun}")
            }
            Self::Create => format!(
                "Remove {it} from the body: a file for the {noun} to show can be uploaded to it \
                 once it is created, and added with a write"
            ),
            Self::TemplateCreate => format!("Remove {it} from the template"),
        }
    }

    /// What to do instead of creating from a body or template that names
    /// stored files: each way leaves media that show.
    fn stored_file_remedy(self, words: Words, noun: &str) -> String {
        let Words {
            it,
            in_place,
            namesake,
            ..
        } = words;
        let source = match self {
            Self::TemplateCreate => "template",
            _ => "body",
        };
        format!(
            "Either remove {it} from the {source} and add {it} with a write once the {noun} is \
             created, which keeps a link to {in_place}, or create the {noun} anyway and then \
             upload {namesake} to it"
        )
    }
}

/// What sends a comment's body to Confluence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentWrite<'a> {
    /// A new footer or inline comment on the page or blog post with this ID.
    Add(ConfluenceContentType, &'a str),
    /// A reply to the comment of this kind and ID.
    Reply(CommentKind, &'a str),
    /// A new body for the comment of this kind and ID.
    Edit(CommentKind, &'a str),
}

impl CommentWrite<'_> {
    /// What is refused: "comment on page 12345".
    fn action(self) -> String {
        match self {
            Self::Add(content_type, id) => format!("comment on {content_type} {id}"),
            Self::Reply(kind, id) => format!("reply to {kind} comment {id}"),
            Self::Edit(kind, id) => format!("edit {kind} comment {id}"),
        }
    }

    /// The words of the refusal and the warning for media counted by `words`.
    fn wording(self, words: Words) -> Wording {
        let Words {
            it,
            attachment,
            belongs,
            ..
        } = words;
        // A reply or an edit is given only the comment, so cannot say whether
        // that is on a page or a blog post.
        let unnamed = "page or blog post";
        // New content can show an attachment only of the page or blog post it
        // is posted on, so restoring one helps only if it is one of those.
        let restore = |content: &str| {
            format!(
                "If {attachment} {belongs} to the {content} commented on, restore {it} and read \
                 the body again; otherwise remove {it} from the body"
            )
        };
        match self {
            Self::Add(content_type, _) => Wording {
                body: "the comment's body",
                new: true,
                warns_before_sending: true,
                holder: format!("that {content_type}"),
                remedy: restore(content_type.noun()),
            },
            Self::Reply(..) => Wording {
                body: "the reply's body",
                new: true,
                warns_before_sending: true,
                holder: format!("the {unnamed} commented on"),
                remedy: restore(unnamed),
            },
            Self::Edit(..) => Wording {
                body: "the new body",
                new: false,
                warns_before_sending: true,
                holder: format!("the {unnamed} commented on"),
                remedy: format!(
                    "Restore {attachment} and read the comment again, or remove {it} from the body"
                ),
            },
        }
    }
}

/// The words of a message that depend on how many media it is about.
#[derive(Debug, Clone, Copy)]
struct Words {
    it: &'static str,
    its: &'static str,
    is: &'static str,
    attachment: &'static str,
    belongs: &'static str,
    broken: &'static str,
    /// Where the stored file(s) named are: "the attachment where it is".
    in_place: &'static str,
    /// What to upload to show the stored file(s) named.
    namesake: &'static str,
    /// That the media do not show.
    unseen: &'static str,
}

impl Words {
    fn of(count: usize) -> Self {
        if count == 1 {
            Self {
                it: "it",
                its: "its reference",
                is: "is",
                attachment: "the attachment",
                belongs: "belongs",
                broken: "a broken reference",
                in_place: "the attachment where it is",
                namesake: "a file of the same name",
                unseen: "it does not show",
            }
        } else {
            Self {
                it: "them",
                its: "their references",
                is: "are",
                attachment: "the attachments",
                belongs: "belong",
                broken: "broken references",
                in_place: "the attachments where they are",
                namesake: "files of the same names",
                unseen: "they do not show",
            }
        }
    }
}

/// The parts of a refusal or a warning that depend on what sends the body.
#[derive(Debug)]
struct Wording {
    /// What holds the media: "its body".
    body: &'static str,
    /// Whether the content is new, so that it has no reference of its own to
    /// lose.
    new: bool,
    /// Whether the warning is shown before a request that may yet fail, so
    /// says what Confluence does rather than what is done.
    warns_before_sending: bool,
    /// What a file kept by name alone would be an attachment of.
    holder: String,
    /// What to do instead.
    remedy: String,
}

/// A media node of a body that names no attachment Confluence can find.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UnknownMedia {
    /// What the node shows, with its article: "an image", "an inline file".
    kind: &'static str,
    /// The file name Confluence's editor attribute `__fileName` gives, if
    /// any, other than [`UNKNOWN_ATTACHMENT`].
    name: Option<String>,
}

impl UnknownMedia {
    fn describe(&self) -> String {
        match &self.name {
            Some(name) => format!("{} named \"{name}\"", self.kind),
            None => self.kind.to_string(),
        }
    }
}

/// A media node of a body that names a stored file, which content that is
/// yet to be created does not have.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredFile {
    /// What the node shows, with its article: "an image", "an inline file".
    kind: &'static str,
    /// The file name Confluence's editor attribute `__fileName` gives, if
    /// any.
    name: Option<String>,
    /// The `id` of the file.
    id: String,
    /// The ID of the content the node's `collection` names, if it names one.
    content: Option<String>,
}

impl StoredFile {
    fn describe(&self) -> String {
        let file = match &self.name {
            Some(name) => format!("{} named \"{name}\"", self.kind),
            None => format!("{} with file ID \"{}\"", self.kind, self.id),
        };
        match &self.content {
            Some(content) => format!("{file} from content {content}"),
            None => file,
        }
    }
}

/// The media of a body that a check is about, each kind in document order.
#[derive(Debug, Default)]
struct Media {
    /// The media Confluence already could not find.
    unknown: Vec<UnknownMedia>,
    /// The other media that name a stored file.
    stored: Vec<StoredFile>,
}

/// Collects the [`Media`] of `nodes`. `parent` is the type of the node holding
/// them.
fn collect(nodes: &[AdfNode], parent: &str, out: &mut Media) {
    for node in nodes {
        let attrs = node.attrs.as_ref();
        let text = |key: &str| attrs.and_then(|a| a.get(key)).and_then(Value::as_str);
        // A `mediaSingle` shows an image, unless its file says it is not one.
        let image = text("__fileMimeType").is_none_or(|mime| mime.starts_with("image/"));
        let kind = match (node.node_type.as_str(), parent) {
            ("mediaInline", _) => Some("an inline file"),
            ("media", "mediaSingle") if image => Some("an image"),
            ("media", _) => Some("a file"),
            _ => None,
        };
        if let Some(kind) = kind {
            let name = text("__fileName")
                .filter(|name| !name.is_empty() && *name != UNKNOWN_ATTACHMENT)
                .map(ToString::to_string);
            match text("id") {
                Some(UNKNOWN_MEDIA_ID) => out.unknown.push(UnknownMedia { kind, name }),
                Some(id) if !id.is_empty() && media_names_a_file(&node.node_type, text("type")) => {
                    let content = text("collection")
                        .and_then(|collection| collection.strip_prefix("contentId-"))
                        .filter(|content| !content.is_empty())
                        .map(ToString::to_string);
                    out.stored.push(StoredFile {
                        kind,
                        name,
                        id: id.to_string(),
                        content,
                    });
                }
                _ => {}
            }
        }
        if let Some(content) = &node.content {
            collect(content, &node.node_type, out);
        }
    }
}

/// Lists `items`, one for each of some media, as a phrase: "an image", or
/// "2 media (an image and an inline file)".
fn list(items: &[String]) -> String {
    match items {
        [one] => one.clone(),
        [init @ .., last] => format!("{} media ({} and {last})", items.len(), init.join(", ")),
        [] => String::new(),
    }
}

/// Warns when `body`, written to `target` `page_id` under `--allow-mismatch`,
/// carries stored attachment media that does not belong to `page_id` (or any
/// stored attachment media when `other_site` is true).
///
/// External media (`type=external`) and `UNKNOWN_MEDIA_ID` (handled separately
/// by [`check_unknown_media`]) are ignored.
pub(crate) fn borrowed_media_warning(
    body: &AdfDocument,
    target: ConfluenceContentType,
    page_id: &str,
    other_site: bool,
) -> Option<String> {
    let borrowed: Vec<String> = media_of(body)
        .stored
        .into_iter()
        .filter(|file| other_site || file.content.as_deref() != Some(page_id))
        .map(|file| file.describe())
        .collect();
    if borrowed.is_empty() {
        return None;
    }
    let items = list(&borrowed);
    if other_site {
        Some(format!(
            "the body references attachment media from another site ({items}); those file IDs \
             will not resolve on this site — upload the files to {target} {page_id} and update \
             their `id` and `collection=contentId-{page_id}`"
        ))
    } else {
        Some(format!(
            "the body references attachment media not attached to {target} {page_id} ({items}); \
             Confluence links to them where they live (they vanish if removed there and require \
             view access to that content) — upload copies to {target} {page_id} and update their \
             `id` and `collection=contentId-{page_id}` to own them"
        ))
    }
}

/// Checks `body`, which `write` sends to Confluence, for media whose
/// attachment Confluence cannot find and, for a create, media that names any
/// stored file (see the [module docs](self)).
///
/// `target` names the page or blog post: its ID, or for a create the title it
/// is to be given.
///
/// Each unknown node would be stored as `UNKNOWN_ATTACHMENT`, losing the
/// reference it holds, and each stored file of a create by its name alone, on
/// content that has no such file. So the write or create is refused unless
/// `on_unknown` allows it, in which case a warning naming the media is
/// returned for each of the two kinds the body holds. Needs no request, so
/// callers run it before any that writes.
///
/// An unknown node that still carries Confluence's `__fileName` (as in ADF
/// read raw) is refused too: Confluence would keep only the name, as an
/// attachment of the page written or created, which points a reference to
/// another page's attachment at this one's.
pub fn check_unknown_media(
    body: &AdfDocument,
    write: BodyWrite,
    content_type: ConfluenceContentType,
    target: &str,
    on_unknown: OnUnknownMedia,
) -> Result<Vec<String>> {
    let media = media_of(body);
    let (holder, target) = if write.creates() {
        ("the new", format!("\"{target}\""))
    } else {
        ("this", target.to_string())
    };
    let action = format!("{} {content_type} {target}", write.verb());
    let noun = content_type.noun();
    let mut findings = Vec::new();
    findings.extend(unknown_finding(&media.unknown, |words| Wording {
        body: "its body",
        new: write.creates(),
        warns_before_sending: write.creates(),
        holder: format!("{holder} {content_type}"),
        remedy: write.remedy(words.attachment, words.it, noun),
    }));
    // Content that exists keeps a link to a stored file; only new content
    // cannot.
    if write.creates() {
        findings.extend(stored_finding(&media.stored, write, content_type));
    }
    resolve(&action, findings, on_unknown)
}

/// [`check_unknown_media`] for the body of a comment, which `write` sends.
///
/// A new comment or reply would hold a broken reference, and an edit would
/// lose the one the comment has.
pub fn check_comment_unknown_media(
    body: &AdfDocument,
    write: CommentWrite<'_>,
    on_unknown: OnUnknownMedia,
) -> Result<Vec<String>> {
    let media = media_of(body);
    let finding = unknown_finding(&media.unknown, |words| write.wording(words));
    resolve(&write.action(), finding.into_iter().collect(), on_unknown)
}

/// The [`Media`] of `body`.
fn media_of(body: &AdfDocument) -> Media {
    let mut media = Media::default();
    collect(&body.content, &body.doc_type, &mut media);
    media
}

/// What a check found in a body, in the words of the refusal and the warning.
#[derive(Debug)]
struct Finding {
    /// How many media it is about.
    count: usize,
    /// What the refusal says of them, and what to do instead.
    refusal: String,
    /// What is said of them when they are sent regardless.
    warning: String,
    /// What the override does, where "unlink them" would not say it: a create
    /// whose stored files can be shown by an upload afterwards.
    anyway: Option<String>,
}

/// What to say of `media`, which Confluence cannot find, in the words
/// `wording` gives for their number. `None` when there are none.
fn unknown_finding(
    media: &[UnknownMedia],
    wording: impl FnOnce(Words) -> Wording,
) -> Option<Finding> {
    if media.is_empty() {
        return None;
    }
    let listed = list(&media.iter().map(UnknownMedia::describe).collect::<Vec<_>>());
    let words = Words::of(media.len());
    let Words {
        it,
        its,
        is,
        attachment,
        broken,
        ..
    } = words;
    let Wording {
        body,
        new,
        warns_before_sending,
        holder,
        remedy,
    } = wording(words);
    let by_name = if media.iter().any(|m| m.name.is_some()) {
        format!(
            " (or, where the body gives a file name, by that name alone, as an attachment of \
             {holder})"
        )
    } else {
        String::new()
    };
    // New content has no reference to lose: it would make a broken one.
    let harm = if new {
        format!("{broken} that restoring {attachment} would not repair")
    } else {
        format!("losing {its}, so restoring {attachment} would no longer bring {it} back")
    };
    let refusal = format!(
        "{body} holds {listed} whose attachment Confluence cannot find (one in the trash, \
         deleted, or on a page you cannot view), read as `id={UNKNOWN_MEDIA_ID}`. Confluence \
         would store {it} as `{UNKNOWN_ATTACHMENT}`{by_name}, {harm}. {remedy}"
    );
    // A request that may yet fail is warned of in the words of what
    // Confluence does rather than what was done. New content has no link to
    // lose.
    let warning = if warns_before_sending {
        let outcome = if new {
            format!("leaving {broken}")
        } else {
            format!("unlinking {it} for good")
        };
        format!(
            "Confluence stores {listed} whose attachment it cannot find as \
             `{UNKNOWN_ATTACHMENT}`{by_name}, {outcome}"
        )
    } else {
        format!(
            "{listed} whose attachment Confluence cannot find {is} stored as \
             `{UNKNOWN_ATTACHMENT}`{by_name}, unlinking {it} for good"
        )
    };
    Some(Finding {
        count: media.len(),
        refusal,
        warning,
        anyway: None,
    })
}

/// What to say of the stored files `media` names in the body a create of a
/// `content_type` sends. `None` when there are none.
fn stored_finding(
    media: &[StoredFile],
    write: BodyWrite,
    content_type: ConfluenceContentType,
) -> Option<Finding> {
    if media.is_empty() {
        return None;
    }
    let listed = list(&media.iter().map(StoredFile::describe).collect::<Vec<_>>());
    let words = Words::of(media.len());
    let Words {
        namesake, unseen, ..
    } = words;
    let noun = content_type.noun();
    // A JFM read gives no file name, so say where one is found.
    let names = if media
        .iter()
        .any(|m| m.name.is_none() && m.content.is_some())
    {
        " (listing the attachments of the content named, as YAML or JSON, gives each file ID's \
         name)"
    } else {
        ""
    };
    let remedy = write.stored_file_remedy(words, noun);
    Some(Finding {
        count: media.len(),
        refusal: format!(
            "its body holds {listed}, which the new {noun} would not show: it has no \
             attachments, and Confluence keeps such media on a create by file name alone, as \
             an attachment of the new {noun}, so a read gives `id={UNKNOWN_MEDIA_ID}`. \
             {remedy}{names}"
        ),
        warning: format!(
            "Confluence keeps {listed} on the new {noun} by file name alone, as an attachment \
             it does not have, so {unseen} until {namesake} {is} uploaded to it{names}",
            is = words.is
        ),
        anyway: Some(format!("To create the {noun} anyway")),
    })
}

/// Refuses `action`, which sends a body, or warns as `on_unknown` allows, when
/// there are `findings` about the body.
fn resolve(
    action: &str,
    findings: Vec<Finding>,
    on_unknown: OnUnknownMedia,
) -> Result<Vec<String>> {
    if findings.is_empty() {
        return Ok(Vec::new());
    }
    match on_unknown {
        OnUnknownMedia::Refuse(hint) => {
            let it = Words::of(findings.iter().map(|f| f.count).sum()).it;
            let anyway = findings
                .iter()
                .find_map(|f| f.anyway.clone())
                .unwrap_or_else(|| format!("To unlink {it} anyway"));
            let hint = hint
                .map(|hint| format!(". {anyway}, {hint}"))
                .unwrap_or_default();
            let refusals: Vec<&str> = findings.iter().map(|f| f.refusal.as_str()).collect();
            bail!("Refusing to {action}: {}{hint}", refusals.join(". Also, "))
        }
        OnUnknownMedia::Unlink => Ok(findings.into_iter().map(|f| f.warning).collect()),
    }
}

/// The `localId` an editor assigns before a node has a real one.
const NIL_LOCAL_ID: &str = "00000000-0000-0000-0000-000000000000";

/// Original `<ri:attachment>` elements matched from a page or blog post's
/// storage format for the `id=UNKNOWN_MEDIA_ID` media nodes of a body about to
/// be written (rust-works/jiraiya#532).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebuiltMedia {
    /// Raw `<ri:attachment ...>...</ri:attachment>` XML snippets in the
    /// document order of the body's `id=UNKNOWN_MEDIA_ID` media nodes.
    attachments: Vec<String>,
}

impl RebuiltMedia {
    /// Raw `<ri:attachment>` XML snippets in the document order of the body's
    /// `id=UNKNOWN_MEDIA_ID` media nodes.
    pub fn attachments(&self) -> &[String] {
        &self.attachments
    }
}

/// Whether `body` holds any `media` or `mediaInline` node with
/// `id=UNKNOWN_MEDIA_ID`.
pub fn has_unknown_media(body: &AdfDocument) -> bool {
    !media_of(body).unknown.is_empty()
}

/// Serializes `body` to JSON after removing `__fileName` from every
/// `id=UNKNOWN_MEDIA_ID` media node.
///
/// Removing `__fileName` makes Confluence's `atlas_doc_format` to `storage`
/// conversion emit `<ri:attachment ri:filename="UNKNOWN_ATTACHMENT">`
/// placeholders at every unresolved slot rather than a bare same-page file
/// name.
pub fn strip_unknown_media_filenames(body: &AdfDocument) -> Result<String> {
    let mut clone = body.clone();
    strip_filenames_in(&mut clone.content);
    serde_json::to_string(&clone).context("Failed to serialize ADF document")
}

/// Removes `__fileName` from `id=UNKNOWN_MEDIA_ID` media nodes in `nodes`.
fn strip_filenames_in(nodes: &mut [AdfNode]) {
    for node in nodes {
        if matches!(node.node_type.as_str(), "media" | "mediaInline") {
            if let Some(Value::Object(attrs)) = &mut node.attrs {
                if attrs.get("id").and_then(Value::as_str) == Some(UNKNOWN_MEDIA_ID) {
                    attrs.remove("__fileName");
                }
            }
        }
        if let Some(content) = &mut node.content {
            strip_filenames_in(content);
        }
    }
}

/// Checks `body` for `id=UNKNOWN_MEDIA_ID` media on a write to `current`,
/// rebuilding unchanged references from `current`'s storage format when
/// `on_unknown` refuses unlinking (rust-works/jiraiya#532).
///
/// Sends no request when `body` holds no unknown media, when `on_unknown` is
/// [`OnUnknownMedia::Unlink`], or when `current.body_adf` itself holds no
/// unknown media to match against.
pub async fn resolve_write_media(
    api: &dyn AtlassianApi,
    current: &ContentItem,
    body: &AdfDocument,
    write: BodyWrite,
    content_type: ConfluenceContentType,
    target: &str,
    on_unknown: OnUnknownMedia,
) -> Result<(Vec<String>, Option<RebuiltMedia>)> {
    if !has_unknown_media(body) {
        return Ok((Vec::new(), None));
    }
    let OnUnknownMedia::Refuse(hint) = on_unknown else {
        let warnings = check_unknown_media(body, write, content_type, target, on_unknown)?;
        return Ok((warnings, None));
    };
    let current_adf = current
        .body_adf
        .as_ref()
        .filter(|value| !value.is_null())
        .and_then(|value| serde_json::from_value::<AdfDocument>(value.clone()).ok());
    let Some(current_adf) = current_adf.filter(has_unknown_media) else {
        return check_unknown_media(body, write, content_type, target, on_unknown)
            .map(|warnings| (warnings, None));
    };
    let Some(storage) = api.get_storage_body(&current.id).await? else {
        return check_unknown_media(body, write, content_type, target, on_unknown)
            .map(|warnings| (warnings, None));
    };
    let rebuilt = plan_rebuilt_media(
        body,
        &current_adf,
        &storage,
        write,
        content_type,
        target,
        hint,
    )?;
    Ok((Vec::new(), Some(rebuilt)))
}

/// Matches `written`'s `id=UNKNOWN_MEDIA_ID` nodes against `current_adf` and
/// `current_storage`, returning the `<ri:attachment>` elements to splice on
/// send.
pub fn plan_rebuilt_media(
    written: &AdfDocument,
    current_adf: &AdfDocument,
    current_storage: &str,
    write: BodyWrite,
    content_type: ConfluenceContentType,
    target: &str,
    hint: Option<&'static str>,
) -> Result<RebuiltMedia> {
    let written_unknown: Vec<FileNode> = collect_file_nodes(written)
        .into_iter()
        .filter(|node| node.id == UNKNOWN_MEDIA_ID)
        .collect();
    if written_unknown.is_empty() {
        return Ok(RebuiltMedia {
            attachments: Vec::new(),
        });
    }
    let Some(candidates) = aligned_candidates(current_adf, current_storage) else {
        return check_unknown_media(
            written,
            write,
            content_type,
            target,
            OnUnknownMedia::Refuse(hint),
        )
        .map(|_| RebuiltMedia {
            attachments: Vec::new(),
        });
    };
    match match_subsequence(&written_unknown, &candidates) {
        SubsequenceMatch::Unique(attachments) => Ok(RebuiltMedia { attachments }),
        SubsequenceMatch::Unmatched(indices) => refuse_unmatched(
            &written_unknown,
            &indices,
            write,
            content_type,
            target,
            hint,
        ),
        SubsequenceMatch::Ambiguous {
            kept,
            total,
            kind,
            names,
        } => refuse_ambiguous(kept, total, kind, &names, write, content_type, target, hint),
    }
}

/// Replaces the `UNKNOWN_ATTACHMENT` `<ri:attachment>` placeholders in
/// `converted_storage` (converted from `written` after
/// [`strip_unknown_media_filenames`]) with `rebuilt`'s original
/// `<ri:attachment>` elements.
pub fn splice_rebuilt_media(
    written: &AdfDocument,
    converted_storage: &str,
    rebuilt: &RebuiltMedia,
) -> Result<String> {
    let files = collect_file_nodes(written);
    let slots = scan_storage_attachments(converted_storage);
    if files.len() != slots.len() {
        bail!(
            "Converted storage body holds {} `<ri:attachment>` element(s), but the ADF body has \
             {} stored-file media node(s)",
            slots.len(),
            files.len()
        );
    }
    let unknown_count = files.iter().filter(|f| f.id == UNKNOWN_MEDIA_ID).count();
    if unknown_count != rebuilt.attachments.len() {
        bail!(
            "Planned {} rebuilt media reference(s), but the ADF body holds {} unknown media \
             node(s)",
            rebuilt.attachments.len(),
            unknown_count
        );
    }
    let mut out = String::with_capacity(converted_storage.len());
    let mut cursor = 0;
    let mut replacements = rebuilt.attachments.iter();
    for (file, slot) in files.iter().zip(&slots) {
        if file.id != UNKNOWN_MEDIA_ID {
            continue;
        }
        if slot.filename.as_deref() != Some(UNKNOWN_ATTACHMENT) {
            bail!(
                "Converted storage `<ri:attachment>` at unresolved media slot carries {:?} \
                 instead of `{UNKNOWN_ATTACHMENT}`",
                slot.filename
            );
        }
        let replacement = replacements
            .next()
            .context("Missing rebuilt `<ri:attachment>` replacement")?;
        out.push_str(&converted_storage[cursor..slot.span.start]);
        out.push_str(replacement);
        cursor = slot.span.end;
    }
    out.push_str(&converted_storage[cursor..]);
    Ok(out)
}

/// Where a stored-file media node sits in ADF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaSlot {
    /// Inline `mediaInline`.
    Inline,
    /// Block `media` inside `mediaSingle`.
    Single,
    /// Block `media` inside `mediaGroup` (or another container).
    Group,
}

/// One stored-file media node collected from an [`AdfDocument`].
#[derive(Debug, Clone)]
struct FileNode {
    slot: MediaSlot,
    kind: &'static str,
    id: String,
    /// Raw `__fileName` editor attribute if non-empty (including
    /// [`UNKNOWN_ATTACHMENT`], so a placeholder name never matches a real file).
    raw_file_name: Option<String>,
    /// Display name for refusal messages (`None` for [`UNKNOWN_ATTACHMENT`]).
    display_name: Option<String>,
    /// Canonical non-editor attributes of the media node.
    signature: Map<String, Value>,
}

/// Collects every stored-file media node of `doc` in document order.
fn collect_file_nodes(doc: &AdfDocument) -> Vec<FileNode> {
    let mut out = Vec::new();
    collect_file_nodes_in(&doc.content, &doc.doc_type, &mut out);
    out
}

/// Walks `nodes` under `parent`, appending stored-file [`FileNode`]s to `out`.
fn collect_file_nodes_in(nodes: &[AdfNode], parent: &str, out: &mut Vec<FileNode>) {
    for node in nodes {
        let attrs = node.attrs.as_ref();
        let text = |key: &str| attrs.and_then(|a| a.get(key)).and_then(Value::as_str);
        let image = text("__fileMimeType").is_none_or(|mime| mime.starts_with("image/"));
        let slot_and_kind = match (node.node_type.as_str(), parent) {
            ("mediaInline", _) => Some((MediaSlot::Inline, "an inline file")),
            ("media", "mediaSingle") => {
                Some((MediaSlot::Single, if image { "an image" } else { "a file" }))
            }
            ("media", _) => Some((MediaSlot::Group, "a file")),
            _ => None,
        };
        if let Some((slot, kind)) = slot_and_kind {
            if let Some(map) = attrs.and_then(Value::as_object) {
                if let Some(id) = map.get("id").and_then(Value::as_str).filter(|id| {
                    !id.is_empty() && media_names_a_file(&node.node_type, text("type"))
                }) {
                    let raw_file_name = text("__fileName")
                        .filter(|name| !name.is_empty())
                        .map(str::to_string);
                    let display_name = raw_file_name
                        .as_deref()
                        .filter(|name| *name != UNKNOWN_ATTACHMENT)
                        .map(str::to_string);
                    out.push(FileNode {
                        slot,
                        kind,
                        id: id.to_string(),
                        raw_file_name,
                        display_name,
                        signature: media_signature(map),
                    });
                }
            }
        }
        if let Some(content) = &node.content {
            collect_file_nodes_in(content, &node.node_type, out);
        }
    }
}

/// Canonical non-editor attributes of a media node, ignoring `__*`, `null`,
/// empty `alt` text and blank/nil `localId`s so a JFM round-trip matches the
/// node it was read from.
fn media_signature(map: &Map<String, Value>) -> Map<String, Value> {
    let mut sorted = BTreeMap::new();
    for (key, value) in map {
        let blank_local_id = key == "localId" && matches!(value.as_str(), Some("" | NIL_LOCAL_ID));
        let empty_alt = key == "alt" && value.as_str() == Some("");
        if is_editor_attr(key) || value.is_null() || blank_local_id || empty_alt {
            continue;
        }
        sorted.insert(key.clone(), canonical_json(value));
    }
    sorted.into_iter().collect()
}

/// `value` with object keys sorted recursively.
fn canonical_json(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(canonical_json).collect()),
        Value::Object(map) => {
            let sorted: BTreeMap<_, _> = map
                .iter()
                .map(|(k, v)| (k.clone(), canonical_json(v)))
                .collect();
            Value::Object(sorted.into_iter().collect())
        }
        other => other.clone(),
    }
}

/// An unresolved media node on the current page paired with its `<ri:attachment>`
/// in storage format.
/// A child resource locator (`ri:page`, `ri:blog-post`, `ri:content-entity`)
/// and its identifying attributes (excluding `ri:version-at-save`).
type AttachmentLocator = (String, BTreeMap<String, String>);

/// `(filename, locators)` identifying which attachment a `<ri:attachment>`
/// element references.
type AttachmentTarget = (String, Vec<AttachmentLocator>);

#[derive(Debug)]
struct Candidate {
    node: FileNode,
    raw_xml: String,
    filename: String,
    /// `(filename, locator)` identifying which attachment is referenced, setting
    /// aside `ri:version-at-save`.
    target_key: AttachmentTarget,
}

/// Pairs `current_adf`'s stored-file media 1-to-1 with `current_storage`'s
/// `<ri:attachment>` elements, returning the recoverable unresolved candidates
/// or `None` when the two bodies do not align.
fn aligned_candidates(current_adf: &AdfDocument, current_storage: &str) -> Option<Vec<Candidate>> {
    let files = collect_file_nodes(current_adf);
    let attachments = scan_storage_attachments(current_storage);
    if files.len() != attachments.len() {
        return None;
    }
    let mut candidates = Vec::new();
    for (node, attachment) in files.into_iter().zip(attachments) {
        if let (Some(adf_name), Some(xml_name)) = (
            node.raw_file_name.as_deref(),
            attachment.filename.as_deref(),
        ) {
            if adf_name != xml_name {
                return None;
            }
        }
        if node.id != UNKNOWN_MEDIA_ID {
            continue;
        }
        let Some(filename) = attachment
            .filename
            .filter(|name| !name.is_empty() && name != UNKNOWN_ATTACHMENT)
        else {
            continue;
        };
        candidates.push(Candidate {
            node,
            raw_xml: attachment.raw,
            target_key: (filename.clone(), attachment.locators),
            filename,
        });
    }
    Some(candidates)
}

/// Whether `written` may keep `candidate`'s `<ri:attachment>`.
fn compatible(written: &FileNode, candidate: &Candidate) -> bool {
    written.slot == candidate.node.slot
        && written.signature == candidate.node.signature
        && written
            .raw_file_name
            .as_deref()
            .is_none_or(|name| name == candidate.filename)
}

/// Outcome of matching `written` unresolved nodes against `candidates`.
enum SubsequenceMatch {
    Unique(Vec<String>),
    Unmatched(Vec<usize>),
    Ambiguous {
        kept: usize,
        total: usize,
        kind: &'static str,
        names: Vec<String>,
    },
}

/// Matches `written` as an order-preserving subsequence of `candidates` in
/// `O(written.len() * candidates.len())` time, checking uniqueness of the
/// matched attachment targets.
fn match_subsequence(written: &[FileNode], candidates: &[Candidate]) -> SubsequenceMatch {
    let k = written.len();
    let m = candidates.len();
    let mut prefix = vec![vec![false; m + 1]; k + 1];
    prefix[0].fill(true);
    for j in 0..k {
        for i in 0..m {
            prefix[j + 1][i + 1] =
                prefix[j + 1][i] || (prefix[j][i] && compatible(&written[j], &candidates[i]));
        }
    }
    if !prefix[k][m] {
        return SubsequenceMatch::Unmatched(unmatched_indices(written, candidates));
    }
    let mut suffix = vec![vec![false; m + 1]; k + 1];
    suffix[k].fill(true);
    for j in (0..k).rev() {
        for i in (0..m).rev() {
            suffix[j][i] = suffix[j][i + 1]
                || (suffix[j + 1][i + 1] && compatible(&written[j], &candidates[i]));
        }
    }
    for j in 0..k {
        let valid: Vec<usize> = (0..m)
            .filter(|&i| {
                prefix[j][i] && compatible(&written[j], &candidates[i]) && suffix[j + 1][i + 1]
            })
            .collect();
        let first_key = &candidates[valid[0]].target_key;
        if valid
            .iter()
            .any(|&i| &candidates[i].target_key != first_key)
        {
            return build_ambiguous(&written[j], written, candidates, &valid);
        }
    }
    let mut chosen = Vec::with_capacity(k);
    let mut start = 0;
    for j in 0..k {
        if let Some(i) =
            (start..m).find(|&i| compatible(&written[j], &candidates[i]) && suffix[j + 1][i + 1])
        {
            chosen.push(candidates[i].raw_xml.clone());
            start = i + 1;
        }
    }
    SubsequenceMatch::Unique(chosen)
}

/// Builds [`SubsequenceMatch::Ambiguous`] for an indistinguishable subset around
/// `sample`.
fn build_ambiguous(
    sample: &FileNode,
    written: &[FileNode],
    candidates: &[Candidate],
    valid: &[usize],
) -> SubsequenceMatch {
    let same = |other: &FileNode| {
        other.slot == sample.slot
            && other.signature == sample.signature
            && other.raw_file_name == sample.raw_file_name
    };
    let kept = written.iter().filter(|w| same(w)).count();
    let total = candidates
        .iter()
        .filter(|c| same(&c.node))
        .count()
        .max(valid.len());
    let mut distinct: Vec<&Candidate> = Vec::new();
    for &i in valid {
        let cand = &candidates[i];
        if !distinct
            .iter()
            .any(|prev| prev.target_key == cand.target_key)
        {
            distinct.push(cand);
        }
    }
    let names = distinct
        .iter()
        .map(|cand| {
            let needs_locator = distinct
                .iter()
                .filter(|other| other.filename == cand.filename)
                .count()
                > 1;
            describe_ambiguous_target(cand, needs_locator)
        })
        .collect();
    SubsequenceMatch::Ambiguous {
        kept,
        total,
        kind: sample.kind,
        names,
    }
}

/// Formats `cand`'s target for an ambiguity refusal, appending its cross-page
/// locator when two candidates share `cand.filename`.
fn describe_ambiguous_target(cand: &Candidate, needs_locator: bool) -> String {
    let quoted = format!("{:?}", cand.filename);
    if !needs_locator || cand.target_key.1.is_empty() {
        return quoted;
    }
    let where_clauses: Vec<String> = cand.target_key.1.iter().map(format_locator).collect();
    format!("{quoted} {}", where_clauses.join(" "))
}

/// Formats one child `ri:*` locator of `<ri:attachment>` in plain words.
fn format_locator((tag, attrs): &AttachmentLocator) -> String {
    let space = attrs
        .get("ri:space-key")
        .map(|s| format!(" in space {s:?}"))
        .unwrap_or_default();
    match tag.as_str() {
        "ri:page" => {
            if let Some(title) = attrs.get("ri:content-title") {
                return format!("on page {title:?}{space}");
            }
        }
        "ri:blog-post" => {
            if let Some(title) = attrs.get("ri:content-title") {
                let day = attrs
                    .get("ri:posting-day")
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default();
                return format!("on blog post {title:?}{day}{space}");
            }
        }
        "ri:content-entity" => {
            if let Some(id) = attrs.get("ri:content-id") {
                return format!("on content {id}");
            }
        }
        _ => {}
    }
    let pairs: Vec<String> = attrs.iter().map(|(k, v)| format!("{k}={v:?}")).collect();
    format!("via <{tag} {}>", pairs.join(" "))
}

/// Finds a maximum-size order-preserving matching of `written` against
/// `candidates` and returns the indices in `written` that could not be matched.
fn unmatched_indices(written: &[FileNode], candidates: &[Candidate]) -> Vec<usize> {
    let k = written.len();
    let m = candidates.len();
    let mut dp = vec![vec![0usize; m + 1]; k + 1];
    for j in (0..k).rev() {
        for i in (0..m).rev() {
            let skip_w = dp[j + 1][i];
            let skip_c = dp[j][i + 1];
            let take = if compatible(&written[j], &candidates[i]) {
                1 + dp[j + 1][i + 1]
            } else {
                0
            };
            dp[j][i] = skip_w.max(skip_c).max(take);
        }
    }
    let mut unmatched = Vec::new();
    let (mut j, mut i) = (0, 0);
    while j < k {
        if i < m && compatible(&written[j], &candidates[i]) && dp[j][i] == 1 + dp[j + 1][i + 1] {
            j += 1;
            i += 1;
        } else if i < m && dp[j][i] == dp[j][i + 1] {
            i += 1;
        } else {
            unmatched.push(j);
            j += 1;
        }
    }
    unmatched
}

/// Formats the refusal for `indices` of `written_unknown` that had no match in
/// storage.
fn refuse_unmatched(
    written_unknown: &[FileNode],
    indices: &[usize],
    write: BodyWrite,
    content_type: ConfluenceContentType,
    target: &str,
    hint: Option<&'static str>,
) -> Result<RebuiltMedia> {
    let unknown: Vec<UnknownMedia> = indices
        .iter()
        .filter_map(|&idx| written_unknown.get(idx))
        .map(|node| UnknownMedia {
            kind: node.kind,
            name: node.display_name.clone(),
        })
        .collect();
    let action = format!("{} {content_type} {target}", write.verb());
    let noun = content_type.noun();
    let finding = unknown_finding(&unknown, |words| Wording {
        body: "its body",
        new: false,
        warns_before_sending: false,
        holder: format!("this {content_type}"),
        remedy: write.remedy(words.attachment, words.it, noun),
    });
    resolve(
        &action,
        finding.into_iter().collect(),
        OnUnknownMedia::Refuse(hint),
    )
    .map(|_| RebuiltMedia {
        attachments: Vec::new(),
    })
}

/// Formats the refusal when keeping `kept` of `total` indistinguishable
/// unresolved media leaves the attachment choice ambiguous.
#[allow(clippy::too_many_arguments)]
fn refuse_ambiguous(
    kept: usize,
    total: usize,
    kind: &'static str,
    names: &[String],
    write: BodyWrite,
    content_type: ConfluenceContentType,
    target: &str,
    hint: Option<&'static str>,
) -> Result<RebuiltMedia> {
    let action = format!("{} {content_type} {target}", write.verb());
    let noun = content_type.noun();
    let plural = match kind {
        "an image" => "images",
        "an inline file" => "inline files",
        _ => "files",
    };
    let choices = format!(
        "{} or {}",
        names[..names.len() - 1].join(", "),
        names[names.len() - 1]
    );
    let words = Words::of(kept);
    let hint = hint
        .map(|hint| format!(". To unlink {} anyway, {hint}", words.it))
        .unwrap_or_default();
    bail!(
        "Refusing to {action}: its body keeps {kept} of {total} unresolved {plural} that read \
         alike (`id={UNKNOWN_MEDIA_ID}`), so jiraiya cannot tell which stored attachment \
         reference ({choices}) to keep, and Confluence would store {} as `{UNKNOWN_ATTACHMENT}`, \
         losing {}. Restore the attachments and read the {noun} again, or keep all or none of \
         those {plural}{hint}",
        words.it,
        words.its
    )
}

// ── Storage XML `<ri:attachment>` scanner ────────────────────────────────

/// One `<ri:attachment>` element found in Confluence XHTML storage format.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StorageAttachment {
    /// Byte span of the whole `<ri:attachment .../>` or
    /// `<ri:attachment ...>...</ri:attachment>` element in the input string.
    span: Range<usize>,
    /// Verbatim XML slice `&storage[span]`.
    raw: String,
    /// Decoded `ri:filename` attribute value, if present.
    filename: Option<String>,
    /// Child resource locators (`ri:page`, `ri:blog-post`, `ri:content-entity`)
    /// with their attributes other than `ri:version-at-save`.
    locators: Vec<AttachmentLocator>,
}

/// Scans every `<ri:attachment>` element in `xml` outside XML comments and
/// `<![CDATA[...]]>` sections.
fn scan_storage_attachments(xml: &str) -> Vec<StorageAttachment> {
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(rel) = xml[pos..].find('<') {
        let start = pos + rel;
        if let Some(after) = skip_non_element(xml, start) {
            pos = after;
            continue;
        }
        if xml[start..].starts_with("</") {
            pos = find_tag_close(xml, start + 2, false);
            continue;
        }
        let Some(tag) = parse_start_tag(xml, start) else {
            pos = start + 1;
            continue;
        };
        if tag.name != "ri:attachment" {
            pos = tag.end;
            continue;
        }
        let filename = tag.attrs.get("ri:filename").cloned();
        if tag.self_closing {
            out.push(StorageAttachment {
                span: start..tag.end,
                raw: xml[start..tag.end].to_string(),
                filename,
                locators: Vec::new(),
            });
            pos = tag.end;
        } else {
            let (end, locators) = scan_attachment_body(xml, tag.end);
            out.push(StorageAttachment {
                span: start..end,
                raw: xml[start..end].to_string(),
                filename,
                locators,
            });
            pos = end;
        }
    }
    out
}

/// The URL of each image of `xml`, storage format: the `ri:value` of every
/// `<ri:url>` inside an `<ac:image>`, outside XML comments and
/// `<![CDATA[...]]>` sections.
pub(crate) fn storage_image_urls(xml: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let mut images = 0usize;
    let mut pos = 0;
    while let Some(rel) = xml[pos..].find('<') {
        let start = pos + rel;
        if let Some(after) = skip_non_element(xml, start) {
            pos = after;
            continue;
        }
        if let Some(rest) = xml[start..].strip_prefix("</") {
            let name_len = rest.bytes().take_while(|&b| is_xml_name_byte(b)).count();
            if &rest[..name_len] == "ac:image" {
                images = images.saturating_sub(1);
            }
            pos = find_tag_close(xml, start + 2, false);
            continue;
        }
        let Some(tag) = parse_start_tag(xml, start) else {
            pos = start + 1;
            continue;
        };
        if tag.name == "ac:image" && !tag.self_closing {
            images += 1;
        } else if tag.name == "ri:url" && images > 0 {
            urls.extend(tag.attrs.get("ri:value").cloned());
        }
        pos = tag.end;
    }
    urls
}

/// Skips an XML comment, CDATA section, processing instruction or `<!...>`
/// declaration starting at `start`, returning the byte index past it.
fn skip_non_element(xml: &str, start: usize) -> Option<usize> {
    let rest = &xml[start..];
    if let Some(after) = rest.strip_prefix("<!--") {
        return Some(after.find("-->").map_or(xml.len(), |i| start + 4 + i + 3));
    }
    if let Some(after) = rest.strip_prefix("<![CDATA[") {
        return Some(after.find("]]>").map_or(xml.len(), |i| start + 9 + i + 3));
    }
    if let Some(after) = rest.strip_prefix("<?") {
        return Some(after.find("?>").map_or(xml.len(), |i| start + 2 + i + 2));
    }
    if rest.starts_with("<!") {
        return Some(find_tag_close(xml, start + 2, true));
    }
    None
}

/// Finds the byte offset right after the closing `>` of a tag starting at `from`,
/// respecting quoted strings when `quoted` is `true`.
fn find_tag_close(xml: &str, from: usize, quoted: bool) -> usize {
    let bytes = xml.as_bytes();
    let mut i = from;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if quoted && (b == b'"' || b == b'\'') {
            quote = Some(b);
        } else if b == b'>' {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

/// A parsed XML start or empty-element tag.
struct ParsedTag<'a> {
    name: &'a str,
    attrs: BTreeMap<String, String>,
    self_closing: bool,
    end: usize,
}

/// Parses `<name ...>` or `<name .../>` starting at `start`.
fn parse_start_tag(xml: &str, start: usize) -> Option<ParsedTag<'_>> {
    let bytes = xml.as_bytes();
    if bytes.get(start) != Some(&b'<') {
        return None;
    }
    let name_start = start + 1;
    let mut i = name_start;
    while i < bytes.len() && is_xml_name_byte(bytes[i]) {
        i += 1;
    }
    if i == name_start {
        return None;
    }
    let name = &xml[name_start..i];
    let end = find_tag_close(xml, i, true);
    if end > bytes.len() || bytes.get(end.wrapping_sub(1)) != Some(&b'>') {
        return None;
    }
    let inner_end = end - 1;
    let self_closing = inner_end > i && bytes[inner_end - 1] == b'/';
    let attr_end = if self_closing {
        inner_end - 1
    } else {
        inner_end
    };
    let attrs = parse_xml_attrs(&xml[i..attr_end]);
    Some(ParsedTag {
        name,
        attrs,
        self_closing,
        end,
    })
}

/// Whether `b` may appear in an ASCII XML qualified tag or attribute name.
fn is_xml_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'_' | b'.')
}

/// Parses attributes from the slice between a tag's name and its closing `>` /
/// `/>`, decoding XML character references in attribute values.
fn parse_xml_attrs(raw: &str) -> BTreeMap<String, String> {
    let bytes = raw.as_bytes();
    let mut attrs = BTreeMap::new();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && is_xml_name_byte(bytes[i]) {
            i += 1;
        }
        if i == key_start {
            i += 1;
            continue;
        }
        let key = &raw[key_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let Some(&quote @ (b'"' | b'\'')) = bytes.get(i) else {
            continue;
        };
        i += 1;
        let val_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        let value = decode_xml_entities(&raw[val_start..i]);
        if i < bytes.len() {
            i += 1;
        }
        attrs.insert(key.to_string(), value);
    }
    attrs
}

/// Scans from `after_open` (just past `<ri:attachment ...>`) to the matching
/// `</ri:attachment>`, collecting child `ri:*` locators along the way.
fn scan_attachment_body(xml: &str, after_open: usize) -> (usize, Vec<AttachmentLocator>) {
    let mut locators = Vec::new();
    let mut depth = 1usize;
    let mut pos = after_open;
    while let Some(rel) = xml[pos..].find('<') {
        let start = pos + rel;
        if let Some(after) = skip_non_element(xml, start) {
            pos = after;
            continue;
        }
        if let Some(rest) = xml[start..].strip_prefix("</") {
            let end = find_tag_close(xml, start + 2, false);
            let name_len = rest.bytes().take_while(|&b| is_xml_name_byte(b)).count();
            if &rest[..name_len] == "ri:attachment" {
                depth -= 1;
                if depth == 0 {
                    return (end, locators);
                }
            }
            pos = end;
            continue;
        }
        let Some(tag) = parse_start_tag(xml, start) else {
            pos = start + 1;
            continue;
        };
        if tag.name == "ri:attachment" && !tag.self_closing {
            depth += 1;
        } else if depth == 1 && tag.name.starts_with("ri:") {
            let mut locator = tag.attrs;
            locator.remove("ri:version-at-save");
            locators.push((tag.name.to_string(), locator));
        }
        pos = tag.end;
    }
    (xml.len(), locators)
}

/// Decodes XML predefined and numeric character references (`&amp;`, `&lt;`,
/// `&gt;`, `&quot;`, `&apos;`, `&#123;`, `&#x1A;`).
fn decode_xml_entities(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        let Some(semi) = after_amp.find(';') else {
            out.push_str(&rest[amp..]);
            return out;
        };
        let entity = &after_amp[..semi];
        if let Some(decoded) = decode_entity(entity) {
            out.push(decoded);
            rest = &after_amp[semi + 1..];
        } else {
            out.push('&');
            rest = after_amp;
        }
    }
    out.push_str(rest);
    out
}

/// Decodes the body between `&` and `;` of one XML character reference.
fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => {
            let hex = entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"));
            let code = match hex {
                Some(hex) if !hex.is_empty() => u32::from_str_radix(hex, 16).ok()?,
                None => entity.strip_prefix('#')?.parse::<u32>().ok()?,
                Some(_) => return None,
            };
            char::from_u32(code)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A body of the given ADF `content`.
    fn body(content: Value) -> AdfDocument {
        serde_json::from_value(json!({"version": 1, "type": "doc", "content": content})).unwrap()
    }

    /// An inline file, as Confluence reads one whose attachment is in the trash.
    fn trashed_inline(name: Option<&str>) -> Value {
        let mut attrs = json!({"id": UNKNOWN_MEDIA_ID, "collection": ""});
        if let Some(name) = name {
            attrs["__fileName"] = json!(name);
        }
        json!({"type": "paragraph", "content": [
            {"type": "text", "text": "See "},
            {"type": "mediaInline", "attrs": attrs}
        ]})
    }

    /// An image, as Confluence reads one whose attachment is in the trash.
    fn trashed_image() -> Value {
        json!({"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
            {"type": "media", "attrs": {
                "type": "file", "id": UNKNOWN_MEDIA_ID, "collection": "",
                "__fileMimeType": "image/png"
            }}
        ]})
    }

    fn refusal(body: &AdfDocument, hint: Option<&'static str>) -> String {
        check_unknown_media(
            body,
            BodyWrite::Document,
            ConfluenceContentType::Page,
            "12345",
            OnUnknownMedia::Refuse(hint),
        )
        .unwrap_err()
        .to_string()
    }

    #[test]
    fn media_confluence_can_find_pass() {
        let body = body(json!([
            {"type": "paragraph", "content": [
                {"type": "mediaInline", "attrs": {"id": "abc", "collection": "contentId-1"}},
                {"type": "mediaInline", "attrs": {"type": "external", "url": "https://example.com/a"}}
            ]},
            {"type": "mediaSingle", "content": [
                {"type": "media", "attrs": {"type": "file", "id": "def", "collection": "contentId-1"}}
            ]},
            {"type": "mediaSingle", "content": [
                {"type": "media", "attrs": {"type": "external", "url": "https://example.com/a.png"}}
            ]},
            {"type": "mediaSingle", "content": [{"type": "media"}]},
            {"type": "paragraph", "content": [{"type": "text", "text": UNKNOWN_MEDIA_ID}]}
        ]));
        for on_unknown in [OnUnknownMedia::Refuse(None), OnUnknownMedia::Unlink] {
            let warnings = check_unknown_media(
                &body,
                BodyWrite::Document,
                ConfluenceContentType::Page,
                "12345",
                on_unknown,
            )
            .unwrap();
            assert!(warnings.is_empty(), "{warnings:?}");
        }
    }

    #[test]
    fn an_unknown_inline_file_is_refused_by_name() {
        let message = refusal(
            &body(json!([trashed_inline(Some("note.txt"))])),
            Some("pass --unlink-media"),
        );
        assert_eq!(
            message,
            "Refusing to write page 12345: its body holds an inline file named \"note.txt\" \
             whose attachment Confluence cannot find (one in the trash, deleted, or on a page \
             you cannot view), read as `id=UNKNOWN_MEDIA_ID`. Confluence would store it as \
             `UNKNOWN_ATTACHMENT` (or, where the body gives a file name, by that name alone, as \
             an attachment of this page), losing its reference, so restoring the attachment would no \
             longer bring it back. Restore the attachment and read the page again, or remove it \
             from the body. To unlink it anyway, pass --unlink-media"
        );
    }

    #[test]
    fn an_unknown_image_is_refused() {
        let message = refusal(&body(json!([trashed_image()])), None);
        assert!(
            message.starts_with("Refusing to write page 12345: its body holds an image whose"),
            "{message}"
        );
        assert!(message.ends_with("or remove it from the body"), "{message}");
    }

    #[test]
    fn nested_unknown_media_are_each_listed_in_order() {
        let body = body(json!([
            trashed_image(),
            {"type": "table", "content": [{"type": "tableRow", "content": [
                {"type": "tableCell", "content": [trashed_inline(None)]}
            ]}]},
            {"type": "mediaGroup", "content": [
                {"type": "media", "attrs": {"type": "file", "id": UNKNOWN_MEDIA_ID, "collection": ""}}
            ]},
            {"type": "bulletList", "content": [{"type": "listItem", "content": [
                trashed_inline(Some(""))
            ]}]}
        ]));
        let message = refusal(&body, Some("set `unlink_media: true`"));
        assert!(
            message.contains(
                "its body holds 4 media (an image, an inline file, a file and an inline file) \
                 whose attachment"
            ),
            "{message}"
        );
        assert!(
            message.contains("Confluence would store them as"),
            "{message}"
        );
        assert!(
            message.ends_with(
                "remove them from the body. To unlink them anyway, set `unlink_media: true`"
            ),
            "{message}"
        );
    }

    #[test]
    fn a_blog_post_is_named_as_one() {
        let message = check_unknown_media(
            &body(json!([trashed_image()])),
            BodyWrite::Document,
            ConfluenceContentType::BlogPost,
            "777",
            OnUnknownMedia::Refuse(None),
        )
        .unwrap_err()
        .to_string();
        assert!(
            message.starts_with("Refusing to write blog post 777:"),
            "{message}"
        );
        assert!(message.contains("read the blog post again"), "{message}");
    }

    #[test]
    fn unlinking_warns_of_each_medium() {
        let one = check_unknown_media(
            &body(json!([trashed_image()])),
            BodyWrite::Document,
            ConfluenceContentType::Page,
            "12345",
            OnUnknownMedia::Unlink,
        )
        .unwrap();
        assert_eq!(
            one,
            [
                "an image whose attachment Confluence cannot find is stored as \
              `UNKNOWN_ATTACHMENT`, unlinking it for good"
            ]
        );
        let two = check_unknown_media(
            &body(json!([trashed_inline(Some("a.txt")), trashed_image()])),
            BodyWrite::Document,
            ConfluenceContentType::Page,
            "12345",
            OnUnknownMedia::Unlink,
        )
        .unwrap();
        assert_eq!(
            two,
            ["2 media (an inline file named \"a.txt\" and an image) whose attachment Confluence \
              cannot find are stored as `UNKNOWN_ATTACHMENT` (or, where the body gives a file \
              name, by that name alone, as an attachment of this page), unlinking them for good"]
        );
    }

    #[test]
    fn a_publish_and_a_reanchor_say_what_to_do_instead() {
        let body = body(json!([trashed_image()]));
        let message = |write| {
            check_unknown_media(
                &body,
                write,
                ConfluenceContentType::Page,
                "12345",
                OnUnknownMedia::Refuse(None),
            )
            .unwrap_err()
            .to_string()
        };
        let publish = message(BodyWrite::Publish);
        assert!(
            publish.starts_with("Refusing to publish page 12345:"),
            "{publish}"
        );
        assert!(
            publish.ends_with("Restore the attachment first, or remove it from the draft"),
            "{publish}"
        );
        let reanchor = message(BodyWrite::Reanchor);
        assert!(
            reanchor.starts_with("Refusing to write page 12345:"),
            "{reanchor}"
        );
        assert!(
            reanchor.ends_with("Restore the attachment first, or remove it from the page"),
            "{reanchor}"
        );
        let owner = message(BodyWrite::OwnerChange);
        assert!(
            owner.starts_with("Refusing to change the owner of page 12345:"),
            "{owner}"
        );
        assert!(
            owner.ends_with("Restore the attachment first, or remove it from the page"),
            "{owner}"
        );
    }

    #[test]
    fn a_create_names_the_title_and_says_the_new_page_would_be_broken() {
        let message = check_unknown_media(
            &body(json!([trashed_inline(Some("note.txt"))])),
            BodyWrite::Create,
            ConfluenceContentType::Page,
            "Copied page",
            OnUnknownMedia::Refuse(Some("pass --unlink-media")),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            message,
            "Refusing to create page \"Copied page\": its body holds an inline file named \
             \"note.txt\" whose attachment Confluence cannot find (one in the trash, deleted, \
             or on a page you cannot view), read as `id=UNKNOWN_MEDIA_ID`. Confluence would \
             store it as `UNKNOWN_ATTACHMENT` (or, where the body gives a file name, by that \
             name alone, as an attachment of the new page), a broken reference that restoring \
             the attachment would not repair. Remove it from the body: a file for the page to \
             show can be uploaded to it once it is created, and added with a write. To unlink \
             it anyway, pass --unlink-media"
        );
    }

    #[test]
    fn a_create_of_several_media_speaks_of_them_all() {
        let message = check_unknown_media(
            &body(json!([trashed_image(), trashed_image()])),
            BodyWrite::Create,
            ConfluenceContentType::BlogPost,
            "News",
            OnUnknownMedia::Refuse(None),
        )
        .unwrap_err()
        .to_string();
        assert!(
            message.starts_with("Refusing to create blog post \"News\": its body holds 2 media"),
            "{message}"
        );
        assert!(
            message.ends_with(
                "Confluence would store them as `UNKNOWN_ATTACHMENT`, broken references that \
                 restoring the attachments would not repair. Remove them from the body: a file \
                 for the blog post to show can be uploaded to it once it is created, and added \
                 with a write"
            ),
            "{message}"
        );
    }

    #[test]
    fn a_create_from_a_template_says_to_remove_the_media_from_it() {
        let message = check_unknown_media(
            &body(json!([trashed_image()])),
            BodyWrite::TemplateCreate,
            ConfluenceContentType::Page,
            "Retro",
            OnUnknownMedia::Refuse(None),
        )
        .unwrap_err()
        .to_string();
        assert!(
            message.starts_with("Refusing to create page \"Retro\":"),
            "{message}"
        );
        assert!(
            message.ends_with("would not repair. Remove it from the template"),
            "{message}"
        );
    }

    #[test]
    fn unlinking_on_a_create_warns_of_a_broken_reference() {
        let warnings = |body, write| {
            check_unknown_media(
                &body,
                write,
                ConfluenceContentType::Page,
                "Copied page",
                OnUnknownMedia::Unlink,
            )
            .unwrap()
        };
        assert_eq!(
            warnings(
                body(json!([trashed_inline(Some("a.txt"))])),
                BodyWrite::Create
            ),
            [
                "Confluence stores an inline file named \"a.txt\" whose attachment it cannot find \
              as `UNKNOWN_ATTACHMENT` (or, where the body gives a file name, by that name alone, \
              as an attachment of the new page), leaving a broken reference"
            ]
        );
        assert_eq!(
            warnings(
                body(json!([trashed_image(), trashed_image()])),
                BodyWrite::TemplateCreate
            ),
            ["Confluence stores 2 media (an image and an image) whose attachment it cannot find \
              as `UNKNOWN_ATTACHMENT`, leaving broken references"]
        );
    }

    #[test]
    fn a_single_media_that_is_not_an_image_is_a_file() {
        let video = body(json!([
            {"type": "mediaSingle", "content": [
                {"type": "media", "attrs": {"type": "file", "id": UNKNOWN_MEDIA_ID,
                    "collection": "", "__fileMimeType": "video/mp4"}}
            ]}
        ]));
        let message = refusal(&video, None);
        assert!(message.contains("its body holds a file whose"), "{message}");
    }

    #[test]
    fn the_placeholder_name_is_not_reported_as_a_file_name() {
        // As a comment reads an inline file Confluence stored as unknown.
        let body = body(
            json!([{"type": "mediaGroup", "content": [{"type": "media", "attrs": {
                "type": "file", "id": UNKNOWN_MEDIA_ID, "collection": "",
                "__fileName": UNKNOWN_ATTACHMENT
            }}]}]),
        );
        let message = refusal(&body, None);
        assert!(
            message.starts_with("Refusing to write page 12345: its body holds a file whose"),
            "{message}"
        );
        assert!(
            message.contains("would store it as `UNKNOWN_ATTACHMENT`, losing its reference"),
            "{message}"
        );
    }

    fn comment(body: &AdfDocument, write: CommentWrite<'_>) -> String {
        check_comment_unknown_media(
            body,
            write,
            OnUnknownMedia::Refuse(Some("pass --unlink-media")),
        )
        .unwrap_err()
        .to_string()
    }

    #[test]
    fn a_new_comment_is_refused_as_a_broken_reference() {
        let message = comment(
            &body(json!([trashed_inline(Some("note.txt"))])),
            CommentWrite::Add(ConfluenceContentType::BlogPost, "777"),
        );
        assert_eq!(
            message,
            "Refusing to comment on blog post 777: the comment's body holds an inline file \
             named \"note.txt\" whose attachment Confluence cannot find (one in the trash, \
             deleted, or on a page you cannot view), read as `id=UNKNOWN_MEDIA_ID`. Confluence \
             would store it as `UNKNOWN_ATTACHMENT` (or, where the body gives a file name, by \
             that name alone, as an attachment of that blog post), a broken reference that \
             restoring the attachment would not repair. If the attachment belongs to the blog \
             post commented on, restore it and read the body again; otherwise remove it from \
             the body. To unlink it anyway, pass --unlink-media"
        );
    }

    #[test]
    fn a_reply_names_the_comment_and_speaks_of_several_media() {
        let message = comment(
            &body(json!([trashed_image(), trashed_image()])),
            CommentWrite::Reply(CommentKind::Inline, "55"),
        );
        assert_eq!(
            message,
            "Refusing to reply to inline comment 55: the reply's body holds 2 media (an image \
             and an image) whose attachment Confluence cannot find (one in the trash, deleted, \
             or on a page you cannot view), read as `id=UNKNOWN_MEDIA_ID`. Confluence would \
             store them as `UNKNOWN_ATTACHMENT`, broken references that restoring the \
             attachments would not repair. If the attachments belong to the page or blog post \
             commented on, restore them and read the body again; otherwise remove them from the \
             body. To unlink them anyway, pass --unlink-media"
        );
    }

    #[test]
    fn a_comment_edit_is_refused_as_losing_the_reference() {
        let message = comment(
            &body(json!([trashed_inline(Some("note.txt"))])),
            CommentWrite::Edit(CommentKind::Footer, "55"),
        );
        assert_eq!(
            message,
            "Refusing to edit footer comment 55: the new body holds an inline file named \
             \"note.txt\" whose attachment Confluence cannot find (one in the trash, deleted, \
             or on a page you cannot view), read as `id=UNKNOWN_MEDIA_ID`. Confluence would \
             store it as `UNKNOWN_ATTACHMENT` (or, where the body gives a file name, by that \
             name alone, as an attachment of the page or blog post commented on), losing its \
             reference, so restoring the attachment would no longer bring it back. Restore the \
             attachment and read the comment again, or remove it from the body. To unlink it \
             anyway, pass --unlink-media"
        );
    }

    #[test]
    fn unlinking_in_a_comment_says_what_confluence_stores() {
        // The warning comes before a request that may fail, so it does not say
        // the media were unlinked.
        let body = body(json!([trashed_image()]));
        let warnings =
            |write| check_comment_unknown_media(&body, write, OnUnknownMedia::Unlink).unwrap();
        let new = "Confluence stores an image whose attachment it cannot find as \
                   `UNKNOWN_ATTACHMENT`, leaving a broken reference";
        assert_eq!(
            warnings(CommentWrite::Add(ConfluenceContentType::Page, "1")),
            [new]
        );
        assert_eq!(
            warnings(CommentWrite::Reply(CommentKind::Footer, "55")),
            [new]
        );
        assert_eq!(
            warnings(CommentWrite::Edit(CommentKind::Footer, "55")),
            [
                "Confluence stores an image whose attachment it cannot find as \
              `UNKNOWN_ATTACHMENT`, unlinking it for good"
            ]
        );
    }

    #[test]
    fn a_comment_of_media_confluence_can_find_passes() {
        let body = body(json!([{"type": "paragraph", "content": [
            {"type": "mediaInline", "attrs": {"id": "abc", "collection": "contentId-1"}}
        ]}]));
        let warnings = check_comment_unknown_media(
            &body,
            CommentWrite::Edit(CommentKind::Footer, "55"),
            OnUnknownMedia::Refuse(None),
        )
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// An inline file and an image as a healthy JFM read of page 111 gives
    /// them: their attachments' file IDs, and the page in `collection`.
    fn borrowed() -> AdfDocument {
        body(json!([
            {"type": "paragraph", "content": [{"type": "mediaInline", "attrs": {
                "id": "aaa", "collection": "contentId-111"
            }}]},
            {"type": "mediaSingle", "content": [{"type": "media", "attrs": {
                "type": "file", "id": "bbb", "collection": "contentId-111"
            }}]}
        ]))
    }

    fn create(
        body: &AdfDocument,
        write: BodyWrite,
        on_unknown: OnUnknownMedia,
    ) -> Result<Vec<String>> {
        check_unknown_media(
            body,
            write,
            ConfluenceContentType::Page,
            "Copied page",
            on_unknown,
        )
    }

    #[test]
    fn a_create_refuses_media_of_another_pages_attachments() {
        let message = create(
            &borrowed(),
            BodyWrite::Create,
            OnUnknownMedia::Refuse(Some("pass --unlink-media")),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            message,
            "Refusing to create page \"Copied page\": its body holds 2 media (an inline file \
             with file ID \"aaa\" from content 111 and an image with file ID \"bbb\" from \
             content 111), which the new page would not show: it has no attachments, and \
             Confluence keeps such media on a create by file name alone, as an attachment of \
             the new page, so a read gives `id=UNKNOWN_MEDIA_ID`. Either remove them from the \
             body and add them with a write once the page is created, which keeps a link to \
             the attachments where they are, or create the page anyway and then upload files \
             of the same names to it (listing the attachments of the content named, as YAML or \
             JSON, gives each file ID's name). To create the page anyway, pass --unlink-media"
        );
    }

    /// Raw ADF gives the file's name, so there is none to look up; a
    /// collection that names no content breaks on a create all the same.
    #[test]
    fn a_create_refuses_a_stored_file_whatever_its_collection() {
        for collection in ["", "some-name", "contentId-"] {
            let body = body(json!([{"type": "paragraph", "content": [
                {"type": "mediaInline", "attrs": {
                    "id": "aaa", "collection": collection, "__fileName": "note.txt"
                }}
            ]}]));
            let message = create(&body, BodyWrite::Create, OnUnknownMedia::Refuse(None))
                .unwrap_err()
                .to_string();
            assert!(
                message.starts_with(
                    "Refusing to create page \"Copied page\": its body holds an inline file \
                     named \"note.txt\", which the new page would not show:"
                ),
                "{message}"
            );
            assert!(
                message.ends_with(
                    "Either remove it from the body and add it with a write once the page is \
                     created, which keeps a link to the attachment where it is, or create the \
                     page anyway and then upload a file of the same name to it"
                ),
                "{message}"
            );
        }
    }

    #[test]
    fn a_create_refuses_each_form_of_stored_file_media() {
        let body = body(json!([
            {"type": "mediaGroup", "content": [
                {"type": "media", "attrs": {"type": "file", "id": "a", "collection": "contentId-1"}},
                {"type": "media", "attrs": {"type": "link", "id": "b", "collection": "contentId-1"}}
            ]},
            {"type": "paragraph", "content": [
                {"type": "mediaInline", "attrs": {"type": "image", "id": "c", "collection": ""}}
            ]}
        ]));
        let message = create(&body, BodyWrite::Create, OnUnknownMedia::Refuse(None))
            .unwrap_err()
            .to_string();
        assert!(
            message.contains(
                "its body holds 3 media (a file with file ID \"a\" from content 1, a file with \
                 file ID \"b\" from content 1 and an inline file with file ID \"c\")"
            ),
            "{message}"
        );
    }

    #[test]
    fn a_create_of_media_that_names_no_stored_file_passes() {
        let body = body(json!([
            {"type": "paragraph", "content": [
                {"type": "mediaInline", "attrs": {"type": "external", "url": "https://example.com/a"}},
                {"type": "mediaInline", "attrs": {"id": "", "collection": ""}}
            ]},
            {"type": "mediaSingle", "content": [{"type": "media", "attrs": {
                "type": "external", "url": "https://example.com/a.png", "id": "x"
            }}]},
            {"type": "mediaSingle", "content": [{"type": "media"}]}
        ]));
        for write in [BodyWrite::Create, BodyWrite::TemplateCreate] {
            let warnings = create(&body, write, OnUnknownMedia::Refuse(None)).unwrap();
            assert!(warnings.is_empty(), "{warnings:?}");
        }
    }

    /// Content that exists keeps a link to another page's attachment, so only
    /// a create is refused.
    #[test]
    fn a_write_or_comment_of_another_pages_media_passes() {
        for write in [BodyWrite::Document, BodyWrite::Publish, BodyWrite::Reanchor] {
            let warnings = create(&borrowed(), write, OnUnknownMedia::Refuse(None)).unwrap();
            assert!(warnings.is_empty(), "{warnings:?}");
        }
        for write in [
            CommentWrite::Add(ConfluenceContentType::Page, "1"),
            CommentWrite::Reply(CommentKind::Footer, "55"),
            CommentWrite::Edit(CommentKind::Footer, "55"),
        ] {
            let warnings =
                check_comment_unknown_media(&borrowed(), write, OnUnknownMedia::Refuse(None))
                    .unwrap();
            assert!(warnings.is_empty(), "{warnings:?}");
        }
    }

    #[test]
    fn a_template_create_says_to_remove_stored_files_from_the_template() {
        let message = create(
            &borrowed(),
            BodyWrite::TemplateCreate,
            OnUnknownMedia::Refuse(None),
        )
        .unwrap_err()
        .to_string();
        assert!(
            message.contains(
                "Either remove them from the template and add them with a write once the page \
                 is created"
            ),
            "{message}"
        );
    }

    #[test]
    fn unlinking_on_a_create_warns_that_stored_files_will_not_show() {
        let one = body(
            json!([{"type": "mediaSingle", "content": [{"type": "media", "attrs": {
                "type": "file", "id": "bbb", "collection": "contentId-111",
                "__fileName": "pic.png"
            }}]}]),
        );
        assert_eq!(
            create(&one, BodyWrite::Create, OnUnknownMedia::Unlink).unwrap(),
            [
                "Confluence keeps an image named \"pic.png\" from content 111 on the new page \
                 by file name alone, as an attachment it does not have, so it does not show \
                 until a file of the same name is uploaded to it"
            ]
        );
        assert_eq!(
            create(&borrowed(), BodyWrite::Create, OnUnknownMedia::Unlink).unwrap(),
            [
                "Confluence keeps 2 media (an inline file with file ID \"aaa\" from content \
                 111 and an image with file ID \"bbb\" from content 111) on the new page by \
                 file name alone, as an attachment it does not have, so they do not show until \
                 files of the same names are uploaded to it (listing the attachments of the \
                 content named, as YAML or JSON, gives each file ID's name)"
            ]
        );
    }

    /// One refusal speaks of both kinds, so the override is not given having
    /// been told of only one.
    #[test]
    fn a_create_refuses_unknown_and_stored_media_together() {
        let body = body(json!([
            trashed_image(),
            {"type": "paragraph", "content": [{"type": "mediaInline", "attrs": {
                "id": "aaa", "collection": "contentId-111", "__fileName": "note.txt"
            }}]}
        ]));
        let message = create(
            &body,
            BodyWrite::Create,
            OnUnknownMedia::Refuse(Some("pass --unlink-media")),
        )
        .unwrap_err()
        .to_string();
        assert!(
            message.starts_with(
                "Refusing to create page \"Copied page\": its body holds an image whose \
                 attachment Confluence cannot find"
            ),
            "{message}"
        );
        assert!(
            message.contains(
                "and added with a write. Also, its body holds an inline file named \
                 \"note.txt\" from content 111, which the new page would not show"
            ),
            "{message}"
        );
        assert!(
            message.ends_with("To create the page anyway, pass --unlink-media"),
            "{message}"
        );
        let warnings = create(&body, BodyWrite::Create, OnUnknownMedia::Unlink).unwrap();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[0].starts_with("Confluence stores an image"),
            "{warnings:?}"
        );
        assert!(
            warnings[1].starts_with("Confluence keeps an inline file"),
            "{warnings:?}"
        );
    }

    #[test]
    fn describing_no_media_is_empty() {
        assert_eq!(list(&[]), "");
    }

    // ── Storage rebuilding (rust-works/jiraiya#532) ──────────────────

    #[test]
    fn scans_attachments_and_skips_cdata_comments_pis_and_external_urls() {
        let xml = concat!(
            "<?xml version=\"1.0\"?>",
            "<!DOCTYPE html \"ignore <ri:attachment ri:filename='doc.png'/> >\" >",
            "<!-- <ri:attachment ri:filename=\"commented.png\"/> -->",
            "<ac:structured-macro ac:name=\"code\"><ac:plain-text-body>",
            "<![CDATA[<ac:image><ri:attachment ri:filename=\"in-code.png\"/></ac:image>]]>",
            "</ac:plain-text-body></ac:structured-macro>",
            "<ac:image><ri:url ri:value=\"https://example.com/ext.png\"/></ac:image>",
            "<p>3 < 4 and <123></p>",
            "<ac:image><ri:attachment flag ri:filename='a&gt;b/c&amp;\"d\"&#38;&#x2B;&#X2d;&bogus;&#x;&unclosed' ri:version-at-save=\"1\" /></ac:image>",
            "<p><ac:structured-macro ac:name=\"view-file\"><ac:parameter ac:name=\"name\">",
            "<ri:attachment ri:filename=\"cross.txt\" ri:version-at-save=\"2\">",
            "<ri:page ri:space-key=\"OTHER\" ri:content-title=\"Source &amp; Notes\" ri:version-at-save=\"5\" />",
            "<span>ignored</span>",
            "</ri:attachment>",
            "</ac:parameter></ac:structured-macro></p>",
            "<ac:image><ri:attachment ri:filename=\"blog.png\">",
            "<ri:blog-post ri:content-title=\"News\" ri:posting-day=\"2026/12/06\" />",
            "</ri:attachment></ac:image>",
        );
        let found = scan_storage_attachments(xml);
        assert_eq!(found.len(), 3, "{found:?}");
        assert_eq!(
            found[0].filename.as_deref(),
            Some("a>b/c&\"d\"&+-&bogus;&#x;&unclosed")
        );
        assert!(found[0].locators.is_empty());
        assert_eq!(found[1].filename.as_deref(), Some("cross.txt"));
        assert_eq!(found[1].locators.len(), 1);
        assert_eq!(found[1].locators[0].0, "ri:page");
        assert_eq!(
            found[1].locators[0]
                .1
                .get("ri:content-title")
                .map(String::as_str),
            Some("Source & Notes")
        );
        assert!(!found[1].locators[0].1.contains_key("ri:version-at-save"));
        assert_eq!(found[2].filename.as_deref(), Some("blog.png"));
        assert_eq!(found[2].locators[0].0, "ri:blog-post");
    }

    #[test]
    fn scanner_handles_unclosed_constructs_and_nested_attachments_without_panicking() {
        for xml in [
            "<!-- unclosed <ri:attachment ri:filename=\"a.png\"/>",
            "<![CDATA[ unclosed <ri:attachment ri:filename=\"a.png\"/>",
            "<?pi unclosed <ri:attachment ri:filename=\"a.png\"/>",
            "<ri:attachment ri:filename=\"unclosed-tag\"",
            "<ri:attachment flag=unquoted ri:filename=\"ok.png\">",
            "<ri:attachment ri:filename=\"outer.png\"><!-- c --><ri:attachment ri:filename=\"inner.png\"></ri:attachment></ri:attachment>",
        ] {
            let _ = scan_storage_attachments(xml);
        }
        let nested = "<ri:attachment ri:filename=\"outer.png\"><ri:attachment ri:filename=\"inner.png\"></ri:attachment></ri:attachment>";
        let found = scan_storage_attachments(nested);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].raw, nested);
    }

    #[test]
    fn strip_unknown_media_filenames_keeps_resolved_filenames_and_removes_unknown_ones() {
        let doc = body(json!([
            {"type": "paragraph", "content": [
                {"type": "mediaInline", "attrs": {
                    "id": UNKNOWN_MEDIA_ID, "collection": "", "__fileName": "trashed.txt"
                }},
                {"type": "mediaInline", "attrs": {
                    "id": "uuid-1", "collection": "contentId-1", "__fileName": "healthy.txt"
                }}
            ]},
            {"type": "mediaGroup", "content": [
                {"type": "media", "attrs": {
                    "type": "file", "id": UNKNOWN_MEDIA_ID, "collection": "", "__fileName": "card.pdf"
                }}
            ]}
        ]));
        let stripped: Value =
            serde_json::from_str(&strip_unknown_media_filenames(&doc).unwrap()).unwrap();
        assert!(stripped["content"][0]["content"][0]["attrs"]
            .get("__fileName")
            .is_none());
        assert_eq!(
            stripped["content"][0]["content"][1]["attrs"]["__fileName"],
            "healthy.txt"
        );
        assert!(stripped["content"][1]["content"][0]["attrs"]
            .get("__fileName")
            .is_none());
    }

    #[test]
    fn rebuilds_same_page_and_cross_page_media_and_splices_into_converted_storage() {
        let current_adf = body(json!([
            {"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
                {"type": "media", "attrs": {
                    "type": "file", "id": "uuid-kept", "collection": "contentId-12345",
                    "__fileName": "kept.png", "localId": ""
                }}
            ]},
            {"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
                {"type": "media", "attrs": {"type": "external", "url": "https://example.com/x.png"}}
            ]},
            trashed_inline(Some("cross.txt")),
            trashed_image(),
            {"type": "mediaGroup", "content": [
                {"type": "media", "attrs": {
                    "type": "file", "id": UNKNOWN_MEDIA_ID, "collection": "",
                    "__fileName": "card.pdf", "localId": NIL_LOCAL_ID
                }}
            ]}
        ]));
        let current_storage = concat!(
            "<ac:image><ri:attachment ri:filename=\"kept.png\" ri:version-at-save=\"1\" /></ac:image>",
            "<ac:image><ri:url ri:value=\"https://example.com/x.png\" /></ac:image>",
            "<p>See <ac:structured-macro ac:name=\"view-file\"><ac:parameter ac:name=\"name\">",
            "<ri:attachment ri:filename=\"cross.txt\" ri:version-at-save=\"1\"><ri:page ri:space-key=\"DOCS\" ri:content-title=\"Specs\" /></ri:attachment>",
            "</ac:parameter></ac:structured-macro></p>",
            "<ac:image><ri:attachment ri:filename=\"diagram.png\" ri:version-at-save=\"2\" /></ac:image>",
            "<p class=\"media-group\"><ac:structured-macro ac:name=\"view-file\"><ac:parameter ac:name=\"name\">",
            "<ri:attachment ri:filename=\"card.pdf\"><ri:content-entity ri:content-id=\"999\" /></ri:attachment>",
            "</ac:parameter></ac:structured-macro></p>",
        );
        // Written from JFM: inline and image lost `__*`, while `mediaGroup` kept
        // `__fileName` through `adf-unsupported`, and new text was added.
        let written = body(json!([
            {"type": "paragraph", "content": [{"type": "text", "text": "Edited intro"}]},
            {"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
                {"type": "media", "attrs": {"type": "file", "id": "uuid-kept", "collection": "contentId-12345"}}
            ]},
            trashed_inline(None),
            {"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
                {"type": "media", "attrs": {"type": "file", "id": UNKNOWN_MEDIA_ID, "collection": ""}}
            ]},
            {"type": "mediaGroup", "content": [
                {"type": "media", "attrs": {
                    "type": "file", "id": UNKNOWN_MEDIA_ID, "collection": "", "__fileName": "card.pdf"
                }}
            ]}
        ]));
        let rebuilt = plan_rebuilt_media(
            &written,
            &current_adf,
            current_storage,
            BodyWrite::Document,
            ConfluenceContentType::Page,
            "12345",
            Some("pass --unlink-media"),
        )
        .unwrap();
        assert_eq!(rebuilt.attachments().len(), 3);

        let converted = concat!(
            "<p>Edited intro</p>",
            "<ac:image><ri:attachment ri:filename=\"kept.png\" ri:version-at-save=\"1\" /></ac:image>",
            "<p>See <ac:structured-macro ac:name=\"view-file\"><ac:parameter ac:name=\"name\">",
            "<ri:attachment ri:filename=\"UNKNOWN_ATTACHMENT\" />",
            "</ac:parameter></ac:structured-macro></p>",
            "<ac:image><ri:attachment ri:filename=\"UNKNOWN_ATTACHMENT\" /></ac:image>",
            "<p class=\"media-group\"><ac:structured-macro ac:name=\"view-file\"><ac:parameter ac:name=\"name\">",
            "<ri:attachment ri:filename=\"UNKNOWN_ATTACHMENT\" />",
            "</ac:parameter></ac:structured-macro></p>",
        );
        let spliced = splice_rebuilt_media(&written, converted, &rebuilt).unwrap();
        assert!(
            spliced.contains(
                "<ri:attachment ri:filename=\"cross.txt\" ri:version-at-save=\"1\"><ri:page ri:space-key=\"DOCS\" ri:content-title=\"Specs\" /></ri:attachment>"
            ),
            "{spliced}"
        );
        assert!(
            spliced
                .contains("<ri:attachment ri:filename=\"diagram.png\" ri:version-at-save=\"2\" />"),
            "{spliced}"
        );
        assert!(
            spliced.contains(
                "<ri:attachment ri:filename=\"card.pdf\"><ri:content-entity ri:content-id=\"999\" /></ri:attachment>"
            ),
            "{spliced}"
        );
        assert!(!spliced.contains(UNKNOWN_ATTACHMENT), "{spliced}");
    }

    #[test]
    fn disambiguates_subset_by_kind_alt_filename_or_identical_target_and_refuses_ambiguous_subset()
    {
        let two_images_adf = body(json!([trashed_image(), trashed_image()]));
        let one_image_adf = body(json!([trashed_image()]));
        let different_storage = concat!(
            "<ac:image><ri:attachment ri:filename=\"first.png\" /></ac:image>",
            "<ac:image><ri:attachment ri:filename=\"second.png\" /></ac:image>",
        );
        let err = plan_rebuilt_media(
            &one_image_adf,
            &two_images_adf,
            different_storage,
            BodyWrite::Document,
            ConfluenceContentType::Page,
            "12345",
            Some("pass --unlink-media"),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "Refusing to write page 12345: its body keeps 1 of 2 unresolved images that read \
             alike (`id=UNKNOWN_MEDIA_ID`), so jiraiya cannot tell which stored attachment \
             reference (\"first.png\" or \"second.png\") to keep, and Confluence would store it \
             as `UNKNOWN_ATTACHMENT`, losing its reference. Restore the attachments and read the \
             page again, or keep all or none of those images. To unlink it anyway, pass \
             --unlink-media"
        );

        // Three inline files and keeping one exercises the comma-and-or list
        // and the inline-files plural without a hint.
        let three_inlines = body(json!([
            trashed_inline(None),
            trashed_inline(None),
            trashed_inline(None)
        ]));
        let one_inline = body(json!([trashed_inline(None)]));
        let three_storage = concat!(
            "<p><ri:attachment ri:filename=\"a.txt\" /></p>",
            "<p><ri:attachment ri:filename=\"b.txt\" /></p>",
            "<p><ri:attachment ri:filename=\"c.txt\" /></p>",
        );
        let err = plan_rebuilt_media(
            &one_inline,
            &three_inlines,
            three_storage,
            BodyWrite::Reanchor,
            ConfluenceContentType::Page,
            "12345",
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("keeps 1 of 3 unresolved inline files")
                && err.contains("(\"a.txt\", \"b.txt\" or \"c.txt\")"),
            "{err}"
        );

        // Two identical nodes pointing at the SAME attachment (even with
        // different `ri:version-at-save`) are unambiguous when one is deleted.
        let same_target_storage = concat!(
            "<ac:image><ri:attachment ri:filename=\"same.png\" ri:version-at-save=\"1\" /></ac:image>",
            "<ac:image><ri:attachment ri:filename=\"same.png\" ri:version-at-save=\"2\" /></ac:image>",
        );
        let rebuilt = plan_rebuilt_media(
            &one_image_adf,
            &two_images_adf,
            same_target_storage,
            BodyWrite::Document,
            ConfluenceContentType::Page,
            "12345",
            None,
        )
        .unwrap();
        assert_eq!(rebuilt.attachments().len(), 1);

        // Raw ADF `__fileName` disambiguates two inline files of different names.
        let two_named = body(json!([
            trashed_inline(Some("a.txt")),
            trashed_inline(Some("b.txt"))
        ]));
        let keep_b = body(json!([trashed_inline(Some("b.txt"))]));
        let two_inline_storage = concat!(
            "<p><ri:attachment ri:filename=\"a.txt\" /></p>",
            "<p><ri:attachment ri:filename=\"b.txt\" /></p>",
        );
        let rebuilt = plan_rebuilt_media(
            &keep_b,
            &two_named,
            two_inline_storage,
            BodyWrite::Document,
            ConfluenceContentType::Page,
            "12345",
            None,
        )
        .unwrap();
        assert_eq!(
            rebuilt.attachments(),
            ["<ri:attachment ri:filename=\"b.txt\" />"]
        );
    }

    #[test]
    fn refuses_unaligned_storage_placeholder_storage_and_unmatched_nodes() {
        let healthy_written = body(json!([{"type": "paragraph", "content": []}]));
        assert!(plan_rebuilt_media(
            &healthy_written,
            &healthy_written,
            "",
            BodyWrite::Document,
            ConfluenceContentType::Page,
            "12345",
            None,
        )
        .unwrap()
        .attachments()
        .is_empty());

        let current_adf = body(json!([trashed_inline(Some("real.txt"))]));
        // Count mismatch and `__fileName` mismatch both fall back to refusing.
        for bad_storage in [
            "",
            "<p><ri:attachment ri:filename=\"other.txt\" /></p>",
            "<p><ri:attachment ri:filename=\"UNKNOWN_ATTACHMENT\" /></p>",
        ] {
            let err = plan_rebuilt_media(
                &body(json!([trashed_inline(None)])),
                &current_adf,
                bad_storage,
                BodyWrite::Document,
                ConfluenceContentType::Page,
                "12345",
                None,
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains("Refusing to write page 12345"), "{err}");
        }

        // Keeping one existing image and adding one foreign inline file reports
        // only the unmatched inline file.
        let current = body(json!([trashed_image()]));
        let storage = "<ac:image><ri:attachment ri:filename=\"kept.png\" /></ac:image>";
        let mixed = body(json!([
            trashed_image(),
            trashed_inline(Some("foreign.txt"))
        ]));
        let err = plan_rebuilt_media(
            &mixed,
            &current,
            storage,
            BodyWrite::Document,
            ConfluenceContentType::Page,
            "12345",
            Some("pass --unlink-media"),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("an inline file named \"foreign.txt\"") && !err.contains("an image"),
            "{err}"
        );
    }

    #[test]
    fn splice_rebuilt_media_rejects_count_and_placeholder_mismatches() {
        let written = body(json!([trashed_image()]));
        let rebuilt = RebuiltMedia {
            attachments: vec!["<ri:attachment ri:filename=\"pic.png\" />".to_string()],
        };
        assert!(splice_rebuilt_media(&written, "<p>none</p>", &rebuilt).is_err());
        assert!(splice_rebuilt_media(
            &written,
            "<ac:image><ri:attachment ri:filename=\"not-placeholder.png\" /></ac:image>",
            &rebuilt,
        )
        .is_err());
        let empty = RebuiltMedia {
            attachments: Vec::new(),
        };
        assert!(splice_rebuilt_media(
            &written,
            "<ac:image><ri:attachment ri:filename=\"UNKNOWN_ATTACHMENT\" /></ac:image>",
            &empty,
        )
        .is_err());
    }

    #[test]
    fn media_signature_sorts_nested_data_objects_and_arrays() {
        let node_a = body(json!([{"type": "paragraph", "content": [{
            "type": "mediaInline",
            "attrs": {
                "id": UNKNOWN_MEDIA_ID,
                "collection": "",
                "data": {"b": [1, {"z": 2, "a": 3}], "a": true},
                "nullAttr": null
            }
        }]}]));
        let node_b = body(json!([{"type": "paragraph", "content": [{
            "type": "mediaInline",
            "attrs": {
                "collection": "",
                "id": UNKNOWN_MEDIA_ID,
                "data": {"a": true, "b": [1, {"a": 3, "z": 2}]}
            }
        }]}]));
        let rebuilt = plan_rebuilt_media(
            &node_b,
            &node_a,
            "<p><ri:attachment ri:filename=\"doc.pdf\" /></p>",
            BodyWrite::Document,
            ConfluenceContentType::Page,
            "12345",
            None,
        )
        .unwrap();
        assert_eq!(rebuilt.attachments().len(), 1);
    }

    #[test]
    fn jfm_round_trip_with_empty_alt_and_same_name_cross_page_ambiguity() {
        use crate::atlassian::convert::{adf_to_markdown, markdown_to_adf};

        // Confluence ADF often includes `"alt": ""` on `media` inside `mediaSingle`,
        // whereas JFM `![](){...}` omits empty `alt` on parse.
        let stored_with_empty_alt = body(json!([{
            "type": "mediaSingle",
            "attrs": {"layout": "center"},
            "content": [{
                "type": "media",
                "attrs": {
                    "type": "file",
                    "id": UNKNOWN_MEDIA_ID,
                    "collection": "",
                    "alt": ""
                }
            }]
        }]));
        let jfm = adf_to_markdown(&stored_with_empty_alt).unwrap();
        let reparsed = markdown_to_adf(&jfm).unwrap();
        let rebuilt = plan_rebuilt_media(
            &reparsed,
            &stored_with_empty_alt,
            "<ac:image><ri:attachment ri:filename=\"&lt;a&gt;&quot;&apos;&#x2F;.png\" /></ac:image>",
            BodyWrite::Document,
            ConfluenceContentType::Page,
            "12345",
            None,
        )
        .unwrap();
        assert_eq!(rebuilt.attachments().len(), 1);

        // Two images sharing `diagram.png` on different pages format distinct locators.
        let two_images = body(json!([trashed_image(), trashed_image()]));
        let one_image = body(json!([trashed_image()]));
        let cross_storage = concat!(
            "<ac:image><ri:attachment ri:filename=\"diagram.png\" /></ac:image>",
            "<ac:image><ri:attachment ri:filename=\"diagram.png\"><ri:page ri:space-key=\"ENG\" ri:content-title=\"Specs\" /></ri:attachment></ac:image>",
        );
        let err = plan_rebuilt_media(
            &one_image,
            &two_images,
            cross_storage,
            BodyWrite::Document,
            ConfluenceContentType::Page,
            "12345",
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("(\"diagram.png\" or \"diagram.png\" on page \"Specs\" in space \"ENG\")"),
            "{err}"
        );

        // Ambiguous `mediaGroup` files exercise `files` plural and blog-post / content-entity locators.
        let group_node = || {
            json!({
                "type": "mediaGroup",
                "content": [{
                    "type": "media",
                    "attrs": {"type": "file", "id": UNKNOWN_MEDIA_ID, "collection": ""}
                }]
            })
        };
        let two_groups = body(json!([group_node(), group_node(), group_node()]));
        let one_group = body(json!([group_node()]));
        let group_storage = concat!(
            "<p><ri:attachment ri:filename=\"card.pdf\"><ri:blog-post ri:content-title=\"News\" ri:posting-day=\"2026/05/01\" /></ri:attachment></p>",
            "<p><ri:attachment ri:filename=\"card.pdf\"><ri:content-entity ri:content-id=\"99\" /></ri:attachment></p>",
            "<p><ri:attachment ri:filename=\"card.pdf\"><ri:space ri:space-key=\"ENG\" /></ri:attachment></p>",
        );
        let group_err = plan_rebuilt_media(
            &one_group,
            &two_groups,
            group_storage,
            BodyWrite::Document,
            ConfluenceContentType::Page,
            "12345",
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(
            group_err.contains("keeps 1 of 3 unresolved files")
                && group_err.contains(
                    "(\"card.pdf\" on blog post \"News\" (2026/05/01), \"card.pdf\" on content 99 or \"card.pdf\" via <ri:space ri:space-key=\"ENG\">)"
                ),
            "{group_err}"
        );
    }

    #[tokio::test]
    async fn resolve_write_media_only_fetches_storage_when_both_sides_hold_unknown_media() {
        use crate::atlassian::api::ContentMetadata;
        use crate::atlassian::client::AtlassianClient;
        use crate::atlassian::confluence_api::ConfluenceApi;
        use crate::atlassian::jira_api::JiraApi;
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .and(query_param("body-format", "storage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "12345",
                "title": "T",
                "spaceId": "10",
                "status": "current",
                "version": {"number": 1},
                "body": {"storage": {
                    "representation": "storage",
                    "value": "<ac:image><ri:attachment ri:filename=\"pic.png\" /></ac:image>"
                }}
            })))
            .mount(&server)
            .await;

        let mk_client = || AtlassianClient::new(&server.uri(), "user@example.com", "tok").unwrap();
        let api = ConfluenceApi::new(mk_client());
        let no_storage = JiraApi::new(mk_client());

        let item_with = |body_adf: Option<Value>| ContentItem {
            id: "12345".to_string(),
            title: "T".to_string(),
            body_adf,
            metadata: ContentMetadata::Confluence {
                content_type: ConfluenceContentType::Page,
                space_key: "ENG".to_string(),
                status: Some("current".to_string()),
                version: Some(1),
                parent_id: None,
                live_doc: false,
            },
        };
        let healthy = body(json!([{"type": "paragraph", "content": []}]));
        let unknown = body(json!([trashed_image()]));

        // Healthy written body: 0 storage calls.
        let (warnings, rebuilt) = resolve_write_media(
            &api,
            &item_with(None),
            &healthy,
            BodyWrite::Document,
            ConfluenceContentType::Page,
            "12345",
            OnUnknownMedia::Refuse(None),
        )
        .await
        .unwrap();
        assert!(warnings.is_empty() && rebuilt.is_none());
        assert!(server.received_requests().await.unwrap().is_empty());

        // Unlink mode: returns warning with 0 storage calls.
        let (warnings, rebuilt) = resolve_write_media(
            &api,
            &item_with(serde_json::to_value(&unknown).ok()),
            &unknown,
            BodyWrite::Document,
            ConfluenceContentType::Page,
            "12345",
            OnUnknownMedia::Unlink,
        )
        .await
        .unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(rebuilt.is_none());
        assert!(server.received_requests().await.unwrap().is_empty());

        // Current page has no unknown media: refuses with 0 storage calls.
        assert!(resolve_write_media(
            &api,
            &item_with(serde_json::to_value(&healthy).ok()),
            &unknown,
            BodyWrite::Document,
            ConfluenceContentType::Page,
            "12345",
            OnUnknownMedia::Refuse(None),
        )
        .await
        .is_err());
        assert!(server.received_requests().await.unwrap().is_empty());

        // Both sides hold unknown media and storage matches: 1 storage call, returns rebuilt.
        let (warnings, rebuilt) = resolve_write_media(
            &api,
            &item_with(serde_json::to_value(&unknown).ok()),
            &unknown,
            BodyWrite::Document,
            ConfluenceContentType::Page,
            "12345",
            OnUnknownMedia::Refuse(None),
        )
        .await
        .unwrap();
        assert!(warnings.is_empty());
        assert_eq!(rebuilt.unwrap().attachments().len(), 1);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);

        // Backend without storage (`None`): refuses cleanly.
        assert!(resolve_write_media(
            &no_storage,
            &item_with(serde_json::to_value(&unknown).ok()),
            &unknown,
            BodyWrite::Document,
            ConfluenceContentType::Page,
            "12345",
            OnUnknownMedia::Refuse(None),
        )
        .await
        .is_err());
    }

    #[test]
    fn borrowed_media_warning_reports_only_foreign_or_cross_site_media() {
        let own_media = AdfDocument::from_json_str(
            r#"{"version":1,"type":"doc","content":[{"type":"mediaSingle","attrs":{"layout":"center"},"content":[{"type":"media","attrs":{"type":"file","id":"uuid-own","collection":"contentId-22222"}}]}]}"#,
        )
        .unwrap();
        assert_eq!(
            borrowed_media_warning(&own_media, ConfluenceContentType::Page, "22222", false),
            None
        );

        // Same numeric page_id on another site still warns.
        let cross_site =
            borrowed_media_warning(&own_media, ConfluenceContentType::Page, "22222", true).unwrap();
        assert!(cross_site.contains("another site"), "{cross_site}");
        assert!(cross_site.contains("uuid-own"), "{cross_site}");
        assert!(
            cross_site.contains("collection=contentId-22222"),
            "{cross_site}"
        );

        // Media from another page on the same site warns with its source content ID.
        let foreign = AdfDocument::from_json_str(
            r#"{"version":1,"type":"doc","content":[
                {"type":"mediaSingle","attrs":{"layout":"center"},"content":[{"type":"media","attrs":{"type":"file","id":"uuid-a","collection":"contentId-11111"}}]},
                {"type":"paragraph","content":[{"type":"mediaInline","attrs":{"id":"uuid-b","collection":"contentId-11111"}}]},
                {"type":"mediaSingle","attrs":{"layout":"center"},"content":[{"type":"media","attrs":{"type":"external","url":"https://example.com/pic.png"}}]},
                {"type":"mediaSingle","attrs":{"layout":"center"},"content":[{"type":"media","attrs":{"type":"file","id":"UNKNOWN_MEDIA_ID","collection":""}}]}
            ]}"#,
        )
        .unwrap();
        let warning =
            borrowed_media_warning(&foreign, ConfluenceContentType::Page, "22222", false).unwrap();
        assert!(warning.contains("2 media"), "{warning}");
        assert!(warning.contains("uuid-a"), "{warning}");
        assert!(warning.contains("uuid-b"), "{warning}");
        assert!(warning.contains("content 11111"), "{warning}");
        assert!(warning.contains("collection=contentId-22222"), "{warning}");
        assert!(!warning.contains("UNKNOWN_MEDIA_ID"), "{warning}");
    }

    #[test]
    fn storage_image_urls_are_those_of_images() {
        let storage = "<!-- <ac:image><ri:url ri:value=\"attachment:comment\"/></ac:image> -->\
            <![CDATA[<ac:image><ri:url ri:value=\"attachment:code\"/></ac:image>]]>\
            <p><ac:link><ri:url ri:value=\"attachment:link\"/></ac:link></p>\
            <ac:image ac:width=\"2\"><ri:url ri:value=\"attachment:a&amp;b.png\" /></ac:image>\
            <ac:image/><ri:url ri:value=\"attachment:loose\"/>\
            <ac:image><ri:url ri:value=\"https://example.com/x.png\"></ri:url></ac:image>\
            <p>1 < 2</p>";
        assert_eq!(
            storage_image_urls(storage),
            ["attachment:a&b.png", "https://example.com/x.png"]
        );
    }
}
