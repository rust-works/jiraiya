//! Atlassian content API trait and shared types.
//!
//! Defines the [`AtlassianApi`] trait for abstracting over JIRA and
//! Confluence backends, plus the [`ContentItem`] and [`ContentMetadata`]
//! types used as the common read result.

use std::future::Future;
use std::pin::Pin;

use anyhow::Result;

use crate::atlassian::adf_validated::ValidatedAdfDocument;
use crate::atlassian::confluence_media::RebuiltMedia;
use crate::atlassian::confluence_types::{
    ConfluenceComment, ConfluenceContentType, HISTORICAL_STATUS,
};
use crate::atlassian::editor_draft::EditorDraft;
use crate::atlassian::section_view::JiraSectionTarget;

/// What an accepted update says became of the content's version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateOutcome {
    /// The backend says it made this version.
    NewVersion(u32),
    /// The backend says it made no version, and that the content is still at
    /// this one (rust-works/jiraiya#596).
    KeptVersion(u32),
    /// Neither is known: the backend has no versions (JIRA), the content is a
    /// draft, or the answer did not say.
    Unreported,
}

impl UpdateOutcome {
    /// Reads the version `held` that the answer to an update names, of content
    /// that was at version `before` and was sent as version `sent`.
    ///
    /// Only a version the answer names is reported: a new one only when it is
    /// the one sent and is past the one before, which a draft's is not.
    #[must_use]
    pub fn from_answer(held: Option<u32>, before: u32, sent: u32) -> Self {
        match held {
            Some(held) if held == sent && sent > before => Self::NewVersion(held),
            Some(held) if held == before && held != sent => Self::KeptVersion(held),
            _ => Self::Unreported,
        }
    }

    /// The version the content was kept at, when no version was made.
    #[must_use]
    pub fn kept(self) -> Option<u32> {
        match self {
            Self::KeptVersion(version) => Some(version),
            Self::NewVersion(_) | Self::Unreported => None,
        }
    }
}

/// A content item fetched from an Atlassian Cloud API.
#[derive(Debug, Clone)]
pub struct ContentItem {
    /// Identifier: JIRA issue key (e.g., "PROJ-123") or Confluence page or
    /// blog post ID.
    pub id: String,

    /// Title (JIRA summary or Confluence page title).
    pub title: String,

    /// Body as raw ADF JSON value (may be `None` when the field is null).
    pub body_adf: Option<serde_json::Value>,

    /// Backend-specific metadata that maps to frontmatter fields.
    pub metadata: ContentMetadata,
}

/// Backend-specific metadata for a content item.
#[derive(Debug, Clone)]
pub enum ContentMetadata {
    /// JIRA issue metadata.
    Jira {
        /// Issue status name.
        status: Option<String>,
        /// Issue type name (Bug, Story, Task, etc.).
        issue_type: Option<String>,
        /// Assignee display name.
        assignee: Option<String>,
        /// Assignee account ID.
        assignee_account_id: Option<String>,
        /// Reporter display name.
        reporter: Option<String>,
        /// Reporter account ID.
        reporter_account_id: Option<String>,
        /// Priority name.
        priority: Option<String>,
        /// Labels.
        labels: Vec<String>,
        /// Key of the parent issue, when it has one.
        parent: Option<String>,
    },
    /// Confluence page or blog post metadata.
    Confluence {
        /// Whether the content is a page or a blog post.
        content_type: ConfluenceContentType,
        /// Space key (e.g., "ENG").
        space_key: String,
        /// Page status ("current" or "draft").
        status: Option<String>,
        /// Page version number.
        version: Option<u32>,
        /// Parent page ID. A blog post has none.
        parent_id: Option<String>,
        /// Whether it is a live doc, whose editor can publish what is typed
        /// without a new version number, so that [`Self::Confluence::version`]
        /// does not say whether the content has changed
        /// (rust-works/jiraiya#736).
        live_doc: bool,
    },
}

impl ContentItem {
    /// Whether a read of this gives a `digest` of what it holds: a read of a
    /// live doc, whose version does not say whether it has changed since
    /// (rust-works/jiraiya#736). A read of an older version gives none, as it
    /// is not a reading of what the live doc holds.
    pub(crate) fn is_held_by_digest(&self) -> bool {
        matches!(
            &self.metadata,
            ContentMetadata::Confluence { live_doc: true, status, .. }
                if status.as_deref() != Some(HISTORICAL_STATUS)
        )
    }
}

/// Trait for Atlassian content backends.
///
/// Follows the project's `AiClient` pattern: `Send + Sync` bounds with
/// boxed futures for async trait methods.
pub trait AtlassianApi: Send + Sync {
    /// Fetches a content item by its identifier.
    fn get_content<'a>(
        &'a self,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<ContentItem>> + Send + 'a>>;

    /// Updates a content item's body and optionally its title.
    ///
    /// `body_adf` is a [`ValidatedAdfDocument`] so the type system enforces
    /// that callers ran nesting validation before reaching the wire.
    ///
    /// `base_version` is the version the new content was derived from. A
    /// backend that versions content (Confluence) fails with
    /// [`AtlassianError::VersionConflict`](crate::atlassian::error::AtlassianError::VersionConflict),
    /// changing nothing, when the item has moved on since; `None` accepts
    /// whatever is current. JIRA does not version issues and ignores it.
    ///
    /// The result says which version the update made, or that it made none, as
    /// Confluence may when nothing it stores differs
    /// (rust-works/jiraiya#596). See [`UpdateOutcome`].
    fn update_content<'a>(
        &'a self,
        id: &'a str,
        body_adf: &'a ValidatedAdfDocument,
        title: Option<&'a str>,
        base_version: Option<u32>,
    ) -> Pin<Box<dyn Future<Output = Result<UpdateOutcome>> + Send + 'a>>;

    /// The message each update through this backend stores with the version
    /// it makes, as [`ConfluenceContent::with_version_message`] gave it. A
    /// backend without versions (JIRA) has none.
    ///
    /// [`ConfluenceContent::with_version_message`]: crate::atlassian::confluence_api::ConfluenceContent::with_version_message
    fn version_message(&self) -> Option<&str> {
        None
    }

    /// Verifies authentication and returns a display name.
    fn verify_auth<'a>(&'a self) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>;

    /// Returns the backend type name ("jira" or "confluence").
    fn backend_name(&self) -> &'static str;

    /// Which rich-text body of a Jira issue this backend reads and writes.
    /// Defaults to [`JiraSectionTarget::Description`]; Confluence backends
    /// ignore it.
    fn jira_target(&self) -> JiraSectionTarget {
        JiraSectionTarget::Description
    }

    /// Reads the draft the content's editor holds, for a write to check that
    /// it holds nothing the content lacks. `None` when there is none, as for a
    /// backend without such drafts (JIRA).
    fn get_editor_draft<'a>(
        &'a self,
        _id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<EditorDraft>>> + Send + 'a>> {
        Box::pin(async { Ok(None) })
    }

    /// Lists the inline comments on a content item, for a write to check
    /// which of them its new body still anchors. A backend without inline
    /// comments (JIRA) has none.
    fn get_inline_comments<'a>(
        &'a self,
        _id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ConfluenceComment>>> + Send + 'a>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Reads the XHTML storage body of content `id`, so a write can rebuild
    /// unresolved media references (`id=UNKNOWN_MEDIA_ID`) from their original
    /// `<ri:attachment>` elements (rust-works/jiraiya#532). `None` for a
    /// backend without storage format (JIRA).
    fn get_storage_body<'a>(
        &'a self,
        _id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>>> + Send + 'a>> {
        Box::pin(async { Ok(None) })
    }

    /// Updates content `id` like [`Self::update_content`], converting
    /// `body_adf` to storage format and splicing `rebuilt`'s `<ri:attachment>`
    /// elements onto its `id=UNKNOWN_MEDIA_ID` slots (rust-works/jiraiya#532).
    fn update_rebuilt_content<'a>(
        &'a self,
        id: &'a str,
        body_adf: &'a ValidatedAdfDocument,
        _rebuilt: &'a RebuiltMedia,
        title: Option<&'a str>,
        base_version: Option<u32>,
    ) -> Pin<Box<dyn Future<Output = Result<UpdateOutcome>> + Send + 'a>> {
        self.update_content(id, body_adf, title, base_version)
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::match_wildcard_for_single_variants
)]
mod tests {
    use super::*;

    #[test]
    fn content_metadata_jira_variant() {
        let meta = ContentMetadata::Jira {
            status: Some("Open".to_string()),
            issue_type: Some("Bug".to_string()),
            assignee: None,
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: Some("High".to_string()),
            labels: vec!["backend".to_string()],
            parent: None,
        };
        match &meta {
            ContentMetadata::Jira { status, labels, .. } => {
                assert_eq!(status.as_deref(), Some("Open"));
                assert_eq!(labels.len(), 1);
            }
            _ => panic!("Expected Jira variant"),
        }
    }

    #[test]
    fn content_metadata_confluence_variant() {
        let meta = ContentMetadata::Confluence {
            content_type: ConfluenceContentType::Page,
            space_key: "ENG".to_string(),
            status: Some("current".to_string()),
            version: Some(7),
            parent_id: None,
            live_doc: false,
        };
        match &meta {
            ContentMetadata::Confluence {
                space_key, version, ..
            } => {
                assert_eq!(space_key, "ENG");
                assert_eq!(*version, Some(7));
            }
            _ => panic!("Expected Confluence variant"),
        }
    }

    #[test]
    fn content_item_fields() {
        let item = ContentItem {
            id: "PROJ-123".to_string(),
            title: "Fix the bug".to_string(),
            body_adf: None,
            metadata: ContentMetadata::Jira {
                status: None,
                issue_type: None,
                assignee: None,
                assignee_account_id: None,
                reporter: None,
                reporter_account_id: None,
                priority: None,
                labels: vec![],
                parent: None,
            },
        };
        assert_eq!(item.id, "PROJ-123");
        assert_eq!(item.title, "Fix the bug");
        assert!(item.body_adf.is_none());
    }

    #[tokio::test]
    async fn default_storage_and_rebuilt_methods_delegate_cleanly() {
        struct StubApi;
        impl AtlassianApi for StubApi {
            fn get_content<'a>(
                &'a self,
                id: &'a str,
            ) -> Pin<Box<dyn Future<Output = Result<ContentItem>> + Send + 'a>> {
                Box::pin(async move {
                    Ok(ContentItem {
                        id: id.to_string(),
                        title: "T".to_string(),
                        body_adf: None,
                        metadata: ContentMetadata::Jira {
                            status: None,
                            issue_type: None,
                            assignee: None,
                            assignee_account_id: None,
                            reporter: None,
                            reporter_account_id: None,
                            priority: None,
                            labels: vec![],
                            parent: None,
                        },
                    })
                })
            }

            fn update_content<'a>(
                &'a self,
                _id: &'a str,
                _body_adf: &'a ValidatedAdfDocument,
                _title: Option<&'a str>,
                base_version: Option<u32>,
            ) -> Pin<Box<dyn Future<Output = Result<UpdateOutcome>> + Send + 'a>> {
                Box::pin(async move {
                    Ok(base_version.map_or(UpdateOutcome::Unreported, UpdateOutcome::KeptVersion))
                })
            }

            fn verify_auth<'a>(
                &'a self,
            ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
                Box::pin(async { Ok("ok".to_string()) })
            }

            fn backend_name(&self) -> &'static str {
                "jira"
            }
        }

        let api = StubApi;
        assert_eq!(api.backend_name(), "jira");
        assert_eq!(api.verify_auth().await.unwrap(), "ok");
        assert_eq!(api.get_content("PROJ-1").await.unwrap().id, "PROJ-1");
        assert!(api.get_storage_body("PROJ-1").await.unwrap().is_none());
        let doc = crate::atlassian::adf::AdfDocument::new();
        let rebuilt = crate::atlassian::confluence_media::plan_rebuilt_media(
            &doc,
            &doc,
            "",
            crate::atlassian::confluence_media::BodyWrite::Document,
            ConfluenceContentType::Page,
            "1",
            None,
        )
        .unwrap();
        let kept = api
            .update_rebuilt_content(
                "PROJ-1",
                &ValidatedAdfDocument::empty(),
                &rebuilt,
                None,
                Some(7),
            )
            .await
            .unwrap();
        assert_eq!(kept, UpdateOutcome::KeptVersion(7));
    }
}
