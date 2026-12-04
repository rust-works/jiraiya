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
//! Writing such a node back makes Confluence store it as
//! `<ri:attachment ri:filename="UNKNOWN_ATTACHMENT">`, so the reference is
//! lost: restoring the attachment no longer brings the media back
//! (rust-works/jiraiya#483). A create stores it the same way, so the new page
//! holds a broken reference (rust-works/jiraiya#530), and so does a comment
//! (rust-works/jiraiya#580).
//! [`check_unknown_media`] refuses such a write or create unless the caller
//! allows it, and [`check_comment_unknown_media`] such a comment.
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

use anyhow::{bail, Result};
use serde_json::Value;

use crate::atlassian::adf::{AdfDocument, AdfNode};
use crate::atlassian::adf_attr_schema::media_names_a_file;
use crate::atlassian::confluence_types::{CommentKind, ConfluenceContentType, PageStatus};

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
    /// The create of a published page or blog post from a body the caller
    /// gives.
    Create,
    /// The create of a draft page or blog post, which takes no uploads until
    /// it is published (rust-works/jiraiya#531).
    CreateDraft,
    /// The create of a page from a template's body.
    TemplateCreate,
}

impl BodyWrite {
    /// The create, from a body the caller gives, of content with `status`.
    #[must_use]
    pub fn create(status: PageStatus) -> Self {
        match status {
            PageStatus::Current => Self::Create,
            PageStatus::Draft => Self::CreateDraft,
        }
    }

    /// The verb of the refusal.
    fn verb(self) -> &'static str {
        match self {
            Self::Publish => "publish",
            Self::Document | Self::Reanchor => "write",
            Self::Create | Self::CreateDraft | Self::TemplateCreate => "create",
        }
    }

    /// Whether the content is new: it has a title but no ID, and no reference
    /// or attachment of its own yet.
    fn creates(self) -> bool {
        matches!(
            self,
            Self::Create | Self::CreateDraft | Self::TemplateCreate
        )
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
            Self::Reanchor => format!("Restore {attachment} first, or remove {it} from the {noun}"),
            Self::Create | Self::CreateDraft => {
                let ready = if self == Self::CreateDraft {
                    "published"
                } else {
                    "created"
                };
                format!(
                    "Remove {it} from the body: a file for the {noun} to show can be uploaded to \
                     it once it is {ready}, and added with a write"
                )
            }
            Self::TemplateCreate => format!("Remove {it} from the template"),
        }
    }

    /// What to do instead of creating from a body or template that names
    /// stored files: each way leaves media that show. A draft takes no
    /// uploads, so has only the first.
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
        let link = format!(
            "remove {it} from the {source} and add {it} with a write once the {noun} is \
             created, which keeps a link to {in_place}"
        );
        if self == Self::CreateDraft {
            format!("A draft takes no uploads, so {link}")
        } else {
            format!("Either {link}, or create the {noun} anyway and then upload {namesake} to it")
        }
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
        it,
        namesake,
        unseen,
        ..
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
    let shown = if write == BodyWrite::CreateDraft {
        format!("{unseen}: a draft takes no uploads, so write the body into it to link {it}")
    } else {
        format!(
            "{unseen} until {namesake} {is} uploaded to it",
            is = words.is
        )
    };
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
             it does not have, so {shown}{names}"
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

    /// A draft takes no uploads (rust-works/jiraiya#531), so neither refusal
    /// nor warning sends the user to one.
    #[test]
    fn a_draft_create_offers_no_upload() {
        assert_eq!(BodyWrite::create(PageStatus::Current), BodyWrite::Create);
        let draft = BodyWrite::create(PageStatus::Draft);
        assert_eq!(draft, BodyWrite::CreateDraft);
        let message = create(
            &borrowed(),
            draft,
            OnUnknownMedia::Refuse(Some("pass --unlink-media")),
        )
        .unwrap_err()
        .to_string();
        assert!(
            message.contains(
                "A draft takes no uploads, so remove them from the body and add them with a \
                 write once the page is created, which keeps a link to the attachments where \
                 they are (listing"
            ),
            "{message}"
        );
        assert!(!message.contains("upload files"), "{message}");
        assert!(
            message.ends_with("To create the page anyway, pass --unlink-media"),
            "{message}"
        );
        let warnings = create(&borrowed(), draft, OnUnknownMedia::Unlink).unwrap();
        assert!(
            warnings[0].contains(
                "so they do not show: a draft takes no uploads, so write the body into it"
            ),
            "{warnings:?}"
        );
        let unknown = create(
            &body(json!([trashed_image()])),
            draft,
            OnUnknownMedia::Refuse(None),
        )
        .unwrap_err()
        .to_string();
        assert!(
            unknown.ends_with("uploaded to it once it is published, and added with a write"),
            "{unknown}"
        );
    }

    #[test]
    fn describing_no_media_is_empty() {
        assert_eq!(list(&[]), "");
    }
}
