//! Archiving Confluence pages.
//!
//! Confluence REST API v2 has no archive operation, so this uses v1:
//! `POST /wiki/rest/api/content/archive`, which Atlassian marks experimental.
//! It accepts the pages and answers with a long-running task that archives
//! them. Atlassian publishes no operation that unarchives a page, so jiraiya
//! has none: archived pages are restored in Confluence itself.
//!
//! Server and Data Center do not serve it, so under a personal access token it
//! is refused before anything is sent.

use anyhow::{Context, Result};
use serde_json::json;

use super::{ConfluenceApi, ContentTypeHint, Gap};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_types::{
    ChildPage, ConfluenceContentType, ConfluenceLongTask, ConfluenceLongTaskRef, ContentParent,
    PAGE_CONTENT_TYPE,
};
use crate::atlassian::request_url::path_segment;
use crate::atlassian::unconfirmed_create::Create;

/// What is said before pages are archived.
pub const CANNOT_UNARCHIVE: &str = "jiraiya cannot unarchive a page, as Atlassian publishes no \
     API for it: it is restored in Confluence.";

/// What is said of archiving several pages in one request.
const SEVERAL_PAGES: &str = "Archiving several pages at once needs Confluence Premium or \
     Enterprise.";

/// What Confluence's refusal of several pages in one request says, as seen on
/// a Standard plan.
const NOT_ENTITLED_TO_BULK: &str = "not entitled to bulk archiving";

/// The path of the request that archives pages.
pub const ARCHIVE_PATH: &str = "/wiki/rest/api/content/archive";

/// A page about to be archived, as [`ConfluenceApi::plan_archive`] read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveSubject {
    /// The page ID.
    pub id: String,
    /// Its title.
    pub title: String,
    /// Its version number, when Confluence says.
    pub version: Option<u32>,
    /// The page or folder it sits under.
    pub parent: Option<ContentParent>,
    /// The current pages and folders directly under it that are not being
    /// archived with it.
    pub children_left: Vec<ChildPage>,
}

/// The pages one request is to archive, read and not yet changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivePlan {
    /// The pages, in the order given, each once.
    pub pages: Vec<ArchiveSubject>,
}

impl ArchivePlan {
    /// The IDs of the pages.
    pub fn ids(&self) -> Vec<&str> {
        self.pages.iter().map(|page| page.id.as_str()).collect()
    }

    /// The pages as messages name them: `page 1 (A) and page 2 (B)`.
    pub fn named(&self) -> String {
        let pages: Vec<String> = self
            .pages
            .iter()
            .map(|page| format!("page {} ({})", page.id, page.title))
            .collect();
        match pages.split_last() {
            Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
            Some((last, _)) => last.clone(),
            None => String::new(),
        }
    }

    /// What is said of the pages and folders under those being archived that
    /// are not archived with them; `None` when there are none.
    ///
    /// Confluence was seen to leave a page under an archived one current, and
    /// to move it up to the archived page's parent.
    pub fn children_note(&self) -> Option<String> {
        let ids = self.ids();
        let notes: Vec<String> = self
            .pages
            .iter()
            .filter(|page| !page.children_left.is_empty())
            .map(|page| {
                let children: Vec<String> = page
                    .children_left
                    .iter()
                    .map(|child| format!("{} {} ({})", child.content_type, child.id, child.title))
                    .collect();
                // A parent that is archived too is not where they end up.
                let up_to = match &page.parent {
                    Some(parent) if ids.contains(&parent.id.as_str()) => {
                        "in the page tree".to_string()
                    }
                    Some(parent) => format!("to {parent}"),
                    None => "to the top level of the space".to_string(),
                };
                format!(
                    "Directly under page {} and not archived, so staying current and moving up \
                     {up_to}, with what is under it: {}.",
                    page.id,
                    children.join(", ")
                )
            })
            .collect();
        (!notes.is_empty()).then(|| notes.join(" "))
    }

    /// What is said before several pages are archived at once; `None` for one.
    pub fn several_note(&self) -> Option<&'static str> {
        (self.pages.len() > 1).then_some(SEVERAL_PAGES)
    }

    /// Everything to say of the archive besides which pages it takes: what is
    /// left under them, what several need, and that jiraiya cannot undo it.
    pub fn consequences(&self) -> String {
        self.children_note()
            .into_iter()
            .chain(self.several_note().map(str::to_string))
            .chain(std::iter::once(CANNOT_UNARCHIVE.to_string()))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Why the finished `task` did not archive every page, where `left` are
    /// the pages read afterwards as not archived; `None` when it did.
    pub fn shortfall(
        &self,
        task: &ConfluenceLongTask,
        left: &[(String, String)],
    ) -> Option<String> {
        let failure = task.failure();
        if failure.is_none() && left.is_empty() {
            return None;
        }
        let mut why = failure
            .unwrap_or_else(|| format!("Confluence task {} finished without an error", task.id));
        if left.is_empty() {
            why.push_str(". Every page nevertheless reads as archived");
        } else {
            let pages: Vec<String> = left
                .iter()
                .map(|(id, status)| format!("{id} ({status})"))
                .collect();
            why.push_str(&format!(
                ". Not archived: page(s) {}; {} of {} read as archived",
                pages.join(", "),
                self.pages.len().saturating_sub(left.len()),
                self.pages.len()
            ));
        }
        Some(why)
    }

    /// The JSON body of the request that archives them.
    pub fn body(&self) -> Result<serde_json::Value> {
        let pages = self
            .pages
            .iter()
            .map(|page| Ok(json!({ "id": numeric_page_id(&page.id)? })))
            .collect::<Result<Vec<_>>>()?;
        Ok(json!({ "pages": pages }))
    }
}

/// `id` as the number the archive request carries.
fn numeric_page_id(id: &str) -> Result<u64> {
    path_segment("page ID", id)?;
    id.parse()
        .map_err(|_| anyhow::anyhow!("Invalid page ID {id:?}: it must be a number"))
}

/// `ids` as given, each once. Fails on none and on one that is no number.
pub fn archive_ids(ids: &[String]) -> Result<Vec<String>> {
    let mut unique: Vec<String> = Vec::new();
    for id in ids {
        let id = id.trim();
        numeric_page_id(id).context("Nothing was archived")?;
        if !unique.iter().any(|seen| seen == id) {
            unique.push(id.to_string());
        }
    }
    if unique.is_empty() {
        anyhow::bail!("Give at least one page ID to archive. Nothing was archived.");
    }
    Ok(unique)
}

impl ConfluenceApi {
    /// Reads the pages `ids` and what is directly under each, and plans
    /// archiving them, without changing anything.
    ///
    /// Every page must be current: one that is archived, trashed or a draft
    /// is refused, and so is an ID that is not a page's, with `hint`'s advice.
    pub async fn plan_archive(&self, ids: &[String], hint: ContentTypeHint) -> Result<ArchivePlan> {
        self.require_cloud("Archiving Confluence pages", Gap::CloudOnly)?;
        let ids = archive_ids(ids)?;
        let page = ConfluenceContentType::Page;
        let mut pages = Vec::with_capacity(ids.len());
        for id in &ids {
            let subject = self
                .hint_content_type(self.removal_subject(page, id).await, page, id, hint)
                .await
                .context("Nothing was archived")?;
            if subject.status != "current" {
                anyhow::bail!(
                    "Page {id} is {}: only a current page can be archived. Nothing was archived.",
                    if subject.status == "draft" {
                        "a draft that has never been published"
                    } else {
                        &subject.status
                    }
                );
            }
            let children_left = self
                .get_children_of(id, PAGE_CONTENT_TYPE)
                .await
                .with_context(|| {
                    format!("Failed to list what is under page {id}. Nothing was archived")
                })?
                .into_iter()
                .filter(|child| !ids.contains(&child.id))
                .collect();
            pages.push(ArchiveSubject {
                id: id.clone(),
                title: subject.title,
                version: subject.version,
                parent: subject.parent,
                children_left,
            });
        }
        Ok(ArchivePlan { pages })
    }

    /// Asks Confluence to archive the planned pages, and returns the ID of the
    /// long-running task that does it. Follow it with
    /// [`Self::wait_for_long_task`].
    ///
    /// `POST /wiki/rest/api/content/archive`.
    pub async fn send_archive(&self, plan: &ArchivePlan) -> Result<String> {
        self.require_cloud("Archiving Confluence pages", Gap::CloudOnly)?;
        let url = self.client.confluence_rest_url("content/archive");
        let ids = plan.ids();
        let first = ids.first().copied().unwrap_or_default();
        let unconfirmed = Create::new(
            format!(
                "The archive of page(s) {} may have been started",
                ids.join(", ")
            ),
            format!(
                "each with `confluence status get {first}` (MCP: `confluence_status_get`), \
                 whose content status says whether it is archived; Confluence archives in the \
                 background"
            ),
        );
        let response = self
            .client
            .post_json(&url, &plan.body()?)
            .await
            .map_err(|error| {
                unconfirmed
                    .send_failed(error.context("Failed to send the Confluence archive request"))
            })?;
        let response = AtlassianClient::ensure_created(response, &unconfirmed)
            .await
            .map_err(|error| {
                if ids.len() > 1 && error.to_string().contains(NOT_ENTITLED_TO_BULK) {
                    error.context(
                        "This site's Confluence plan archives one page per request, as several \
                         at once need Premium or Enterprise: archive them one at a time. \
                         Nothing was archived",
                    )
                } else {
                    error
                }
            })?;
        let task: ConfluenceLongTaskRef = AtlassianClient::parse_created(
            response,
            "Failed to parse the Confluence archive response",
            &unconfirmed,
        )
        .await?;
        Ok(task.id)
    }

    /// Reads the pages `ids` again after an archive task, and returns those
    /// that are not archived, each with its status or why it could not be
    /// read.
    pub async fn not_archived(&self, ids: &[&str]) -> Vec<(String, String)> {
        let mut left = Vec::new();
        for id in ids {
            match self.removal_subject(ConfluenceContentType::Page, id).await {
                Ok(subject) if subject.status == "archived" => {}
                Ok(subject) => left.push(((*id).to_string(), subject.status)),
                Err(error) => left.push(((*id).to_string(), format!("unreadable: {error:#}"))),
            }
        }
        left
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::confluence_api::ARCHIVE_CLI;
    use crate::atlassian::unconfirmed_create::is_unconfirmed;
    use crate::test_support::{mount_children, mount_state_page, pat_client, sent_requests};

    fn api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "token").unwrap())
    }

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_string()).collect()
    }

    /// A site holding current pages 1 and 2, page 2 under page 1, and page 3
    /// under page 2.
    async fn site() -> MockServer {
        let server = MockServer::start().await;
        for (id, children) in [("1", vec!["2"]), ("2", vec!["3"])] {
            mount_state_page(&server, "pages", id, "current").await;
            mount_children(&server, id, &children).await;
        }
        server
    }

    async fn plan(server: &MockServer, asked: &[&str]) -> Result<ArchivePlan> {
        api(server).plan_archive(&ids(asked), ARCHIVE_CLI).await
    }

    fn task(finished: bool, successful: bool) -> ConfluenceLongTask {
        ConfluenceLongTask {
            id: "9".to_string(),
            name: None,
            status: None,
            finished: Some(finished),
            successful,
            percentage_complete: 100,
            elapsed_ms: None,
            destination_id: None,
            pages_to_copy: None,
            messages: vec![],
            errors: vec![],
        }
    }

    #[test]
    fn ids_are_numbers_each_taken_once() {
        assert_eq!(
            archive_ids(&ids(&["2", " 1 ", "2"])).unwrap(),
            ids(&["2", "1"])
        );
        for (asked, why) in [
            (&[][..], "Give at least one page ID"),
            (&["abc"][..], "it must be a number"),
            (&["1", ""][..], "page ID"),
        ] {
            let error = format!("{:#}", archive_ids(&ids(asked)).unwrap_err());
            assert!(error.contains(why), "{error}");
            assert!(error.contains("othing was archived"), "{error}");
        }
    }

    #[tokio::test]
    async fn a_plan_lists_what_is_directly_under_a_page_and_not_archived() {
        let server = site().await;
        let plan_of_one = plan(&server, &["1"]).await.unwrap();
        assert_eq!(plan_of_one.named(), "page 1 (Plan)");
        assert_eq!(
            plan_of_one.consequences(),
            format!(
                "Directly under page 1 and not archived, so staying current and moving up to \
                 page 7, with what is under it: page 2 (Child 2). {CANNOT_UNARCHIVE}"
            )
        );
        assert_eq!(plan_of_one.body().unwrap(), json!({"pages": [{"id": 1}]}));

        // Page 2 is archived with page 1, so only page 3 is left behind.
        let both = plan(&server, &["1", "2"]).await.unwrap();
        assert_eq!(both.named(), "page 1 (Plan) and page 2 (Plan)");
        let said = both.consequences();
        assert!(!said.contains("under page 1"), "{said}");
        assert!(
            said.contains("Directly under page 2 and not archived, so staying current"),
            "{said}"
        );
        assert!(said.contains(SEVERAL_PAGES), "{said}");
    }

    #[test]
    fn the_note_says_where_what_is_left_goes() {
        let subject = |id: &str, parent: Option<&str>| ArchiveSubject {
            id: id.to_string(),
            title: "T".to_string(),
            version: None,
            parent: parent.map(|id| ContentParent {
                id: id.to_string(),
                content_type: None,
            }),
            children_left: vec![ChildPage {
                id: "30".to_string(),
                content_type: "folder".to_string(),
                title: "F".to_string(),
                status: "current".to_string(),
                parent_id: None,
                space_key: None,
            }],
        };
        let note = |pages| ArchivePlan { pages }.children_note().unwrap();
        assert!(note(vec![subject("1", None)]).contains("moving up to the top level of the space"));
        assert!(
            note(vec![subject("1", Some("2")), subject("2", None)]).starts_with(
                "Directly under page 1 and not archived, so staying current and moving \
                          up in the page tree, with what is under it: folder 30 (F)."
            )
        );
        let three = ArchivePlan {
            pages: vec![subject("1", None), subject("2", None), subject("3", None)],
        };
        assert_eq!(three.named(), "page 1 (T), page 2 (T) and page 3 (T)");
        assert_eq!(ArchivePlan { pages: vec![] }.named(), "");
        assert_eq!(ArchivePlan { pages: vec![] }.children_note(), None);
    }

    #[tokio::test]
    async fn only_current_pages_are_planned() {
        for (status, why) in [
            ("draft", "is a draft that has never been published"),
            ("archived", "is archived"),
            ("trashed", "is trashed"),
        ] {
            let server = MockServer::start().await;
            mount_state_page(&server, "pages", "1", status).await;
            let error = plan(&server, &["1"]).await.unwrap_err().to_string();
            assert_eq!(
                error,
                format!("Page 1 {why}: only a current page can be archived. Nothing was archived.")
            );
        }
    }

    #[tokio::test]
    async fn a_blog_post_is_named_as_one_and_an_unlisted_page_stops_the_plan() {
        let server = MockServer::start().await;
        mount_state_page(&server, "blogposts", "1", "current").await;
        // One cause: the 404 of the page lookup is not beneath it, which would
        // read as if the ID were not found (rust-works/jiraiya#876).
        let error = format!("{:#}", plan(&server, &["1"]).await.unwrap_err());
        assert_eq!(
            error,
            "Nothing was archived: 1 is a blog post, not a page: only pages can be archived"
        );

        let server = MockServer::start().await;
        mount_state_page(&server, "pages", "1", "current").await;
        let error = format!("{:#}", plan(&server, &["1"]).await.unwrap_err());
        assert!(
            error.starts_with("Failed to list what is under page 1. Nothing was archived"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn the_request_carries_the_ids_as_numbers_and_returns_the_task() {
        let server = site().await;
        Mock::given(method("POST"))
            .and(path(ARCHIVE_PATH))
            .and(body_json(json!({"pages": [{"id": 1}]})))
            .respond_with(
                ResponseTemplate::new(202)
                    .set_body_json(json!({"id": "9", "links": {"status": "/x"}})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let planned = plan(&server, &["1"]).await.unwrap();
        assert_eq!(api(&server).send_archive(&planned).await.unwrap(), "9");
    }

    #[tokio::test]
    async fn a_refusal_of_several_pages_says_to_give_one() {
        let refusal =
            json!({"statusCode": 400, "message": "This tenant is not entitled to bulk archiving."});
        for (asked, hinted) in [(&["1", "2"][..], true), (&["1"][..], false)] {
            let server = site().await;
            Mock::given(method("POST"))
                .and(path(ARCHIVE_PATH))
                .respond_with(ResponseTemplate::new(400).set_body_json(refusal.clone()))
                .mount(&server)
                .await;
            let planned = plan(&server, asked).await.unwrap();
            let error = api(&server).send_archive(&planned).await.unwrap_err();
            assert!(!is_unconfirmed(&error), "{error:#}");
            assert_eq!(
                format!("{error:#}").contains("archive them one at a time"),
                hinted,
                "{error:#}"
            );
        }
    }

    #[tokio::test]
    async fn a_lost_or_unreadable_answer_says_the_archive_may_have_started() {
        for (status, body) in [(502, ""), (202, "not json")] {
            let server = site().await;
            Mock::given(method("POST"))
                .and(path(ARCHIVE_PATH))
                .respond_with(ResponseTemplate::new(status).set_body_string(body))
                .mount(&server)
                .await;
            let planned = plan(&server, &["1"]).await.unwrap();
            let error = api(&server).send_archive(&planned).await.unwrap_err();
            assert!(is_unconfirmed(&error), "{error:#}");
            assert!(
                format!("{error:#}").contains("The archive of page(s) 1 may have been started"),
                "{error:#}"
            );
        }
    }

    #[tokio::test]
    async fn pages_not_read_as_archived_are_reported() {
        let server = MockServer::start().await;
        mount_state_page(&server, "pages", "1", "archived").await;
        mount_state_page(&server, "pages", "2", "current").await;
        let left = api(&server).not_archived(&["1", "2", "3"]).await;
        assert_eq!(left.len(), 2);
        assert_eq!(left[0], ("2".to_string(), "current".to_string()));
        assert_eq!(left[1].0, "3");
        assert!(left[1].1.starts_with("unreadable: "), "{}", left[1].1);
    }

    #[tokio::test]
    async fn a_shortfall_says_why_and_what_was_left() {
        let server = site().await;
        let planned = plan(&server, &["1", "2"]).await.unwrap();
        assert_eq!(planned.shortfall(&task(true, true), &[]), None);
        assert_eq!(
            planned.shortfall(&task(true, false), &[]).unwrap(),
            "Confluence task 9 failed. Every page nevertheless reads as archived"
        );
        assert_eq!(
            planned
                .shortfall(
                    &task(true, true),
                    &[("2".to_string(), "current".to_string())]
                )
                .unwrap(),
            "Confluence task 9 finished without an error. Not archived: page(s) 2 (current); 1 \
             of 2 read as archived"
        );
    }

    #[tokio::test]
    async fn archiving_is_refused_under_a_pat() {
        let server = MockServer::start().await;
        let api = ConfluenceApi::new(pat_client(&server.uri()));
        assert!(api.plan_archive(&ids(&["1"]), ARCHIVE_CLI).await.is_err());
        assert!(api
            .send_archive(&ArchivePlan { pages: vec![] })
            .await
            .is_err());
        assert!(sent_requests(&server).await.is_empty());
    }

    #[test]
    fn a_plan_naming_no_number_has_no_body() {
        let plan = ArchivePlan {
            pages: vec![ArchiveSubject {
                id: "abc".to_string(),
                title: "Plan".to_string(),
                version: None,
                parent: None,
                children_left: Vec::new(),
            }],
        };
        assert!(plan.body().is_err());
    }

    #[tokio::test]
    async fn an_archive_that_cannot_be_sent_says_so() {
        let plan = ArchivePlan {
            pages: vec![ArchiveSubject {
                id: "1".to_string(),
                title: "Plan".to_string(),
                version: None,
                parent: None,
                children_left: Vec::new(),
            }],
        };
        // Nothing listens there, so nothing can have been archived.
        let api = ConfluenceApi::new(
            AtlassianClient::new("http://127.0.0.1:1", "u@t.com", "token").unwrap(),
        );
        let error = api.send_archive(&plan).await.unwrap_err();
        assert!(
            format!("{error:#}").contains("Failed to send the Confluence archive request"),
            "{error:#}"
        );
    }
}
