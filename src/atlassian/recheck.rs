//! What is checked again when a change to a Confluence page or blog post is
//! sent some time after it was checked: after a confirmation prompt, or after
//! an edit.
//!
//! Meanwhile the content may have been published, trashed or given an inline
//! comment, its draft in the Confluence editor may have been saved, a draft
//! may have been saved again, and a title may have been taken
//! (rust-works/jiraiya#555, rust-works/jiraiya#651, rust-works/jiraiya#652,
//! rust-works/jiraiya#663, rust-works/jiraiya#664). The content is read
//! again, once, and each check compares what is to be sent with what is there
//! now. An inline comment adds its mark to the stored body without making a
//! version, a draft stays at version 1 however often it is saved, and a live
//! doc's editor can publish what is typed without a new version
//! (rust-works/jiraiya#736), so no version conflict shows any of these.
//!
//! A permanent delete is checked the same way, as it cannot be undone: what it
//! was asked about must still be what it deletes (rust-works/jiraiya#700). So
//! is a purge of an attachment (rust-works/jiraiya#714).
//!
//! Confluence offers no update conditional on a draft, on a live doc's content
//! or on inline comments, and no restore or delete conditional on a version, so
//! a change made between this read and the request is still not seen.

use anyhow::Result;
use serde_json::{json, Value};

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_compare::{same_document, same_draft_body};
use crate::atlassian::adf_validated::ValidatedAdfDocument;
use crate::atlassian::api::{AtlassianApi, ContentItem, ContentMetadata};
use crate::atlassian::attachment_refs::AttachmentRefs;
use crate::atlassian::confluence_api::{
    ensure_discardable, AttachmentDeleteTarget, ConfluenceApi, ContentRemoval, HeldContent,
    RemovalSubject,
};
use crate::atlassian::confluence_media::{
    resolve_write_media, BodyWrite, OnUnknownMedia, RebuiltMedia,
};
use crate::atlassian::confluence_types::{
    ConfluenceContentType, ContentParent, PageStatus, PageUpdate, VersionRestore,
};
use crate::atlassian::editor_draft::{check_restore_draft, check_write_draft, OnEditorDraft};
use crate::atlassian::error::AtlassianError;
use crate::atlassian::inline_comment::{
    check_restore_anchors, check_write_anchors, check_write_anchors_after, keep_added_highlights,
    OnDetach,
};

/// What of the content a change replaces, and so what of a draft or a live doc
/// must be as it was when the change was planned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Replaced {
    /// Its title.
    pub title: bool,
    /// Its body.
    pub body: bool,
}

impl Replaced {
    /// The title and the body: what a change that was asked about is held to.
    pub const ALL: Self = Self {
        title: true,
        body: true,
    };
}

/// Checks a write of `new_body` to a page or blog post again, planned some
/// time ago on `read`, the content as it was then: [`reread_for_write`] of the
/// title and body, then [`check_write_of`] the content read.
///
/// Returns the warnings to show with the write.
pub async fn recheck_write(
    api: &dyn AtlassianApi,
    read: &ContentItem,
    new_body: &AdfDocument,
    on_detach: OnDetach,
    on_draft: OnEditorDraft,
) -> Result<Vec<String>> {
    let current = reread_for_write(api, read, Replaced::ALL).await?;
    check_write_of(api, &read.id, &current, new_body, on_detach, on_draft).await
}

/// [`recheck_write`], also re-matching any `id=UNKNOWN_MEDIA_ID` media in
/// `new_body` against the re-read content's storage format when `on_unknown`
/// refuses unlinking (rust-works/jiraiya#532).
///
/// A highlight added meanwhile is put on the body when `listed`, the document's
/// `comment_markers`, shows that it never had it (see
/// [`keep_added_highlights`]); the body to send is then returned too.
pub async fn recheck_write_with_media(
    api: &dyn AtlassianApi,
    read: &ContentItem,
    new_body: &AdfDocument,
    on_detach: OnDetach,
    on_draft: OnEditorDraft,
    on_unknown: OnUnknownMedia,
    listed: Option<&[String]>,
) -> Result<Rechecked> {
    let current = reread_for_write(api, read, Replaced::ALL).await?;
    let mut kept = keep_added_highlights(new_body, current.body_adf.as_ref(), listed);
    let body = match kept.body.take() {
        Some(adf) => Some(ValidatedAdfDocument::try_new_over(
            adf,
            None,
            &AttachmentRefs::of_doc(new_body),
        )?),
        None => None,
    };
    let new_body = body.as_deref().unwrap_or(new_body);
    let rebuilt = match &current.metadata {
        ContentMetadata::Confluence { content_type, .. } => {
            let (_, rebuilt) = resolve_write_media(
                api,
                &current,
                new_body,
                BodyWrite::Document,
                *content_type,
                &read.id,
                on_unknown,
            )
            .await?;
            rebuilt
        }
        ContentMetadata::Jira { .. } => None,
    };
    let mut warnings: Vec<String> = kept.note().into_iter().collect();
    warnings.extend(
        check_write_anchors_after(api, &read.id, &current, new_body, on_detach, &kept.unkept)
            .await?,
    );
    warnings.extend(check_write_draft(api, &read.id, &current, on_draft).await?);
    Ok(Rechecked {
        warnings,
        rebuilt,
        body,
    })
}

/// What [`recheck_write_with_media`] found.
#[derive(Debug)]
pub struct Rechecked {
    /// The warnings to show with the write.
    pub warnings: Vec<String>,
    /// The media to send as the storage format held it.
    pub rebuilt: Option<RebuiltMedia>,
    /// The body to send instead, when highlights were added to it.
    pub body: Option<ValidatedAdfDocument>,
}

/// Reads again the page or blog post that a write was planned on as `read`.
///
/// As the update would answer, one trashed or archived since is not written,
/// and content published since the version of `read` is a version conflict,
/// not a detached comment or an unpublished change.
///
/// A draft stays at version 1 however often it is saved, and publishing it
/// leaves it there, so no version shows either. Content read as a draft is
/// therefore refused when it has been published since, or when what the write
/// `replaced` of it says something else now (rust-works/jiraiya#663). Bodies
/// are compared as `same_draft_body` compares them: what an editor changes by
/// itself, and the highlight of an inline comment, which
/// [`check_write_anchors`] answers for, are set aside.
///
/// A live doc can be edited without a new version too, so one that says
/// something else in what is `replaced` is refused as a draft is
/// (rust-works/jiraiya#736).
pub async fn reread_for_write(
    api: &dyn AtlassianApi,
    read: &ContentItem,
    replaced: Replaced,
) -> Result<ContentItem> {
    let current = api.get_content(&read.id).await?;
    let (
        ContentMetadata::Confluence {
            content_type,
            status,
            version,
            live_doc,
            ..
        },
        ContentMetadata::Confluence {
            status: read_status,
            version: based_on,
            live_doc: read_live_doc,
            ..
        },
    ) = (&current.metadata, &read.metadata)
    else {
        return Ok(current);
    };
    let status = PageStatus::of_content(*content_type, &read.id, status.as_deref())?;
    if let (Some(based_on), Some(version)) = (*based_on, *version) {
        if version != based_on {
            return Err(AtlassianError::VersionConflict {
                content_type: *content_type,
                page_id: read.id.clone(),
                based_on,
                current: Some(version),
            }
            .into());
        }
    }
    if read_status.as_deref().and_then(PageStatus::parse) == Some(PageStatus::Draft) {
        check_draft_as_read(*content_type, read, &current, status, replaced)?;
    } else if *live_doc || *read_live_doc {
        check_live_doc_as_read(*content_type, read, &current, replaced)?;
    }
    Ok(current)
}

/// The refusal of a change to a draft that is no longer as it was when the
/// change was planned. Sending the same change again against that reading
/// cannot succeed.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct DraftMovedOn(String);

/// Fails with [`DraftMovedOn`] when the draft `read` is now `current`, whose
/// status is `status`, and no longer a draft, or differs in what is
/// `replaced` of it.
fn check_draft_as_read(
    content_type: ConfluenceContentType,
    read: &ContentItem,
    current: &ContentItem,
    status: PageStatus,
    replaced: Replaced,
) -> Result<()> {
    let noun = content_type.noun();
    let id = &read.id;
    if status != PageStatus::Draft {
        return Err(DraftMovedOn(format!(
            "Refusing to write {noun} {id}: it was a draft when the write was planned, and has \
             been published since. Publishing leaves it at the same version, so the write would \
             replace published content you have not been shown. Nothing was written: look at \
             the {noun}, then make the change again"
        ))
        .into());
    }
    let title = replaced.title && current.title != read.title;
    let body =
        replaced.body && !same_draft_bodies(read.body_adf.as_ref(), current.body_adf.as_ref(), id);
    if let Some(changed) = what_changed(title.then_some(current.title.as_str()), body) {
        return Err(DraftMovedOn(format!(
            "Refusing to write draft {noun} {id}: {changed} changed since the write was planned, \
             so the write was not planned on the draft as it is now. A draft stays at version 1 \
             however often it is saved, so no version conflict shows this. Nothing was written: \
             look at the draft, then make the change again"
        ))
        .into());
    }
    Ok(())
}

/// The refusal of a change to a live doc that no longer says what it did when
/// the change was planned. Sending the same change again against that reading
/// cannot succeed.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct LiveDocMovedOn(pub(crate) String);

/// What a refusal says of why a live doc changed at the same version.
const LIVE_DOC_PUBLISHES: &str = "It is a live doc, whose editor can publish what is typed \
     without a new version, so no version conflict shows this";

/// Fails with [`LiveDocMovedOn`] when the live doc `read` is now `current`, at
/// the same version, and differs in what is `replaced` of it.
fn check_live_doc_as_read(
    content_type: ConfluenceContentType,
    read: &ContentItem,
    current: &ContentItem,
    replaced: Replaced,
) -> Result<()> {
    let id = &read.id;
    let title = replaced.title && current.title != read.title;
    let body =
        replaced.body && !same_draft_bodies(read.body_adf.as_ref(), current.body_adf.as_ref(), id);
    if let Some(changed) = what_changed(title.then_some(current.title.as_str()), body) {
        let noun = content_type.noun();
        return Err(LiveDocMovedOn(format!(
            "Refusing to write {noun} {id}: {changed} changed since the write was planned, at the \
             same version. {LIVE_DOC_PUBLISHES}, and the write was not planned on the {noun} as \
             it is now. Nothing was written: read the {noun} again, then make the change on that \
             reading"
        ))
        .into());
    }
    Ok(())
}

/// Whether draft `id` has the same body as `read` and as `current`, read
/// again, as `same_draft_body` compares them. No body and an empty one are the
/// same.
fn same_draft_bodies(read: Option<&Value>, current: Option<&Value>, id: &str) -> bool {
    let empty = json!({"version": 1, "type": "doc", "content": []});
    let or_empty = |body: Option<&Value>| {
        body.filter(|body| !body.is_null())
            .unwrap_or(&empty)
            .clone()
    };
    same_draft_body(&or_empty(read), &or_empty(current), id)
}

/// [`same_draft_bodies`] of two bodies as Confluence holds them, strings of
/// JSON. Where either is not JSON, they are compared as text.
fn same_held_bodies(read: Option<&str>, current: Option<&str>, id: &str) -> bool {
    let parsed = |body: Option<&str>| body.map(serde_json::from_str::<Value>).transpose();
    match (parsed(read), parsed(current)) {
        (Ok(read), Ok(current)) => same_draft_bodies(read.as_ref(), current.as_ref(), id),
        _ => read == current,
    }
}

/// Which of a title, now `title` if it changed, and a body changed, as the
/// subject of a sentence; `None` when neither did.
fn what_changed(title: Option<&str>, body: bool) -> Option<String> {
    let title = title.map(|title| format!("its title (now {title:?})"));
    match (title, body) {
        (Some(title), true) => Some(format!("{title} and its body")),
        (Some(title), false) => Some(title),
        (None, true) => Some("its body".to_string()),
        (None, false) => None,
    }
}

/// [`check_write_anchors`] and [`check_write_draft`] of a write of `new_body`
/// over `current`, the page or blog post `id` as [`reread_for_write`] read it.
///
/// Returns the warnings to show with the write.
pub async fn check_write_of(
    api: &dyn AtlassianApi,
    id: &str,
    current: &ContentItem,
    new_body: &AdfDocument,
    on_detach: OnDetach,
    on_draft: OnEditorDraft,
) -> Result<Vec<String>> {
    let mut warnings = check_write_anchors(api, id, current, new_body, on_detach).await?;
    warnings.extend(check_write_draft(api, id, current, on_draft).await?);
    Ok(warnings)
}

/// Checks a restore of an earlier version of a page or blog post again,
/// planned some time ago.
///
/// The restore fails when the content is no longer published, has been
/// published again since the plan (a restore carries no version, so
/// Confluence would replace that publication), when it is a live doc that says
/// something else at the same version (rust-works/jiraiya#736), or when the
/// title it brings back has been taken. Then [`check_restore_anchors`] and
/// [`check_restore_draft`] compare it with the content as it is now.
///
/// Returns the warnings to show with the restore.
pub async fn recheck_restore(
    api: &ConfluenceApi,
    restore: &VersionRestore,
    on_detach: OnDetach,
    on_draft: OnEditorDraft,
) -> Result<Vec<String>> {
    let (now, live_doc) = api.reread_version_restore(restore).await?;
    if live_doc {
        check_live_doc_restore(restore, &now)?;
    }
    let restore = now;
    let mut warnings: Vec<String> = restore.unchecked.iter().cloned().collect();
    warnings.extend(check_restore_anchors(api, &restore, on_detach).await?);
    warnings.extend(check_restore_draft(api, &restore, on_draft).await?);
    Ok(warnings)
}

/// Fails when the live doc that `planned` restores a version of is `now`, at
/// the same version, with another body, which the restore replaces, or, for a
/// restore of the title too, under another title.
fn check_live_doc_restore(planned: &VersionRestore, now: &VersionRestore) -> Result<()> {
    let id = planned.page_id.as_str();
    let title = (planned.restored_title.is_some() && now.title != planned.title)
        .then_some(now.title.as_str());
    let body = !same_held_bodies(
        planned.current_body.as_deref(),
        now.current_body.as_deref(),
        id,
    );
    if let Some(changed) = what_changed(title, body) {
        let noun = planned.content_type.noun();
        anyhow::bail!(
            "Refusing to restore version {} of {noun} {id}: {changed} changed since the restore \
             was planned, at the same version. {LIVE_DOC_PUBLISHES}, and the restore would \
             replace what you have not been shown. Nothing was restored: look at the {noun}, \
             then run the restore again",
            planned.version
        );
    }
    Ok(())
}

/// Checks `update`, a planned publish of a draft page or blog post, again,
/// some time after it was planned.
///
/// The publish is planned again, so it fails as it would have at first: when
/// the content is no longer a draft, or its title has been taken. It also
/// fails when the draft's title or body is no longer the one `update` sends,
/// which publishing would replace (rust-works/jiraiya#663). The body is
/// compared with its highlights, as the one read first is what is published.
///
/// Returns the warnings to show with the publish.
pub async fn recheck_publish(api: &ConfluenceApi, update: &PageUpdate) -> Result<Vec<String>> {
    let now = api
        .plan_publish_of(update.content_type, &update.page_id, None)
        .await?;
    let title = (now.title != update.title).then_some(now.title.as_str());
    let body = !same_sent_body(&update.request.body.value, &now.request.body.value);
    if let Some(changed) = what_changed(title, body) {
        let noun = update.content_type.noun();
        anyhow::bail!(
            "Refusing to publish {noun} {}: {changed} changed since the publish was planned, and \
             publishing would replace what was saved with the draft as it was. Nothing was \
             published: look at the draft, then publish it again",
            update.page_id
        );
    }
    Ok(now.unchecked.into_iter().collect())
}

/// Whether two bodies, as sent to Confluence, say the same. Bodies that are
/// not JSON are compared as text.
fn same_sent_body(a: &str, b: &str) -> bool {
    match (
        serde_json::from_str::<Value>(a),
        serde_json::from_str::<Value>(b),
    ) {
        (Ok(a), Ok(b)) => same_document(Some(&a), Some(&b)),
        _ => a == b,
    }
}

/// Checks `update`, a planned restore of a page or blog post from the trash,
/// again, some time after it was planned.
///
/// The restore is planned again, so it fails when the content is no longer in
/// the trash, and when its title has been taken since
/// (rust-works/jiraiya#664). A restore carries a version, so content changed
/// meanwhile is refused by Confluence.
///
/// Returns the warnings to show with the restore.
pub async fn recheck_trash_restore(
    api: &ConfluenceApi,
    update: &PageUpdate,
) -> Result<Vec<String>> {
    let now = api
        .plan_trash_restore_of(update.content_type, &update.page_id, None)
        .await?;
    Ok(now.unchecked.into_iter().collect())
}

/// A delete of a page or blog post, as it was when a question about it was
/// asked. [`read_asked_removal`] makes one, and [`recheck_removal`] checks the
/// content against it after the answer.
#[derive(Debug, Clone)]
pub struct AskedRemoval {
    /// What the delete was asked to do.
    pub removal: ContentRemoval,
    /// The title the question names.
    pub title: String,
    version: Option<u32>,
    id: String,
    /// A draft to be discarded, or a live doc to be purged, read with its
    /// body.
    held: Option<HeldContent>,
}

/// Reads what a question about `removal` of page or blog post `id`, read as
/// `subject`, asks about.
///
/// A draft to be discarded, or a live doc to be purged, whose body can change
/// without a new version (rust-works/jiraiya#736), is read again, with its
/// body, and the question names it as that read found it. Nothing more is read
/// for any other delete.
pub async fn read_asked_removal(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    removal: ContentRemoval,
    subject: &RemovalSubject,
) -> Result<AskedRemoval> {
    let body_matters = removal == ContentRemoval::Discard || (purges(removal) && subject.live_doc);
    let held = if body_matters {
        Some(api.held_content(content_type, id).await?)
    } else {
        None
    };
    Ok(AskedRemoval {
        removal,
        title: held.as_ref().map_or(&subject.title, |d| &d.title).clone(),
        version: subject.version,
        id: id.to_string(),
        held,
    })
}

/// Checks `asked`, a delete that a question was asked about, again after the
/// answer.
///
/// Returns the page or folder the content sits under now, which is not read on
/// Server and Data Center.
///
/// The delete is planned again from the content's status, and refused when it
/// would now do something else. A permanent one is also refused when what it
/// would delete is no longer what was asked about (rust-works/jiraiya#700):
/// for a purge, the version or title differs, or the body of a live doc
/// (rust-works/jiraiya#736); for a discard, the title or body, as a draft
/// stays at version 1 however often it is saved. A move to the trash can be
/// undone, so an edit does not stop it.
pub async fn recheck_removal(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    asked: &AskedRemoval,
) -> Result<Option<ContentParent>> {
    let id = asked.id.as_str();
    let discard = asked.removal == ContentRemoval::Discard;
    let purge = purges(asked.removal);
    let now = api.removal_subject(content_type, id).await?;
    let removal = api.plan_content_removal(content_type, id, &now.status, purge, discard)?;
    if removal != asked.removal {
        anyhow::bail!(
            "{} {id} changed while you were asked, so nothing was deleted: it would now be {}, \
             not {}. Run the command again",
            content_type.capitalized(),
            removal.outcome(),
            asked.removal.outcome()
        );
    }
    if purge {
        check_purge_as_asked(api, content_type, asked, &now).await?;
    } else if let Some(read) = &asked.held {
        check_discard_as_asked(api, content_type, id, read).await?;
    }
    Ok(now.parent)
}

/// Whether `removal` purges the content.
fn purges(removal: ContentRemoval) -> bool {
    matches!(
        removal,
        ContentRemoval::TrashThenPurge | ContentRemoval::Purge
    )
}

/// Reads again draft `id`, which a question about discarding it was asked
/// about as `read`, and fails when it is no longer a draft, or its title or
/// body has changed.
async fn check_discard_as_asked(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    read: &HeldContent,
) -> Result<()> {
    let current = api.held_content(content_type, id).await?;
    ensure_discardable(content_type, id, &current.status)?;
    let title = (current.title != read.title).then_some(current.title.as_str());
    let body = !same_held_bodies(read.body.as_deref(), current.body.as_deref(), id);
    if let Some(changed) = what_changed(title, body) {
        anyhow::bail!(
            "Draft {} {id} was not discarded: {changed} changed while you were asked, and a \
             discarded draft is deleted permanently. Nothing was deleted: look at the draft, \
             then run the command again",
            content_type.noun()
        );
    }
    Ok(())
}

/// Fails when the page or blog post that a question about purging it was asked
/// about as `asked` is `now` at another version or under another title, or,
/// for a live doc, which is read again for it, holds another body.
async fn check_purge_as_asked(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    asked: &AskedRemoval,
    now: &RemovalSubject,
) -> Result<()> {
    let mut changed = Vec::from_iter(version_change(asked.version, now.version));
    if now.title != asked.title {
        changed.push(format!("its title (now {:?})", now.title));
    }
    if let Some(read) = &asked.held {
        let current = api.held_content(content_type, &asked.id).await?;
        if !same_held_bodies(read.body.as_deref(), current.body.as_deref(), &asked.id) {
            changed.push("its body".to_string());
        }
    }
    ensure_purge_unchanged(
        content_type.capitalized(),
        content_type.noun(),
        &asked.id,
        &changed,
    )
}

/// Checks `removal`, a delete of attachment `id` that a question was asked
/// about when the attachment was read as `asked`, again after the answer.
///
/// The attachment is read once, and the delete planned again from its status
/// ([`ContentRemoval::plan_attachment`]); what is returned is what to send. A
/// purge asked about a trashed attachment is refused once it is no longer in
/// the trash (rust-works/jiraiya#494). A purge, with or without a move to the
/// trash first, is also refused when the attachment's version, name or holding
/// content differs (rust-works/jiraiya#714). A move to the trash alone can be
/// undone, so no such change stops it.
pub(crate) async fn recheck_attachment_removal(
    api: &ConfluenceApi,
    id: &str,
    removal: ContentRemoval,
    asked: &AttachmentDeleteTarget,
) -> Result<ContentRemoval> {
    let purge = matches!(
        removal,
        ContentRemoval::TrashThenPurge | ContentRemoval::Purge
    );
    let now = api.attachment_delete_target(id).await?;
    let planned = ContentRemoval::plan_attachment(id, now.status.as_deref(), purge)?;
    if removal == ContentRemoval::Purge && planned != ContentRemoval::Purge {
        anyhow::bail!(
            "Attachment {id} changed while you were asked, so nothing was deleted: it is no \
             longer in the trash. Run the command again"
        );
    }
    if purge {
        let mut changed = Vec::from_iter(version_change(asked.version, now.version));
        if now.title != asked.title {
            changed.push(format!("its name (now {:?})", now.title));
        }
        if now.holder != asked.holder {
            changed.push(format!(
                "what holds it (now {}, not {})",
                now.holder.as_deref().unwrap_or("not given"),
                asked.holder.as_deref().unwrap_or("not given")
            ));
        }
        ensure_purge_unchanged("Attachment", "attachment", id, &changed)?;
    }
    Ok(planned)
}

/// How a version that was `asked` about differs from the version there is
/// `now`, if it does.
fn version_change(asked: Option<u32>, now: Option<u32>) -> Option<String> {
    let number =
        |version: Option<u32>| version.map_or_else(|| "not given".to_string(), |v| v.to_string());
    (now != asked).then(|| format!("its version (now {}, not {})", number(now), number(asked)))
}

/// Fails, naming what `changed`, unless nothing did: the refusal of a purge of
/// `what` (as it starts a sentence) `id`, a `noun`.
fn ensure_purge_unchanged(what: &str, noun: &str, id: &str, changed: &[String]) -> Result<()> {
    if !changed.is_empty() {
        anyhow::bail!(
            "{what} {id} was not deleted: {} changed while you were asked, and a purge cannot be \
             undone. Nothing was deleted: look at the {noun}, then run the command again",
            changed.join(" and ")
        );
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use crate::atlassian::confluence_types::ConfluenceContentType;
    use crate::atlassian::confluence_types::{
        ConfluenceVersionRestoreParams, ConfluenceVersionRestoreRequest,
    };
    use crate::atlassian::jira_api::JiraApi;
    use serde_json::json;
    use std::sync::Arc;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn confluence(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "token").unwrap())
    }

    #[tokio::test]
    async fn a_page_trashed_since_the_write_was_planned_is_named_as_such() {
        // Not refused for its draft, with a flag that would not help.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "12345", "title": "Plan", "status": "trashed", "spaceId": "1",
                "version": {"number": 4}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"key": "ENG"})))
            .mount(&server)
            .await;
        let confluence = confluence(&server);
        let api = confluence.content(ConfluenceContentType::Page);
        let err = recheck_write(
            &api,
            &page_read(("current", 4), "Plan", None),
            &AdfDocument::new(),
            OnDetach::Refuse(None),
            OnEditorDraft::Refuse(None),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<AtlassianError>(),
                Some(AtlassianError::PageNotWritable { .. })
            ),
            "{err}"
        );
        assert_eq!(crate::test_support::draft_reads(&server).await, 0);
    }

    #[tokio::test]
    async fn a_draft_published_between_the_two_reads_is_not_discarded() {
        let server = MockServer::start().await;
        let body = crate::test_support::paragraph_body("Draft.");
        let read = |status: &str| {
            crate::test_support::content_answer("12345", "1", (status, 1), "Plan", &body)
        };
        // The read for the question, then the status read after it, then the
        // read of the body, which finds it published.
        for (status, times) in [("draft", 1), ("current", 1)] {
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/12345"))
                .and(wiremock::matchers::query_param(
                    "body-format",
                    "atlas_doc_format",
                ))
                .respond_with(ResponseTemplate::new(200).set_body_json(read(status)))
                .up_to_n_times(times)
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .and(wiremock::matchers::query_param_is_missing("body-format"))
            .respond_with(ResponseTemplate::new(200).set_body_json(read("draft")))
            .mount(&server)
            .await;
        crate::test_support::mount_space_title_holders(&server, "1", json!([])).await;
        let confluence = confluence(&server);
        let page = ConfluenceContentType::Page;
        let subject = confluence.removal_subject(page, "12345").await.unwrap();
        let asked = read_asked_removal(
            &confluence,
            page,
            "12345",
            ContentRemoval::Discard,
            &subject,
        )
        .await
        .unwrap();

        let err = recheck_removal(&confluence, page, &asked)
            .await
            .unwrap_err()
            .to_string();

        assert!(err.starts_with("Page 12345 is published"), "{err}");
    }

    #[tokio::test]
    async fn a_jira_issue_has_no_version_or_status_to_compare() {
        let server = MockServer::start().await;
        crate::test_support::mount_sectioned_issue(&server).await;
        let api = JiraApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "token").unwrap());
        let read = api.get_content("PROJ-1").await.unwrap();
        let issue = reread_for_write(&api, &read, Replaced::ALL).await.unwrap();
        assert_eq!(issue.title, "S");
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
        let warnings = recheck_write(
            &api,
            &read,
            &AdfDocument::new(),
            OnDetach::Refuse(None),
            OnEditorDraft::Refuse(None),
        )
        .await
        .unwrap();
        assert!(warnings.is_empty());
    }

    /// Page 12345 as read, in `status` at `version`, titled `title` and
    /// holding `body`.
    fn page_read((status, version): (&str, u32), title: &str, body: Option<Value>) -> ContentItem {
        ContentItem {
            id: "12345".to_string(),
            title: title.to_string(),
            body_adf: body,
            metadata: ContentMetadata::Confluence {
                content_type: ConfluenceContentType::Page,
                space_key: "ENG".to_string(),
                status: Some(status.to_string()),
                version: Some(version),
                parent_id: None,
                live_doc: false,
            },
        }
    }

    /// Reads draft page 12345 again, now titled Plan and holding `now`, for a
    /// write planned on it titled `title` and holding `read`.
    async fn reread_draft(
        title: &str,
        read: Option<Value>,
        now: &Value,
        replaced: Replaced,
    ) -> Result<ContentItem> {
        let server = MockServer::start().await;
        let answer = crate::test_support::content_answer("12345", "1", ("draft", 1), "Plan", now);
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .mount(&server)
            .await;
        crate::test_support::mount_space_title_holders(&server, "1", json!([])).await;
        let confluence = confluence(&server);
        reread_for_write(
            &confluence.content(ConfluenceContentType::Page),
            &page_read(("draft", 1), title, read),
            replaced,
        )
        .await
    }

    #[tokio::test]
    async fn what_an_editor_changes_by_itself_is_no_change_of_a_draft() {
        let read = crate::test_support::paragraph_body("Draft.");
        let mut now = read.clone();
        now["content"][0]["attrs"] = json!({"localId": "5f0c"});
        now["content"][0]["content"][0]["marks"] = json!([
            {"type": "annotation", "attrs": {"id": "m", "annotationType": "inlineComment"}}
        ]);
        reread_draft("Plan", Some(read), &now, Replaced::ALL)
            .await
            .unwrap();
        // No body and an empty one are the same.
        let empty = json!({"version": 1, "type": "doc", "content": []});
        for read in [None, Some(Value::Null)] {
            reread_draft("Plan", read, &empty, Replaced::ALL)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn only_what_a_change_replaces_of_a_draft_must_be_as_it_was() {
        let read = crate::test_support::paragraph_body("Draft.");
        let now = crate::test_support::paragraph_body("Saved.");
        let title_only = Replaced {
            title: true,
            body: false,
        };
        let body_only = Replaced {
            title: false,
            body: true,
        };
        reread_draft("Plan", Some(read.clone()), &now, title_only)
            .await
            .unwrap();
        reread_draft("Was", Some(now.clone()), &now, body_only)
            .await
            .unwrap();
        for (title, read, replaced) in [("Was", now.clone(), title_only), ("Plan", read, body_only)]
        {
            let err = reread_draft(title, Some(read), &now, replaced)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with("Refusing to write draft page 12345:"),
                "{err}"
            );
        }
    }

    #[test]
    fn sent_bodies_are_compared_by_what_they_say() {
        let body = crate::test_support::paragraph_body("Draft.");
        let mut blank_id = body.clone();
        blank_id["content"][0]["attrs"] = json!({"localId": ""});
        assert!(same_sent_body(&body.to_string(), &blank_id.to_string()));
        // A highlight counts: publishing the body read first would lose it.
        let mut marked = body.clone();
        marked["content"][0]["content"][0]["marks"] = json!([
            {"type": "annotation", "attrs": {"id": "m", "annotationType": "inlineComment"}}
        ]);
        assert!(!same_sent_body(&body.to_string(), &marked.to_string()));
        assert!(same_sent_body("not ADF", "not ADF"));
        assert!(!same_sent_body("not ADF", &body.to_string()));
    }

    #[tokio::test]
    async fn a_comment_added_since_is_named_when_detaching_it_is_allowed() {
        let server = MockServer::start().await;
        crate::test_support::mount_comment_added_once(
            &server,
            "pages",
            "12345",
            ("Plan", "1", 4),
            &crate::test_support::paragraph_body("Published."),
            &Arc::new(true.into()),
        )
        .await;
        crate::test_support::mount_space_title_holders(&server, "1", json!([])).await;
        let confluence = confluence(&server);
        let warnings = recheck_write(
            &confluence.content(ConfluenceContentType::Page),
            &page_read(("current", 4), "Plan", None),
            &AdfDocument::new(),
            OnDetach::Allow,
            OnEditorDraft::Overwrite,
        )
        .await
        .unwrap();
        assert!(
            warnings[0].contains("comment 101 on \"rollout plan\""),
            "{warnings:?}"
        );
    }

    #[tokio::test]
    async fn a_restored_title_that_cannot_be_checked_again_is_warned_of() {
        // The post's link loses its date after the plan, so the title the plan
        // looked up cannot be looked up again.
        let server = MockServer::start().await;
        crate::test_support::mount_space_title_holders(&server, "1", json!([])).await;
        let post = |link: serde_json::Value| {
            ResponseTemplate::new(200).set_body_json(json!({
                "id": "777", "title": "Launch", "status": "current", "spaceId": "1",
                "version": {"number": 4}, "_links": link
            }))
        };
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/blogposts/777"))
            .respond_with(post(json!({})))
            .mount(&server)
            .await;
        crate::test_support::mount_editor_draft(
            &server,
            "blogposts",
            "777",
            "Launch",
            &json!({"version": 1, "type": "doc", "content": []}),
        )
        .await;
        let restore = VersionRestore {
            content_type: ConfluenceContentType::BlogPost,
            page_id: "777".to_string(),
            title: "Launch".to_string(),
            restored_title: Some("Old".to_string()),
            current_version: 4,
            version: 2,
            unchecked: None,
            current_body: None,
            live_doc: false,
            request: ConfluenceVersionRestoreRequest {
                operation_key: "restore",
                params: ConfluenceVersionRestoreParams {
                    version_number: 2,
                    message: None,
                    restore_title: true,
                },
            },
        };
        let warnings = recheck_restore(
            &confluence(&server),
            &restore,
            OnDetach::Refuse(None),
            OnEditorDraft::Refuse(None),
        )
        .await
        .unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with("the title was not checked against the blog posts"),
            "{warnings:?}"
        );
    }
}
