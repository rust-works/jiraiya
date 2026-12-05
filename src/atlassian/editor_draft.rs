//! Guards a change to a published page or blog post against losing what its
//! draft in the Confluence editor holds (rust-works/jiraiya#485).
//!
//! Confluence overwrites that draft with content written through the API. A
//! version restore replaces its body at once. A write replaces its title, and
//! merges or replaces its body: the first write after an edit in the editor
//! was seen to merge it, and the next one to replace it, losing the edit. As
//! the API does not say which a write will do, any change to a published page
//! or blog post whose draft says something else is refused unless the caller
//! allows it. Setting or removing a status publishes a new version too, so it
//! is held to the same check; what that does to such a draft has not been
//! observed (rust-works/jiraiya#463).
//!
//! A command that asks before making the change checks once more after the
//! answer, as the draft may have been saved while the question waited
//! (rust-works/jiraiya#555; see [`crate::atlassian::recheck`]). Confluence
//! offers no update conditional on the draft, so a save between that check and
//! the update is still not seen.
//!
//! A live doc has nothing to publish by hand: Confluence publishes its edits
//! by itself, and was seen to do so without a new version number. Its refusal
//! says to wait and to read it again (rust-works/jiraiya#679; see
//! [`LiveDocDraftDiffers`]).
//!
//! The draft of a live doc follows its editor only after a while, and not at
//! all while someone types without a pause. A write sent then was seen to be
//! merged into the typing, but a version restore removed it from the editor,
//! and no version held it. So every restore of a live doc warns
//! (rust-works/jiraiya#680). So does every change of a live doc's owner, which
//! sends its body back.

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::atlassian::adf_compare::same_draft_body;
use crate::atlassian::api::{AtlassianApi, ContentItem, ContentMetadata};
use crate::atlassian::confluence_api::ConfluenceApi;
use crate::atlassian::confluence_types::{ConfluenceContentType, PageStatus, VersionRestore};

/// The draft of a published page or blog post in the Confluence editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorDraft {
    /// Its title.
    pub title: String,
    /// Its body, ADF JSON as Confluence sends it; `None` when it has none.
    pub body: Option<String>,
    /// Whether it is a live doc's. Confluence publishes the edits of a live
    /// doc by itself, and its editor has no control to publish or discard
    /// them (rust-works/jiraiya#679).
    pub live_doc: bool,
}

/// What to do with a change to a page or blog post whose editor draft differs
/// from it, or cannot be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnEditorDraft {
    /// Fail. The string, if any, tells the user how to make the change
    /// regardless.
    Refuse(Option<&'static str>),
    /// Make the change, with a warning.
    Overwrite,
}

/// The refusal of a change to a live doc whose editor draft differs from it.
///
/// Confluence publishes the edits in such a draft by itself, and can do so
/// without a new version number, so the reading the change was planned on goes
/// out of date although its version still matches (rust-works/jiraiya#736; see
/// [`crate::atlassian::recheck::LiveDocMovedOn`]).
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct LiveDocDraftDiffers(pub(crate) String);

/// The change an editor draft is checked against.
#[derive(Debug, Clone, Copy)]
enum DraftChange {
    /// A write of a new body, title or both.
    Write,
    /// A restore of this earlier version, with its title or without.
    Restore { version: u32, with_title: bool },
    /// Setting or removing the status, which publishes a new version.
    Status,
    /// A change of the owner, which sends the title and body back as read.
    Owner,
}

impl DraftChange {
    /// The change `restore` makes.
    fn of(restore: &VersionRestore) -> Self {
        Self::Restore {
            version: restore.version,
            with_title: restore.restored_title.is_some(),
        }
    }

    /// The change as the subject of a sentence.
    fn subject(self) -> &'static str {
        match self {
            Self::Write => "the write",
            Self::Restore { .. } => "the restore",
            Self::Status => "the status change",
            Self::Owner => "the owner change",
        }
    }

    /// The change as what is refused, for `target`.
    fn refused(self, target: &str) -> String {
        match self {
            Self::Write => format!("Refusing to write {target}"),
            Self::Restore { version, .. } => {
                format!("Refusing to restore version {version} of {target}")
            }
            Self::Status => format!("Refusing to change the status of {target}"),
            Self::Owner => format!("Refusing to change the owner of {target}"),
        }
    }

    /// What did not happen when the change is refused.
    fn nothing_done(self) -> &'static str {
        match self {
            Self::Write => "Nothing was written",
            Self::Restore { .. } => "Nothing was restored",
            Self::Status | Self::Owner => "Nothing was changed",
        }
    }

    /// What the user can do about the draft of a live doc.
    fn live_doc_remedy(self) -> String {
        let retry = match self {
            // The document written may be older than the edits it waits for.
            Self::Write => {
                "Wait, read it again and make the change on that reading: publishing those \
                 edits can leave the version number as it was, so a document read earlier can \
                 be out of date although its version matches"
            }
            // A restore replaces the body whatever was read before, so what
            // gets published meanwhile is worth a look first.
            Self::Restore { .. } => {
                "Wait, read what was published, then restore if you still want to"
            }
            Self::Status => "Wait, then change the status if you still want to",
            // The page is read again by the change itself.
            Self::Owner => "Wait, then change the owner",
        };
        format!(
            "it is a live doc, which has no Publish or Update button, as Confluence publishes \
             its edits by itself, about half a minute after they are made, and edits discarded \
             before that are in no version of it. {retry}. A draft that still differs after \
             that may only be out of date, as after a title restore"
        )
    }

    /// `. To … anyway, <hint>` for a refusal that can be overridden.
    fn anyway(self, hint: Option<&str>) -> String {
        let verb = match self {
            Self::Write => "write it",
            Self::Restore { .. } => "restore it",
            Self::Status => "change it",
            Self::Owner => "change the owner",
        };
        hint.map(|hint| format!(". To {verb} anyway, {hint}"))
            .unwrap_or_default()
    }
}

/// The published content a change is about to be made to.
struct Published<'a> {
    noun: &'static str,
    id: &'a str,
    title: &'a str,
    body: Option<&'a Value>,
    /// Whether it is a live doc, which is known although its draft is not read.
    live_doc: bool,
}

/// What a warning of an allowed change to a live doc adds.
const LIVE_DOC_DISCARDS: &str = ". It is a live doc: edits discarded before Confluence \
     publishes them are in no version of it";

/// Checks a write to `current`, the page or blog post `id` as it was read,
/// against its draft in the Confluence editor.
///
/// A draft page or blog post has no separate editor draft to lose (a write
/// updates it), so it is not checked, and neither is content without a draft.
/// Otherwise, when the editor's draft differs from `current` in its title or
/// its body, apart from what Confluence changes in a draft by itself, the
/// write is refused unless `on_draft` allows it, in which case the same is
/// returned as a warning. A draft that cannot be read is treated alike.
///
/// Returns the warnings to show with the write.
pub async fn check_write_draft(
    api: &dyn AtlassianApi,
    id: &str,
    current: &ContentItem,
    on_draft: OnEditorDraft,
) -> Result<Vec<String>> {
    let ContentMetadata::Confluence {
        content_type,
        status,
        live_doc,
        ..
    } = &current.metadata
    else {
        return Ok(Vec::new());
    };
    if status.as_deref() == Some(PageStatus::Draft.as_str()) {
        return Ok(Vec::new());
    }
    let published = Published {
        noun: content_type.noun(),
        id,
        title: &current.title,
        body: current.body_adf.as_ref(),
        live_doc: *live_doc,
    };
    let draft = api.get_editor_draft(id).await;
    report_draft(&published, draft, DraftChange::Write, on_draft)
}

/// [`check_write_draft`] for a change of the owner of published page `id`,
/// which sends it back as read, titled `title` and holding the ADF `body`.
///
/// Returns the warnings to show with the change. One of a live doc always has
/// one, as what is being typed in its editor is not in the draft yet.
pub(crate) async fn check_owner_draft(
    api: &ConfluenceApi,
    id: &str,
    title: &str,
    body: &str,
    live_doc: bool,
    on_draft: OnEditorDraft,
) -> Result<Vec<String>> {
    // A body that is not JSON is left as text, which no draft's body matches.
    let body = serde_json::from_str(body).unwrap_or_else(|_| Value::from(body));
    let content_type = ConfluenceContentType::Page;
    let published = Published {
        noun: content_type.noun(),
        id,
        title,
        body: Some(&body),
        live_doc,
    };
    let draft = api.editor_draft_of(content_type, id).await;
    let mut warnings = report_draft(&published, draft, DraftChange::Owner, on_draft)?;
    if live_doc {
        warnings.insert(0, live_doc_owner_warning(id));
    }
    Ok(warnings)
}

/// What every change of the owner of the live doc `id` warns of, as no check
/// can tell whether someone is typing in it.
fn live_doc_owner_warning(id: &str) -> String {
    format!(
        "page {id} is a live doc, and changing its owner sends its published body back. The \
         draft check does not see typed text before the editor has saved it in the draft, which \
         can take seconds, or as long as someone keeps typing, and a body sent through the API \
         can replace it. Make sure nobody is typing in it"
    )
}

/// Checks a planned restore of an earlier version of a page or blog post
/// against its draft in the Confluence editor, as [`check_write_draft`]
/// checks a write.
///
/// A restore without the version's title leaves the draft's title as it is, so
/// only a draft whose body differs is refused then.
///
/// Returns the warnings to show with the restore. A restore of a live doc
/// always has one, as what is being typed in its editor is not in the draft yet
/// and would be lost (rust-works/jiraiya#680).
pub async fn check_restore_draft(
    api: &ConfluenceApi,
    restore: &VersionRestore,
    on_draft: OnEditorDraft,
) -> Result<Vec<String>> {
    let content_type: ConfluenceContentType = restore.content_type;
    let id = restore.page_id.as_str();
    // A body that is not JSON is left as text, which no draft's body matches.
    let body = restore
        .current_body
        .as_deref()
        .map(|body| serde_json::from_str(body).unwrap_or_else(|_| Value::from(body)));
    let published = Published {
        noun: content_type.noun(),
        id,
        title: &restore.title,
        body: body.as_ref(),
        live_doc: restore.live_doc,
    };
    let draft = api.editor_draft_of(content_type, id).await;
    let mut warnings = report_draft(&published, draft, DraftChange::of(restore), on_draft)?;
    if restore.live_doc {
        warnings.insert(0, live_doc_restore_warning(published.noun, id));
    }
    Ok(warnings)
}

/// Checks setting or removing the status of the published page or blog post
/// `id` against its draft in the Confluence editor, as [`check_write_draft`]
/// checks a write: Confluence publishes a new version to change a status.
///
/// Returns the warnings to show with the change. A change to a live doc always
/// has one, as no check can tell whether someone is typing in it.
pub(crate) async fn check_status_draft(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    live_doc: bool,
    on_draft: OnEditorDraft,
) -> Result<Vec<String>> {
    let held = api.held_content(content_type, id).await?;
    // A body that is not JSON is left as text, which no draft's body matches.
    let body = held
        .body
        .as_deref()
        .map(|body| serde_json::from_str(body).unwrap_or_else(|_| Value::from(body)));
    let published = Published {
        noun: content_type.noun(),
        id,
        title: &held.title,
        body: body.as_ref(),
        live_doc,
    };
    let draft = api.editor_draft_of(content_type, id).await;
    let mut warnings = report_draft(&published, draft, DraftChange::Status, on_draft)?;
    if live_doc {
        warnings.insert(
            0,
            format!(
                "{} {id} is a live doc, and changing its status publishes a new version of it. \
                 What is being typed in its editor may not be saved yet, which no check sees, so \
                 make sure nobody is typing in it",
                content_type.noun()
            ),
        );
    }
    Ok(warnings)
}

/// What every restore of an earlier version of the live doc `id` warns of, as
/// no check can tell whether someone is typing in it.
fn live_doc_restore_warning(noun: &str, id: &str) -> String {
    format!(
        "{noun} {id} is a live doc, and a restore replaces its body in an open editor at once. \
         The draft check does not see typed text before the editor has saved it in the draft, \
         which can take seconds, or as long as someone keeps typing, and text replaced before \
         Confluence has published it is in no version. Make sure nobody is typing in it"
    )
}

/// Refuses `change` to `published`, or warns of it, as `on_draft` says, when
/// `draft`, its editor draft as read, differs from it or was not read.
fn report_draft(
    published: &Published<'_>,
    draft: Result<Option<EditorDraft>>,
    change: DraftChange,
    on_draft: OnEditorDraft,
) -> Result<Vec<String>> {
    let target = format!("{} {}", published.noun, published.id);
    let live_doc = published.live_doc || matches!(&draft, Ok(Some(draft)) if draft.live_doc);
    let for_good = if live_doc { LIVE_DOC_DISCARDS } else { "" };
    let difference = draft.and_then(|draft| match draft {
        Some(draft) => difference(published, &draft, change),
        None => Ok(None),
    });
    let difference = match difference {
        Ok(None) => return Ok(Vec::new()),
        Ok(Some(difference)) => difference,
        Err(err) => {
            return match on_draft {
                OnEditorDraft::Overwrite => Ok(vec![format!(
                    "the draft of {target} in the Confluence editor could not be read \
                     ({err:#}), so {} was not checked for unpublished changes it discards{for_good}",
                    change.subject()
                )]),
                OnEditorDraft::Refuse(hint) => Err(err.context(format!(
                    "The draft of {target} in the Confluence editor could not be read to see \
                     whether it holds unpublished changes. {}{}",
                    change.nothing_done(),
                    change.anyway(hint)
                ))),
            };
        }
    };
    let differs = format!(
        "differs from the published {} in {difference}",
        published.noun
    );
    match on_draft {
        OnEditorDraft::Overwrite => Ok(vec![format!(
            "the draft of {target} in the Confluence editor {differs}; {} can discard \
             unpublished changes it holds{for_good}",
            change.subject()
        )]),
        OnEditorDraft::Refuse(hint) => {
            let remedy = if live_doc {
                change.live_doc_remedy()
            } else {
                "publish or discard them in the Confluence editor first".to_string()
            };
            let refusal = format!(
                "{}: its draft in the Confluence editor {differs}, so it may hold unpublished \
                 changes, which {} can discard. {}: {remedy}{}",
                change.refused(&target),
                change.subject(),
                change.nothing_done(),
                change.anyway(hint)
            );
            if live_doc {
                Err(LiveDocDraftDiffers(refusal).into())
            } else {
                Err(anyhow::Error::msg(refusal))
            }
        }
    }
}

/// How `draft` differs from `published`, as a phrase; `None` when it does not,
/// or differs only in a title that `change` leaves in the draft.
fn difference(
    published: &Published<'_>,
    draft: &EditorDraft,
    change: DraftChange,
) -> Result<Option<String>> {
    let empty = json!({"version": 1, "type": "doc", "content": []});
    let draft_body = match draft.body.as_deref() {
        Some(body) => serde_json::from_str(body).context("Failed to parse the draft's ADF")?,
        None => empty.clone(),
    };
    let body_differs = !same_draft_body(
        published
            .body
            .filter(|body| !body.is_null())
            .unwrap_or(&empty),
        &draft_body,
        published.id,
    );
    let title = (draft.title != published.title).then(|| format!("its title ({:?})", draft.title));
    let keeps_title = matches!(
        change,
        DraftChange::Restore {
            with_title: false,
            ..
        }
    );
    Ok(match (title, body_differs) {
        (Some(title), true) => Some(format!("{title} and its body")),
        (Some(title), false) => (!keeps_title).then_some(title),
        (None, true) => Some("its body".to_string()),
        (None, false) => None,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use crate::atlassian::confluence_types::{
        ConfluenceVersionRestoreParams, ConfluenceVersionRestoreRequest,
    };
    use crate::atlassian::jira_api::JiraApi;
    use crate::test_support::{mount_editor_draft, paragraph_body};
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const REFUSE: OnEditorDraft = OnEditorDraft::Refuse(Some("pass --overwrite-editor-draft"));

    fn confluence(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "token").unwrap())
    }

    fn page(status: &str, content_type: ConfluenceContentType) -> ContentItem {
        ContentItem {
            id: "12345".to_string(),
            title: "Plan".to_string(),
            body_adf: Some(paragraph_body("Published.")),
            metadata: ContentMetadata::Confluence {
                content_type,
                space_key: "ENG".to_string(),
                status: Some(status.to_string()),
                version: Some(4),
                parent_id: None,
                live_doc: false,
            },
        }
    }

    /// Checks a write to published page 12345, whose draft is titled `title`
    /// and holds the paragraph `text`.
    async fn check(title: &str, text: &str, on_draft: OnEditorDraft) -> Result<Vec<String>> {
        let server = MockServer::start().await;
        mount_editor_draft(&server, "pages", "12345", title, &paragraph_body(text)).await;
        let confluence = confluence(&server);
        let api = confluence.content(ConfluenceContentType::Page);
        check_write_draft(
            &api,
            "12345",
            &page("current", ConfluenceContentType::Page),
            on_draft,
        )
        .await
    }

    #[tokio::test]
    async fn a_draft_that_says_the_same_passes() {
        let warnings = check("Plan", "Published.", REFUSE).await.unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[tokio::test]
    async fn a_draft_that_differs_is_refused_naming_what_differs() {
        for (title, text, differs) in [
            ("Plan", "Pending.", "in its body, so"),
            ("Plan B", "Published.", "in its title (\"Plan B\"), so"),
            (
                "Plan B",
                "Pending.",
                "in its title (\"Plan B\") and its body, so",
            ),
        ] {
            let err = check(title, text, REFUSE).await.unwrap_err().to_string();
            assert!(
                err.starts_with(
                    "Refusing to write page 12345: its draft in the Confluence editor differs \
                     from the published page"
                ),
                "{err}"
            );
            assert!(err.contains(differs), "{err}");
            assert!(
                err.ends_with(
                    "Nothing was written: publish or discard them in the Confluence editor \
                     first. To write it anyway, pass --overwrite-editor-draft"
                ),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn a_refusal_without_a_hint_offers_no_way_around() {
        let err = check("Plan", "Pending.", OnEditorDraft::Refuse(None))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.ends_with("in the Confluence editor first"), "{err}");
    }

    /// Serves page 12345's draft, titled `title` and holding the paragraph
    /// `text`, as a live doc's, in the shape Confluence Cloud sends it.
    async fn mount_live_doc_draft(server: &MockServer, title: &str, text: &str) {
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .and(query_param("get-draft", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "12345", "title": title, "status": "draft", "subtype": "live",
                "spaceId": "1", "version": {"number": 1},
                "body": {"atlas_doc_format": {"value": paragraph_body(text).to_string()}}
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_live_doc_is_not_told_to_publish_or_discard() {
        let server = MockServer::start().await;
        mount_live_doc_draft(&server, "Plan", "Pending.").await;
        let api = confluence(&server);

        let err = check_write_draft(
            &api,
            "12345",
            &page("current", ConfluenceContentType::Page),
            REFUSE,
        )
        .await
        .unwrap_err();
        assert!(err.is::<LiveDocDraftDiffers>());
        assert_eq!(
            err.to_string(),
            "Refusing to write page 12345: its draft in the Confluence editor differs from the \
             published page in its body, so it may hold unpublished changes, which the write can \
             discard. Nothing was written: it is a live doc, which has no Publish or Update \
             button, as Confluence publishes its edits by itself, about half a minute after they \
             are made, and edits discarded before that are in no version of it. Wait, read it \
             again and make the change on that reading: publishing those edits can leave the \
             version number as it was, so a document read earlier can be out of date although \
             its version matches. A draft that still differs after that may only be out of date, \
             as after a title restore. To write it anyway, pass --overwrite-editor-draft"
        );

        let published = paragraph_body("Published.").to_string();
        let err = check_restore_draft(&api, &restore(&published), REFUSE)
            .await
            .unwrap_err();
        assert!(err.is::<LiveDocDraftDiffers>());
        let err = err.to_string();
        assert!(
            err.ends_with(
                "Nothing was restored: it is a live doc, which has no Publish or Update button, \
                 as Confluence publishes its edits by itself, about half a minute after they are \
                 made, and edits discarded before that are in no version of it. Wait, read what \
                 was published, then restore if you still want to. A draft that still differs \
                 after that may only be out of date, as after a title restore. To restore it \
                 anyway, pass --overwrite-editor-draft"
            ),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_live_doc_draft_passes_or_warns_as_a_pages_does() {
        let server = MockServer::start().await;
        mount_live_doc_draft(&server, "Plan", "Published.").await;
        let api = confluence(&server);
        let current = page("current", ConfluenceContentType::Page);
        let warnings = check_write_draft(&api, "12345", &current, REFUSE)
            .await
            .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");

        let server = MockServer::start().await;
        mount_live_doc_draft(&server, "Plan", "Pending.").await;
        let api = confluence(&server);
        let warnings = check_write_draft(&api, "12345", &current, OnEditorDraft::Overwrite)
            .await
            .unwrap();
        assert_eq!(
            warnings,
            [
                "the draft of page 12345 in the Confluence editor differs from the published \
                 page in its body; the write can discard unpublished changes it holds. It is a \
                 live doc: edits discarded before Confluence publishes them are in no version \
                 of it"
            ]
        );
    }

    #[tokio::test]
    async fn every_restore_of_a_live_doc_warns() {
        // Issue rust-works/jiraiya#680: what is being typed is not in the draft
        // yet, so a draft that says the same does not show that nobody is.
        const TYPING: &str =
            "page 12345 is a live doc, and a restore replaces its body in an open editor at \
             once. The draft check does not see typed text before the editor has saved it in \
             the draft, which can take seconds, or as long as someone keeps typing, and text \
             replaced before Confluence has published it is in no version. Make sure nobody is \
             typing in it";
        let published = paragraph_body("Published.").to_string();
        let mut restore = restore(&published);
        restore.live_doc = true;

        let server = MockServer::start().await;
        mount_live_doc_draft(&server, "Plan", "Published.").await;
        let warnings = check_restore_draft(&confluence(&server), &restore, REFUSE)
            .await
            .unwrap();
        assert_eq!(warnings, [TYPING]);

        // A live doc without a draft is warned of too.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .and(query_param("get-draft", "true"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let warnings = check_restore_draft(&confluence(&server), &restore, REFUSE)
            .await
            .unwrap();
        assert_eq!(warnings, [TYPING]);

        // Over a differing draft, as well as the warning of that.
        let server = MockServer::start().await;
        mount_live_doc_draft(&server, "Plan", "Pending.").await;
        let warnings =
            check_restore_draft(&confluence(&server), &restore, OnEditorDraft::Overwrite)
                .await
                .unwrap();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert_eq!(warnings[0], TYPING);
        assert!(
            warnings[1].contains("the restore can discard")
                && warnings[1].ends_with("are in no version of it"),
            "{warnings:?}"
        );
    }

    #[tokio::test]
    async fn an_allowed_difference_is_a_warning() {
        let warnings = check("Plan", "Pending.", OnEditorDraft::Overwrite)
            .await
            .unwrap();
        assert_eq!(
            warnings,
            [
                "the draft of page 12345 in the Confluence editor differs from the published \
                 page in its body; the write can discard unpublished changes it holds"
            ]
        );
    }

    #[tokio::test]
    async fn a_draft_page_is_not_checked_and_sends_no_request() {
        let server = MockServer::start().await;
        let confluence = confluence(&server);
        let api = confluence.content(ConfluenceContentType::Page);
        let warnings = check_write_draft(
            &api,
            "12345",
            &page("draft", ConfluenceContentType::Page),
            REFUSE,
        )
        .await
        .unwrap();
        assert!(warnings.is_empty());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn content_without_a_draft_passes() {
        // A page published from a draft has none: Confluence answers 404.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .and(query_param("get-draft", "true"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        let confluence = confluence(&server);
        let api = confluence.content(ConfluenceContentType::Page);
        let warnings = check_write_draft(
            &api,
            "12345",
            &page("current", ConfluenceContentType::Page),
            REFUSE,
        )
        .await
        .unwrap();
        assert!(warnings.is_empty());
    }

    #[tokio::test]
    async fn an_answer_that_is_not_a_draft_passes() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "12345", "title": "Other", "status": "current", "spaceId": "1"
            })))
            .mount(&server)
            .await;
        let confluence = confluence(&server);
        let api = confluence.content(ConfluenceContentType::Page);
        let warnings = check_write_draft(
            &api,
            "12345",
            &page("current", ConfluenceContentType::Page),
            REFUSE,
        )
        .await
        .unwrap();
        assert!(warnings.is_empty());
    }

    /// Checks a write to page 12345 whose draft read answers `response`.
    async fn check_answered(
        response: ResponseTemplate,
        on_draft: OnEditorDraft,
    ) -> Result<Vec<String>> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .and(query_param("get-draft", "true"))
            .respond_with(response)
            .mount(&server)
            .await;
        let confluence = confluence(&server);
        let api = confluence.content(ConfluenceContentType::Page);
        check_write_draft(
            &api,
            "12345",
            &page("current", ConfluenceContentType::Page),
            on_draft,
        )
        .await
    }

    #[tokio::test]
    async fn a_draft_that_cannot_be_read_is_refused_unless_allowed() {
        let unparsable = ResponseTemplate::new(200).set_body_json(json!({
            "id": "12345", "title": "Plan", "status": "draft", "spaceId": "1",
            "body": {"atlas_doc_format": {"value": "not ADF"}}
        }));
        for response in [ResponseTemplate::new(403), unparsable] {
            let err = check_answered(response.clone(), REFUSE).await.unwrap_err();
            let err = format!("{err:#}");
            assert!(
                err.starts_with(
                    "The draft of page 12345 in the Confluence editor could not be read to see \
                     whether it holds unpublished changes. Nothing was written. To write it \
                     anyway, pass --overwrite-editor-draft: "
                ),
                "{err}"
            );

            let warnings = check_answered(response, OnEditorDraft::Overwrite)
                .await
                .unwrap();
            assert_eq!(warnings.len(), 1);
            assert!(
                warnings[0].contains("so the write was not checked for unpublished changes"),
                "{warnings:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_unread_draft_of_a_live_doc_is_warned_of_as_one() {
        // The content as read says it is a live doc, although its draft does
        // not get to (rust-works/jiraiya#680).
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .and(query_param("get-draft", "true"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let confluence = confluence(&server);
        let current = ContentItem {
            metadata: ContentMetadata::Confluence {
                content_type: ConfluenceContentType::Page,
                space_key: "ENG".to_string(),
                status: Some("current".to_string()),
                version: Some(4),
                parent_id: None,
                live_doc: true,
            },
            ..page("current", ConfluenceContentType::Page)
        };
        let warnings = check_write_draft(
            &confluence.content(ConfluenceContentType::Page),
            "12345",
            &current,
            OnEditorDraft::Overwrite,
        )
        .await
        .unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].ends_with(LIVE_DOC_DISCARDS), "{warnings:?}");

        let published = paragraph_body("Published.").to_string();
        let mut restore = restore(&published);
        restore.live_doc = true;
        let warnings = check_restore_draft(&confluence, &restore, OnEditorDraft::Overwrite)
            .await
            .unwrap();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[1].ends_with(LIVE_DOC_DISCARDS), "{warnings:?}");
    }

    #[tokio::test]
    async fn a_draft_with_no_body_matches_an_empty_page() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/blogposts/12345"))
            .and(query_param("get-draft", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "12345", "title": "Plan", "status": "draft", "spaceId": "1"
            })))
            .mount(&server)
            .await;
        let confluence = confluence(&server);
        let api = confluence.content(ConfluenceContentType::BlogPost);
        let mut empty = page("current", ConfluenceContentType::BlogPost);
        empty.body_adf = Some(Value::Null);
        let warnings = check_write_draft(&api, "12345", &empty, REFUSE)
            .await
            .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");

        // The blog post is named as one.
        let err = check_write_draft(
            &api,
            "12345",
            &page("current", ConfluenceContentType::BlogPost),
            REFUSE,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.starts_with("Refusing to write blog post 12345:"),
            "{err}"
        );
    }

    /// A restore of version 2 of page 12345, titled Plan, whose current body
    /// is `current_body`.
    fn restore(current_body: &str) -> VersionRestore {
        VersionRestore {
            content_type: ConfluenceContentType::Page,
            page_id: "12345".to_string(),
            title: "Plan".to_string(),
            restored_title: None,
            current_version: 4,
            version: 2,
            unchecked: None,
            current_body: Some(current_body.to_string()),
            live_doc: false,
            request: ConfluenceVersionRestoreRequest {
                operation_key: "restore",
                params: ConfluenceVersionRestoreParams {
                    version_number: 2,
                    message: None,
                    restore_title: false,
                },
            },
        }
    }

    #[tokio::test]
    async fn a_restore_over_a_draft_that_differs_is_refused_unless_allowed() {
        let server = MockServer::start().await;
        mount_editor_draft(
            &server,
            "pages",
            "12345",
            "Plan",
            &paragraph_body("Pending."),
        )
        .await;
        let api = confluence(&server);
        let restore = restore(&paragraph_body("Published.").to_string());

        let err = check_restore_draft(&api, &restore, REFUSE)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("Refusing to restore version 2 of page 12345: its draft"),
            "{err}"
        );
        assert!(err.contains("which the restore can discard"), "{err}");
        assert!(
            err.ends_with("To restore it anyway, pass --overwrite-editor-draft"),
            "{err}"
        );

        let warnings = check_restore_draft(&api, &restore, OnEditorDraft::Overwrite)
            .await
            .unwrap();
        assert!(
            warnings[0].contains("the restore can discard"),
            "{warnings:?}"
        );
    }

    #[tokio::test]
    async fn a_restore_over_a_draft_that_says_the_same_passes() {
        let server = MockServer::start().await;
        mount_editor_draft(
            &server,
            "pages",
            "12345",
            "Plan",
            &paragraph_body("Published."),
        )
        .await;
        let api = confluence(&server);
        let published = paragraph_body("Published.").to_string();
        let warnings = check_restore_draft(&api, &restore(&published), REFUSE)
            .await
            .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");

        // A published body that is not ADF matches no draft.
        let err = check_restore_draft(&api, &restore("not ADF"), REFUSE)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("in its body"), "{err}");
    }

    #[tokio::test]
    async fn a_title_alone_refuses_only_a_restore_that_restores_the_title() {
        let server = MockServer::start().await;
        let published = paragraph_body("Published.");
        mount_editor_draft(&server, "pages", "12345", "Plan B", &published).await;
        let api = confluence(&server);
        let mut restore = restore(&published.to_string());
        // Without the title, the draft keeps its own.
        let warnings = check_restore_draft(&api, &restore, REFUSE).await.unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");

        restore.restored_title = Some("Old".to_string());
        let err = check_restore_draft(&api, &restore, REFUSE)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("in its title (\"Plan B\"), so"), "{err}");
    }

    #[tokio::test]
    async fn the_page_api_reads_the_pages_draft() {
        let server = MockServer::start().await;
        mount_editor_draft(
            &server,
            "pages",
            "12345",
            "Plan",
            &paragraph_body("Pending."),
        )
        .await;
        let err = check_write_draft(
            &confluence(&server),
            "12345",
            &page("current", ConfluenceContentType::Page),
            REFUSE,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("in its body"), "{err}");
    }

    #[tokio::test]
    async fn jira_content_has_no_editor_draft() {
        let server = MockServer::start().await;
        let api = JiraApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "token").unwrap());
        assert!(api.get_editor_draft("PROJ-1").await.unwrap().is_none());
        let issue = ContentItem {
            id: "PROJ-1".to_string(),
            title: "S".to_string(),
            body_adf: None,
            metadata: ContentMetadata::Jira {
                status: None,
                issue_type: None,
                assignee: None,
                assignee_account_id: None,
                reporter: None,
                reporter_account_id: None,
                priority: None,
                labels: Vec::new(),
                parent: None,
            },
        };
        let warnings = check_write_draft(&api, "PROJ-1", &issue, REFUSE)
            .await
            .unwrap();
        assert!(warnings.is_empty());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_draft_request_that_cannot_be_sent_refuses_the_write() {
        // A port out of range, so that nothing is sent anywhere.
        let api = ConfluenceApi::new(
            AtlassianClient::new("http://127.0.0.1:99999", "u@t.com", "token").unwrap(),
        );
        let err = check_write_draft(
            &api,
            "12345",
            &page("current", ConfluenceContentType::Page),
            REFUSE,
        )
        .await
        .unwrap_err();
        let err = format!("{err:#}");
        assert!(
            err.contains("Failed to fetch the editor's draft of a Confluence page"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn server_data_center_is_left_to_refuse_the_write_itself() {
        let server = MockServer::start().await;
        let api = ConfluenceApi::new(crate::test_support::pat_client(&server.uri()));
        let draft = api
            .editor_draft_of(ConfluenceContentType::Page, "12345")
            .await
            .unwrap();
        assert!(draft.is_none());
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
