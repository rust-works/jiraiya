//! What is checked again when a change to a Confluence page or blog post is
//! sent some time after it was checked: after a confirmation prompt, or after
//! an edit.
//!
//! Meanwhile the content may have been published, trashed or given an inline
//! comment, and its draft in the Confluence editor may have been saved
//! (rust-works/jiraiya#555, rust-works/jiraiya#651, rust-works/jiraiya#652). The
//! content is read again, once, and each check compares what is to be sent
//! with what is there now. An inline comment adds its mark to the stored body
//! without making a version, so no version conflict shows it.
//!
//! Confluence offers no update conditional on a draft or on inline comments,
//! and no restore conditional on a version, so a change made between this read
//! and the update is still not seen.

use anyhow::Result;

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::api::{AtlassianApi, ContentItem, ContentMetadata};
use crate::atlassian::confluence_api::ConfluenceApi;
use crate::atlassian::confluence_types::{PageStatus, VersionRestore};
use crate::atlassian::editor_draft::{check_restore_draft, check_write_draft, OnEditorDraft};
use crate::atlassian::error::AtlassianError;
use crate::atlassian::inline_comment::{check_restore_anchors, check_write_anchors, OnDetach};

/// Checks a write of `new_body` to the page or blog post `id` again, planned
/// some time ago against version `based_on`: [`reread_for_write`], then
/// [`check_write_of`] the content read.
///
/// Returns the warnings to show with the write.
pub async fn recheck_write(
    api: &dyn AtlassianApi,
    id: &str,
    based_on: Option<u32>,
    new_body: &AdfDocument,
    on_detach: OnDetach,
    on_draft: OnEditorDraft,
) -> Result<Vec<String>> {
    let current = reread_for_write(api, id, based_on).await?;
    check_write_of(api, id, &current, new_body, on_detach, on_draft).await
}

/// Reads the page or blog post `id` again for a write planned against version
/// `based_on`.
///
/// As the update would answer, one trashed or archived since is not written,
/// and content published since `based_on` is a version conflict, not a
/// detached comment or an unpublished change.
pub async fn reread_for_write(
    api: &dyn AtlassianApi,
    id: &str,
    based_on: Option<u32>,
) -> Result<ContentItem> {
    let current = api.get_content(id).await?;
    if let ContentMetadata::Confluence {
        content_type,
        status,
        version,
        ..
    } = &current.metadata
    {
        PageStatus::of_content(*content_type, id, status.as_deref())?;
        if let (Some(based_on), Some(version)) = (based_on, *version) {
            if version != based_on {
                return Err(AtlassianError::VersionConflict {
                    content_type: *content_type,
                    page_id: id.to_string(),
                    based_on,
                    current: Some(version),
                }
                .into());
            }
        }
    }
    Ok(current)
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
/// Confluence would replace that publication), or when the title it brings
/// back has been taken. Then [`check_restore_anchors`] and
/// [`check_restore_draft`] compare it with the content as it is now.
///
/// Returns the warnings to show with the restore.
pub async fn recheck_restore(
    api: &ConfluenceApi,
    restore: &VersionRestore,
    on_detach: OnDetach,
    on_draft: OnEditorDraft,
) -> Result<Vec<String>> {
    let restore = api.reread_version_restore(restore).await?;
    let mut warnings: Vec<String> = restore.unchecked.iter().cloned().collect();
    warnings.extend(check_restore_anchors(api, &restore, on_detach).await?);
    warnings.extend(check_restore_draft(api, &restore, on_draft).await?);
    Ok(warnings)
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
            "12345",
            Some(4),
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
    async fn a_jira_issue_has_no_version_or_status_to_compare() {
        let server = MockServer::start().await;
        crate::test_support::mount_sectioned_issue(&server).await;
        let api = JiraApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "token").unwrap());
        let issue = reread_for_write(&api, "PROJ-1", None).await.unwrap();
        assert_eq!(issue.title, "S");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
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
            "12345",
            Some(4),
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
