//! Plans and sends an edit of one part of a Confluence page or blog post, or
//! of a Jira issue's description (issue rust-works/jiraiya#444).
//!
//! The edit itself is made on the ADF the item has now, by [`apply_patch`],
//! so the rest of the body goes back as it came. `confluence patch`, `confluence blog patch`,
//! `jira patch` and their MCP tools all go through [`plan_patch`] and
//! [`send_patch`].

use anyhow::{bail, Context, Result};

use crate::atlassian::adf::{AdfDocument, AdfNode};
use crate::atlassian::adf_compare;
use crate::atlassian::adf_patch::{apply_patch, jfm_diff, PatchEdit};
use crate::atlassian::adf_validated::ValidatedAdfDocument;
use crate::atlassian::api::{AtlassianApi, ContentItem, ContentMetadata};
use crate::atlassian::confluence_links::{body_warnings, LinkWrite};
use crate::atlassian::confluence_media::{check_unknown_media, BodyWrite, OnUnknownMedia};
use crate::atlassian::confluence_rendered::refuse_rendered;
use crate::atlassian::confluence_types::PageStatus;
use crate::atlassian::confluence_write::PageContent;
use crate::atlassian::convert::markdown_to_adf;
use crate::atlassian::document::declares_jfm_frontmatter;
use crate::atlassian::editor_draft::{check_write_draft, OnEditorDraft};
use crate::atlassian::error::AtlassianError;
use crate::atlassian::inline_comment::{check_write_anchors, OnDetach};
use crate::atlassian::recheck::recheck_write;

/// The product whose content an edit is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchProduct {
    /// A Confluence page or blog post.
    Confluence,
    /// A Jira issue's description.
    Jira,
}

/// Converts the new content of a section edit: JFM markdown without
/// frontmatter, or an ADF document whose blocks are the content.
///
/// Content for Confluence is refused when it carries attributes Confluence
/// refuses, as a write's body is.
pub fn parse_fragment(input: &str, adf: bool, product: PatchProduct) -> Result<Vec<AdfNode>> {
    refuse_rendered(input)?;
    if adf {
        let doc = match product {
            PatchProduct::Confluence => PageContent::from_adf_json(input)?.adf,
            PatchProduct::Jira => AdfDocument::from_json_str(input)?,
        };
        return Ok(doc.content);
    }
    // A whole document is the whole body, not a section's: refuse it rather
    // than drop its frontmatter as a comment does. Other input that opens with
    // `---` starts with a horizontal rule.
    if declares_jfm_frontmatter(input) {
        bail!(
            "The new content is a whole JFM document, with frontmatter, but a section edit takes \
             only the markdown of the section's body. Use `write` to replace the whole body"
        );
    }
    let doc = match product {
        PatchProduct::Confluence => PageContent::from_markdown(input)?.adf,
        PatchProduct::Jira => markdown_to_adf(input)?,
    };
    Ok(doc.content)
}

/// What an edit checks before it is made.
#[derive(Debug, Clone, Copy)]
pub struct PatchChecks {
    /// The version of the page or blog post the caller read; the edit is
    /// refused when it has moved on. Jira issues have no version.
    pub expected_version: Option<u32>,
    /// What to do when the edit drops the highlight of open inline comments.
    pub on_detach: OnDetach,
    /// What to do when the page or blog post holds media whose attachment
    /// Confluence cannot find, which writing the body back would unlink.
    /// Jira issues ignore it.
    pub on_unknown_media: OnUnknownMedia,
    /// What to do when the draft of a published page or blog post in the
    /// Confluence editor differs from it. Jira issues ignore it.
    pub on_editor_draft: OnEditorDraft,
}

/// An edit checked against the item as it stands, ready to send.
#[derive(Debug, Clone)]
pub struct PatchPlan {
    /// The page, blog post or issue.
    pub id: String,
    /// What the edit does, as a phrase.
    pub summary: String,
    /// Where it applies.
    pub target: String,
    /// Matches found by a find and replace.
    pub matches: Option<usize>,
    /// The edited body, validated.
    pub body: ValidatedAdfDocument,
    /// The body the edit was made on, as read.
    read_body: Option<serde_json::Value>,
    /// The version of the page or blog post the edit was made on.
    pub base_version: Option<u32>,
    /// The version the write is sent as, for a page or blog post; `None` when
    /// there is nothing to write. Confluence may make no such version (see
    /// [`send_patch`]).
    pub next_version: Option<u32>,
    /// Whether the edit leaves the body as it is, so that nothing is sent.
    /// The body is compared as ADF, setting aside what carries no content.
    pub unchanged: bool,
    /// Warnings to show with the edit.
    pub warnings: Vec<String>,
    /// The change as a unified diff of the JFM.
    pub diff: String,
}

/// Plans `edit` of `current`, the page, blog post or issue as just read.
///
/// Fails when a page or blog post is neither current nor a draft, when it
/// has moved on from `checks.expected_version`, when the edit cannot be
/// made (see [`apply_patch`]), when the result is not valid ADF, or when it
/// drops the highlight of an open inline comment and `checks.on_detach`
/// refuses that, or when a page or blog post holds media whose attachment
/// Confluence cannot find and `checks.on_unknown_media` refuses unlinking
/// them (rust-works/jiraiya#483), or is published and has a draft in the
/// Confluence editor that differs from it and `checks.on_editor_draft`
/// refuses that (rust-works/jiraiya#485).
///
/// An edit that leaves the body as it is (rust-works/jiraiya#598) is planned
/// as [`PatchPlan::unchanged`]. It writes nothing, so the checks of what a
/// write would lose, which read the inline comments and the editor's draft,
/// are not made, nor are the warnings about what it would change given.
pub async fn plan_patch(
    api: &dyn AtlassianApi,
    current: &ContentItem,
    edit: &PatchEdit,
    checks: PatchChecks,
) -> Result<PatchPlan> {
    let id = current.id.clone();
    let (base_version, next_version) = match &current.metadata {
        ContentMetadata::Confluence {
            content_type,
            status,
            version,
            ..
        } => {
            let status = PageStatus::of_content(*content_type, &id, status.as_deref())?;
            if let (Some(expected), Some(version)) = (checks.expected_version, *version) {
                if expected != version {
                    return Err(AtlassianError::VersionConflict {
                        content_type: *content_type,
                        page_id: id,
                        based_on: expected,
                        current: Some(version),
                    }
                    .into());
                }
            }
            (
                *version,
                version.map(|version| status.next_version(version)),
            )
        }
        ContentMetadata::Jira { .. } => (None, None),
    };

    let before = match &current.body_adf {
        Some(value) if !value.is_null() => serde_json::from_value(value.clone())
            .with_context(|| format!("Failed to parse the current body of {id}"))?,
        _ => AdfDocument::new(),
    };
    let patched = apply_patch(&before, edit)?;
    let unchanged = adf_compare::same_body(
        &patched.doc,
        &serde_json::to_value(&before).context("Failed to serialize ADF document")?,
    );
    let next_version = next_version.filter(|_| !unchanged);
    let diff = jfm_diff(&before, &patched.doc)?;
    let body = ValidatedAdfDocument::try_new(patched.doc)?;

    let mut warnings = patched.warnings;
    if let ContentMetadata::Confluence { content_type, .. } = current.metadata {
        // The untouched blocks are written back too, so media in the trash
        // anywhere in the body would be unlinked, not only in the edited part.
        if !unchanged {
            warnings.extend(check_unknown_media(
                &body,
                BodyWrite::Document,
                content_type,
                &id,
                checks.on_unknown_media,
            )?);
        }
        if !unchanged {
            if let PatchEdit::ReplaceSection { content, .. }
            | PatchEdit::AppendToSection { content, .. } = edit
            {
                let inserted = AdfDocument {
                    content: content.clone(),
                    ..AdfDocument::new()
                };
                warnings.extend(body_warnings(&inserted, LinkWrite::Update));
            }
            warnings.extend(check_write_anchors(api, &id, current, &body, checks.on_detach).await?);
            warnings.extend(check_write_draft(api, &id, current, checks.on_editor_draft).await?);
        }
    }

    Ok(PatchPlan {
        id,
        summary: patched.summary,
        target: patched.target,
        matches: patched.matches,
        body,
        read_body: current.body_adf.clone(),
        base_version,
        next_version,
        unchanged,
        warnings,
        diff,
    })
}

/// Repeats the checks of what sending `plan` could lose, some time after it
/// was made, as after a confirmation prompt: see [`recheck_write`].
///
/// A Jira issue has no inline comments or editor draft to check;
/// [`send_patch`] reads its description again.
pub async fn recheck_patch(
    api: &dyn AtlassianApi,
    plan: &PatchPlan,
    checks: PatchChecks,
) -> Result<Vec<String>> {
    if api.backend_name() == "jira" {
        return Ok(Vec::new());
    }
    recheck_write(
        api,
        &plan.id,
        plan.base_version,
        &plan.body,
        checks.on_detach,
        checks.on_editor_draft,
    )
    .await
}

/// Sends `plan`, unless it is [`PatchPlan::unchanged`].
///
/// A page or blog post is updated on condition that it is still at the
/// version the edit was made on, so a change made since is refused with a
/// version conflict. Jira cannot update on a condition, so the issue's
/// description is read again first and the edit refused if it has changed;
/// a change made between that read and the update is still overwritten.
/// Only the description of an issue is sent.
///
/// Returns the version a page or blog post is still at when Confluence
/// accepted the update but made no new one (see
/// [`AtlassianApi::update_content`]).
pub async fn send_patch(api: &dyn AtlassianApi, plan: &PatchPlan) -> Result<Option<u32>> {
    if plan.unchanged {
        return Ok(None);
    }
    if api.backend_name() == "jira" {
        let now = api.get_content(&plan.id).await?;
        if !same_body(now.body_adf.as_ref(), plan.read_body.as_ref()) {
            bail!(
                "The description of {} changed while the edit was being made. Nothing was \
                 written: make the edit again",
                plan.id
            );
        }
    }
    api.update_content(&plan.id, &plan.body, None, plan.base_version)
        .await
}

/// Whether two bodies as read are the same, an absent body being a `null` one.
fn same_body(a: Option<&serde_json::Value>, b: Option<&serde_json::Value>) -> bool {
    let null = serde_json::Value::Null;
    a.unwrap_or(&null) == b.unwrap_or(&null)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::adf_patch::{Matches, SectionSelector};
    use crate::atlassian::client::AtlassianClient;
    use crate::atlassian::confluence_api::ConfluenceApi;
    use crate::atlassian::confluence_media::UNKNOWN_MEDIA_ID;
    use crate::atlassian::confluence_types::ConfluenceContentType;
    use crate::atlassian::jira_api::JiraApi;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A body with a macro, a section to edit, and a section holding the
    /// highlight of inline comment 101 (marker `a`).
    fn body() -> serde_json::Value {
        json!({"version": 1, "type": "doc", "content": [
            {"type": "extension", "attrs": {
                "extensionType": "com.atlassian.confluence.macro.core",
                "extensionKey": "toc", "parameters": {"macroParams": {}}}},
            {"type": "heading", "attrs": {"level": 2}, "content": [
                {"type": "text", "text": "Install"}]},
            {"type": "paragraph", "content": [{"type": "text", "text": "Run it."}]},
            {"type": "heading", "attrs": {"level": 2}, "content": [
                {"type": "text", "text": "Usage"}]},
            {"type": "paragraph", "content": [
                {"type": "text", "text": "Call it "},
                {"type": "text", "text": "carefully", "marks": [{"type": "annotation",
                    "attrs": {"annotationType": "inlineComment", "id": "a"}}]},
                {"type": "text", "text": "."}]}
        ]})
    }

    fn page_json(version: u32, status: &str, body: &serde_json::Value) -> serde_json::Value {
        json!({
            "id": "12345", "title": "Old", "status": status, "spaceId": "98765",
            "version": {"number": version},
            "body": {"atlas_doc_format": {"value": body.to_string()}}
        })
    }

    /// A page `12345` at `version` with [`body`], its space, its inline
    /// comment 101 (open, on marker `a`), and an update that succeeds.
    async fn mock_page(version: u32, status: &str) -> MockServer {
        mock_page_with(version, status, &body()).await
    }

    /// [`mock_page`] with `page_body` in place of [`body`].
    async fn mock_page_with(
        version: u32,
        status: &str,
        page_body: &serde_json::Value,
    ) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(page_json(version, status, page_body)),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"key": "ENG"})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345/inline-comments"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"results": [{
                    "id": "101", "resolutionStatus": "open",
                    "version": {"authorId": "someone", "createdAt": "2026-01-01T00:00:00Z"},
                    "properties": {"inlineMarkerRef": "a", "inlineOriginalSelection": "carefully"}
                }]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;
        server
    }

    fn confluence(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "token").unwrap())
    }

    fn section(heading: &str) -> SectionSelector {
        SectionSelector {
            heading: heading.to_string(),
            level: None,
            occurrence: None,
        }
    }

    fn replace(heading: &str, markdown: &str) -> PatchEdit {
        PatchEdit::ReplaceSection {
            section: section(heading),
            content: parse_fragment(markdown, false, PatchProduct::Confluence).unwrap(),
        }
    }

    const REFUSE: PatchChecks = PatchChecks {
        expected_version: None,
        on_detach: OnDetach::Refuse(Some("pass --detach-comments")),
        on_unknown_media: OnUnknownMedia::Refuse(Some("pass --unlink-media")),
        on_editor_draft: OnEditorDraft::Refuse(Some("pass --overwrite-editor-draft")),
    };

    /// The bodies of the updates `server` received, as ADF.
    async fn sent(server: &MockServer) -> Vec<serde_json::Value> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PUT)
            .map(|r| r.body_json::<serde_json::Value>().unwrap())
            .collect()
    }

    /// Plans and sends `edit` of page 12345 on `server`.
    async fn patch_page(
        server: &MockServer,
        edit: &PatchEdit,
        checks: PatchChecks,
    ) -> Result<PatchPlan> {
        let confluence = confluence(server);
        let api = confluence.content(ConfluenceContentType::Page);
        let current = api.get_content("12345").await?;
        let plan = plan_patch(&api, &current, edit, checks).await?;
        send_patch(&api, &plan).await?;
        Ok(plan)
    }

    #[tokio::test]
    async fn a_section_edit_sends_the_rest_of_the_page_as_it_was() {
        let server = mock_page(3, "current").await;
        let plan = patch_page(&server, &replace("Install", "Build it."), REFUSE)
            .await
            .unwrap();
        assert_eq!(plan.base_version, Some(3));
        assert_eq!(plan.next_version, Some(4));
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        assert!(
            plan.diff.contains("-Run it.\n+Build it.\n"),
            "{}",
            plan.diff
        );

        let sent = sent(&server).await;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["version"]["number"], 4);
        assert_eq!(sent[0]["title"], "Old");
        let written: serde_json::Value =
            serde_json::from_str(sent[0]["body"]["value"].as_str().unwrap()).unwrap();
        let mut expected = body();
        expected["content"][2] = json!({"type": "paragraph", "content": [
            {"type": "text", "text": "Build it."}]});
        assert_eq!(written, expected);
    }

    /// Media in the trash in a section the edit does not touch is written
    /// back too, so the edit is refused unless unlinking it is allowed
    /// (rust-works/jiraiya#483).
    #[tokio::test]
    async fn media_in_the_trash_outside_the_edit_is_refused_unless_unlinked() {
        let mut page_body = body();
        page_body["content"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
                {"type": "media", "attrs": {"type": "file", "id": UNKNOWN_MEDIA_ID, "collection": ""}}
            ]}));
        let server = mock_page_with(3, "current", &page_body).await;

        let err = patch_page(&server, &replace("Install", "Build it."), REFUSE)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("pass --unlink-media"), "{err}");
        assert!(sent(&server).await.is_empty());

        let allowed = PatchChecks {
            on_unknown_media: OnUnknownMedia::Unlink,
            ..REFUSE
        };
        let plan = patch_page(&server, &replace("Install", "Build it."), allowed)
            .await
            .unwrap();
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains("UNKNOWN_ATTACHMENT")),
            "{:?}",
            plan.warnings
        );
        assert_eq!(sent(&server).await.len(), 1);
    }

    /// An edit of a page whose draft in the Confluence editor holds changes
    /// is refused unless overwriting it is allowed (rust-works/jiraiya#485).
    #[tokio::test]
    async fn an_edit_over_unpublished_editor_changes_is_refused_unless_allowed() {
        let server = mock_page(3, "current").await;
        crate::test_support::mount_editor_draft(
            &server,
            "pages",
            "12345",
            "Old",
            &crate::test_support::paragraph_body("Unpublished."),
        )
        .await;
        let err = patch_page(&server, &replace("Install", "Build it."), REFUSE)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("pass --overwrite-editor-draft"), "{err}");
        assert!(sent(&server).await.is_empty());
        let allowed = PatchChecks {
            on_editor_draft: OnEditorDraft::Overwrite,
            ..REFUSE
        };
        let plan = patch_page(&server, &replace("Install", "Build it."), allowed)
            .await
            .unwrap();
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains("in the Confluence editor differs")),
            "{:?}",
            plan.warnings
        );
        assert_eq!(sent(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn a_page_at_another_version_than_the_one_read_is_refused() {
        let server = mock_page(3, "current").await;
        let checks = PatchChecks {
            expected_version: Some(2),
            ..REFUSE
        };
        let err = patch_page(&server, &replace("Install", "Build it."), checks)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<AtlassianError>(),
                Some(AtlassianError::VersionConflict {
                    based_on: 2,
                    current: Some(3),
                    ..
                })
            ),
            "{err}"
        );
        assert!(sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_page_that_changes_after_the_read_is_not_overwritten() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page_json(
                3,
                "current",
                &body(),
            )))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page_json(
                4,
                "current",
                &body(),
            )))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"key": "ENG"})))
            .mount(&server)
            .await;
        let err = patch_page(&server, &replace("Install", "Build it."), REFUSE)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<AtlassianError>(),
                Some(AtlassianError::VersionConflict {
                    based_on: 3,
                    current: Some(4),
                    ..
                })
            ),
            "{err}"
        );
        assert!(sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn dropping_an_open_comments_highlight_is_refused_unless_allowed() {
        let server = mock_page(3, "current").await;
        let err = patch_page(&server, &replace("Usage", "Rewritten."), REFUSE)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with(
                "Refusing to write page 12345: the new body drops the highlight of 1 open inline \
                 comment (comment 101 on \"carefully\")"
            ),
            "{err}"
        );
        assert!(sent(&server).await.is_empty());

        let allowed = PatchChecks {
            on_detach: OnDetach::Allow,
            ..REFUSE
        };
        let plan = patch_page(&server, &replace("Usage", "Rewritten."), allowed)
            .await
            .unwrap();
        assert!(plan.warnings[0].starts_with("detaching 1 open inline comment"));
        assert_eq!(sent(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn rewording_a_highlight_warns_and_keeps_the_mark() {
        let server = mock_page(3, "current").await;
        let edit = PatchEdit::FindReplace {
            section: None,
            find: "carefully".to_string(),
            replace: "gently".to_string(),
            matches: Matches::Only,
        };
        let plan = patch_page(&server, &edit, REFUSE).await.unwrap();
        assert_eq!(
            plan.warnings,
            ["inline comment 101 will highlight \"gently\" instead of \"carefully\""]
        );
        assert_eq!(plan.matches, Some(1));
        let written: serde_json::Value =
            serde_json::from_str(sent(&server).await[0]["body"]["value"].as_str().unwrap())
                .unwrap();
        let mut expected = body();
        expected["content"][4]["content"][1]["text"] = json!("gently");
        assert_eq!(written, expected);
    }

    #[tokio::test]
    async fn new_content_gets_the_link_warnings_of_a_write() {
        let server = mock_page(3, "current").await;
        let edit = replace("Install", "See [docs](https://example.com \"Docs\").");
        let confluence = confluence(&server);
        let api = confluence.content(ConfluenceContentType::Page);
        let current = api.get_content("12345").await.unwrap();
        let plan = plan_patch(&api, &current, &edit, REFUSE).await.unwrap();
        assert_eq!(plan.warnings.len(), 1);
        assert!(
            plan.warnings[0].contains("link's title"),
            "{:?}",
            plan.warnings
        );
    }

    #[tokio::test]
    async fn a_trashed_page_is_not_edited() {
        let server = mock_page(3, "trashed").await;
        let err = patch_page(&server, &replace("Install", "x"), REFUSE)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<AtlassianError>(),
                Some(AtlassianError::PageNotWritable { .. })
            ),
            "{err}"
        );
        assert!(sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn an_unreadable_body_is_an_error() {
        let server = mock_page(3, "current").await;
        let confluence = confluence(&server);
        let api = confluence.content(ConfluenceContentType::Page);
        let mut current = api.get_content("12345").await.unwrap();
        current.body_adf = Some(json!({"content": 3}));
        let err = plan_patch(&api, &current, &replace("Install", "x"), REFUSE)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Failed to parse the current body of 12345");
    }

    // ── Jira ────────────────────────────────────────────────────────

    fn description() -> serde_json::Value {
        json!({"version": 1, "type": "doc", "content": [
            {"type": "heading", "attrs": {"level": 2}, "content": [
                {"type": "text", "text": "Steps"}]},
            {"type": "paragraph", "content": [{"type": "text", "text": "One."}]},
            {"type": "heading", "attrs": {"level": 2}, "content": [
                {"type": "text", "text": "Notes"}]},
            {"type": "paragraph", "content": [{"type": "text", "text": "Keep."}]}
        ]})
    }

    fn issue_json(description: &serde_json::Value) -> serde_json::Value {
        json!({"key": "PROJ-1", "fields": {"summary": "S", "description": description}})
    }

    /// Issue PROJ-1, read first with `first` as its description and then
    /// with `then`, accepting updates.
    async fn mock_issue(first: &serde_json::Value, then: &serde_json::Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_json(first)))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issue_json(then)))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        server
    }

    async fn patch_issue(server: &MockServer, edit: &PatchEdit) -> Result<PatchPlan> {
        let api = JiraApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "token")?);
        let current = api.get_content("PROJ-1").await?;
        let plan = plan_patch(&api, &current, edit, REFUSE).await?;
        send_patch(&api, &plan).await?;
        Ok(plan)
    }

    fn jira_replace(heading: &str, markdown: &str) -> PatchEdit {
        PatchEdit::ReplaceSection {
            section: section(heading),
            content: parse_fragment(markdown, false, PatchProduct::Jira).unwrap(),
        }
    }

    #[tokio::test]
    async fn an_issue_edit_sends_only_the_description_with_the_rest_unchanged() {
        let server = mock_issue(&description(), &description()).await;
        let plan = patch_issue(&server, &jira_replace("Steps", "Two."))
            .await
            .unwrap();
        assert_eq!(plan.next_version, None);
        let sent = sent(&server).await;
        assert_eq!(sent.len(), 1);
        let mut expected = description();
        expected["content"][1]["content"][0]["text"] = json!("Two.");
        assert_eq!(sent[0], json!({"fields": {"description": expected}}));
    }

    #[tokio::test]
    async fn an_issue_whose_description_changed_meanwhile_is_not_written() {
        let mut changed = description();
        changed["content"][3]["content"][0]["text"] = json!("Someone else's note.");
        let server = mock_issue(&description(), &changed).await;
        let err = patch_issue(&server, &jira_replace("Steps", "Two."))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "The description of PROJ-1 changed while the edit was being made. Nothing was \
             written: make the edit again"
        );
        assert!(sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn an_issue_without_a_description_has_no_section_or_text() {
        let server = mock_issue(&json!(null), &json!(null)).await;
        let err = patch_issue(&server, &jira_replace("Steps", "Two."))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "There is no heading \"Steps\": the document has no headings"
        );
        assert!(same_body(None, Some(&json!(null))));
        assert!(!same_body(None, Some(&json!({}))));
    }

    // ── Edits that change nothing (rust-works/jiraiya#598) ──────────

    /// Edits of [`body`] and [`description`] that leave them as they are:
    /// text replaced by itself, and a section given the body it has.
    fn no_ops(heading: &str, has: &str, product: PatchProduct) -> [PatchEdit; 2] {
        [
            PatchEdit::FindReplace {
                section: None,
                find: has.to_string(),
                replace: has.to_string(),
                matches: Matches::Only,
            },
            PatchEdit::ReplaceSection {
                section: section(heading),
                content: parse_fragment(has, false, product).unwrap(),
            },
        ]
    }

    #[tokio::test]
    async fn a_page_or_blog_post_edit_that_changes_nothing_sends_and_checks_nothing() {
        for edit in no_ops("Install", "Run it.", PatchProduct::Confluence) {
            // Version 3, so that a sent update would have been version 4.
            let server = mock_page(3, "current").await;
            let plan = patch_page(&server, &edit, REFUSE).await.unwrap();
            assert!(plan.unchanged, "{edit:?}");
            assert_eq!(plan.base_version, Some(3));
            assert_eq!(plan.next_version, None);
            assert_eq!(plan.diff, "");
            assert!(sent(&server).await.is_empty());
            let paths: Vec<String> = server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .map(|r| r.url.path().to_string())
                .collect();
            assert!(
                !paths.iter().any(|p| p.ends_with("/inline-comments")),
                "{paths:?}"
            );
        }

        let server = MockServer::start().await;
        crate::test_support::mount_sectioned_content(&server, ConfluenceContentType::BlogPost, "7")
            .await;
        let confluence = confluence(&server);
        let api = confluence.content(ConfluenceContentType::BlogPost);
        let current = api.get_content("7").await.unwrap();
        let [edit, _] = no_ops("Install", "Run it.", PatchProduct::Confluence);
        let plan = plan_patch(&api, &current, &edit, REFUSE).await.unwrap();
        assert!(plan.unchanged);
        send_patch(&api, &plan).await.unwrap();
        assert!(sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn an_edit_that_changes_nothing_warns_of_nothing_a_write_would_do() {
        // A link Confluence would replace on an update.
        let link = "[x](tel:+1)";
        let inserted = parse_fragment(link, false, PatchProduct::Confluence).unwrap();
        let doc = AdfDocument {
            content: inserted.clone(),
            ..AdfDocument::new()
        };
        assert_eq!(body_warnings(&doc, LinkWrite::Update).len(), 1);
        let mut page_body = body();
        page_body["content"][2] = serde_json::to_value(&inserted[0]).unwrap();
        let server = mock_page_with(3, "current", &page_body).await;
        let edit = replace("Install", link);
        let plan = patch_page(&server, &edit, REFUSE).await.unwrap();
        assert!(plan.unchanged);
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    }

    #[tokio::test]
    async fn an_edit_that_changes_nothing_still_checks_the_version_read() {
        let server = mock_page(3, "current").await;
        let checks = PatchChecks {
            expected_version: Some(2),
            ..REFUSE
        };
        let [edit, _] = no_ops("Install", "Run it.", PatchProduct::Confluence);
        let err = patch_page(&server, &edit, checks).await.unwrap_err();
        assert!(err.to_string().starts_with("Version conflict"), "{err}");
    }

    #[tokio::test]
    async fn an_issue_edit_that_changes_nothing_sends_nothing() {
        for edit in no_ops("Steps", "One.", PatchProduct::Jira) {
            let server = mock_issue(&description(), &description()).await;
            let plan = patch_issue(&server, &edit).await.unwrap();
            assert!(plan.unchanged, "{edit:?}");
            // Nor is the description read a second time.
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn a_sent_edit_reports_the_version_confluence_kept() {
        // Issue rust-works/jiraiya#596.
        let server = mock_page(3, "current").await;
        crate::test_support::mount_kept_version(&server, "pages", "12345", 3).await;
        let confluence = confluence(&server);
        let api = confluence.content(ConfluenceContentType::Page);
        let current = api.get_content("12345").await.unwrap();
        let plan = plan_patch(&api, &current, &replace("Install", "Build it."), REFUSE)
            .await
            .unwrap();
        assert_eq!(send_patch(&api, &plan).await.unwrap(), Some(3));
    }

    // ── Fragments ───────────────────────────────────────────────────

    #[test]
    fn a_fragment_is_markdown_or_an_adf_document() {
        for product in [PatchProduct::Confluence, PatchProduct::Jira] {
            let markdown = parse_fragment("Some *text*.", false, product).unwrap();
            let adf = parse_fragment(
                &json!({"version": 1, "type": "doc", "content": [
                    {"type": "paragraph", "content": [{"type": "text", "text": "x"}]}]})
                .to_string(),
                true,
                product,
            )
            .unwrap();
            assert_eq!(markdown[0].node_type, "paragraph");
            assert_eq!(adf, vec![AdfNode::paragraph(vec![AdfNode::text("x")])]);
            let err = parse_fragment("---\ntype: jira\n---\n\nBody\n", false, product)
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with("The new content is a whole JFM document"),
                "{err}"
            );
            let rule = parse_fragment("---\n\nAfter a rule.\n", false, product).unwrap();
            assert_eq!(rule[0].node_type, "rule");
        }
    }

    #[test]
    fn a_confluence_fragment_with_a_refused_attribute_is_refused() {
        let err = parse_fragment(
            "[x](https://example.com/a\u{7}b)",
            false,
            PatchProduct::Confluence,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("control character"), "{err}");
    }
}
