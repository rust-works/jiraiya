//! Guards a write, a create or a comment against media whose attachment
//! Confluence cannot find.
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

use anyhow::{bail, Result};
use serde_json::Value;

use crate::atlassian::adf::{AdfDocument, AdfNode};
use crate::atlassian::confluence_types::{CommentKind, ConfluenceContentType};

/// The `id` Confluence gives a media node whose attachment it cannot find.
pub const UNKNOWN_MEDIA_ID: &str = "UNKNOWN_MEDIA_ID";

/// The file name Confluence stores for media whose reference it could not
/// keep. A later read may give it as `__fileName`, though no file has it.
pub const UNKNOWN_ATTACHMENT: &str = "UNKNOWN_ATTACHMENT";

/// What to do with a body that holds media whose attachment Confluence cannot
/// find.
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
    /// The create of a page or blog post from a body the caller gives.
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
            Self::Reanchor => format!("Restore {attachment} first, or remove {it} from the {noun}"),
            Self::Create => format!(
                "Remove {it} from the body: a file for the {noun} to show can be uploaded to it \
                 once it is created, and added with a write"
            ),
            Self::TemplateCreate => format!("Remove {it} from the template"),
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
            Self::Add(content_type, id) => Wording {
                action: format!("comment on {content_type} {id}"),
                body: "the comment's body",
                new: true,
                warns_before_sending: true,
                holder: format!("that {content_type}"),
                remedy: restore(content_type.noun()),
            },
            Self::Reply(kind, id) => Wording {
                action: format!("reply to {kind} comment {id}"),
                body: "the reply's body",
                new: true,
                warns_before_sending: true,
                holder: format!("the {unnamed} commented on"),
                remedy: restore(unnamed),
            },
            Self::Edit(kind, id) => Wording {
                action: format!("edit {kind} comment {id}"),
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
            }
        } else {
            Self {
                it: "them",
                its: "their references",
                is: "are",
                attachment: "the attachments",
                belongs: "belong",
                broken: "broken references",
            }
        }
    }
}

/// The parts of a refusal or a warning that depend on what sends the body.
#[derive(Debug)]
struct Wording {
    /// What is refused: "write page 12345".
    action: String,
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

/// Collects the media of `nodes` that are unresolved, in document order.
/// `parent` is the type of the node holding them.
fn collect(nodes: &[AdfNode], parent: &str, out: &mut Vec<UnknownMedia>) {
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
        if let Some(kind) = kind.filter(|_| text("id") == Some(UNKNOWN_MEDIA_ID)) {
            let name = text("__fileName")
                .filter(|name| !name.is_empty() && *name != UNKNOWN_ATTACHMENT)
                .map(ToString::to_string);
            out.push(UnknownMedia { kind, name });
        }
        if let Some(content) = &node.content {
            collect(content, &node.node_type, out);
        }
    }
}

/// Lists `media` as a phrase: "an image", or "2 media (an image and an
/// inline file)".
fn describe(media: &[UnknownMedia]) -> String {
    let items: Vec<String> = media.iter().map(UnknownMedia::describe).collect();
    match items.as_slice() {
        [one] => one.clone(),
        [init @ .., last] => format!("{} media ({} and {last})", items.len(), init.join(", ")),
        [] => String::new(),
    }
}

/// Checks `body`, which `write` sends to Confluence, for media whose
/// attachment Confluence cannot find (see the [module docs](self)).
///
/// `target` names the page or blog post: its ID, or for a create the title it
/// is to be given.
///
/// Each such node would be stored as `UNKNOWN_ATTACHMENT`, losing the
/// reference it holds, so the write or create is refused unless `on_unknown`
/// allows it, in which case a warning naming the media is returned. Needs no
/// request, so callers run it before any that writes.
///
/// A node that still carries Confluence's `__fileName` (as in ADF read raw)
/// is refused too: Confluence would keep only the name, as an attachment of
/// the page written or created, which points a reference to another page's
/// attachment at this one's.
pub fn check_unknown_media(
    body: &AdfDocument,
    write: BodyWrite,
    content_type: ConfluenceContentType,
    target: &str,
    on_unknown: OnUnknownMedia,
) -> Result<Vec<String>> {
    check(body, on_unknown, |words| {
        let (holder, target) = if write.creates() {
            ("the new", format!("\"{target}\""))
        } else {
            ("this", target.to_string())
        };
        Wording {
            action: format!("{} {content_type} {target}", write.verb()),
            body: "its body",
            new: write.creates(),
            warns_before_sending: write.creates(),
            holder: format!("{holder} {content_type}"),
            remedy: write.remedy(words.attachment, words.it, content_type.noun()),
        }
    })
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
    check(body, on_unknown, |words| write.wording(words))
}

/// Refuses `body`, or warns of it as `on_unknown` allows, when it holds media
/// Confluence cannot find, in the words `wording` gives for their number.
fn check(
    body: &AdfDocument,
    on_unknown: OnUnknownMedia,
    wording: impl FnOnce(Words) -> Wording,
) -> Result<Vec<String>> {
    let mut media = Vec::new();
    collect(&body.content, &body.doc_type, &mut media);
    if media.is_empty() {
        return Ok(Vec::new());
    }
    let listed = describe(&media);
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
        action,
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
    match on_unknown {
        OnUnknownMedia::Refuse(hint) => {
            let hint = hint
                .map(|hint| format!(". To unlink {it} anyway, {hint}"))
                .unwrap_or_default();
            // New content has no reference to lose: it would make a broken one.
            let harm = if new {
                format!("{broken} that restoring {attachment} would not repair")
            } else {
                format!("losing {its}, so restoring {attachment} would no longer bring {it} back")
            };
            bail!(
                "Refusing to {action}: {body} holds {listed} whose attachment Confluence cannot \
                 find (one in the trash, deleted, or on a page you cannot view), read as \
                 `id={UNKNOWN_MEDIA_ID}`. Confluence would store {it} as \
                 `{UNKNOWN_ATTACHMENT}`{by_name}, {harm}. {remedy}{hint}"
            )
        }
        // The request may yet fail, so the warning says what Confluence does
        // rather than what was done. New content has no link to lose.
        OnUnknownMedia::Unlink if warns_before_sending => {
            let outcome = if new {
                format!("leaving {broken}")
            } else {
                format!("unlinking {it} for good")
            };
            Ok(vec![format!(
                "Confluence stores {listed} whose attachment it cannot find as \
                 `{UNKNOWN_ATTACHMENT}`{by_name}, {outcome}"
            )])
        }
        OnUnknownMedia::Unlink => Ok(vec![format!(
            "{listed} whose attachment Confluence cannot find {is} stored as \
             `{UNKNOWN_ATTACHMENT}`{by_name}, unlinking {it} for good"
        )]),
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

    #[test]
    fn describing_no_media_is_empty() {
        assert_eq!(describe(&[]), "");
    }
}
