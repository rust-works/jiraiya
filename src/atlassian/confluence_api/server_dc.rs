//! The Confluence Server and Data Center forms of calls whose Cloud form uses
//! REST API v2.
//!
//! Server and Data Center serve only the v1 API, at `/rest/api` under the
//! instance URL. The public methods of [`ConfluenceApi`] call these when the
//! client is signed in with a personal access token, and their Cloud code
//! otherwise; each one here returns the same type as its Cloud form. The
//! requests and response shapes follow Atlassian's Confluence Server REST
//! reference (8.5): IDs of spaces and labels are numbers, users have a user
//! name and key but no account ID, and listings page by offset (`start`).
//!
//! Where a Cloud listing hands back an opaque cursor, these hand back the
//! offset of the next response, read from `_links.next`, and take it back as
//! the cursor.

use anyhow::{Context, Result};
use serde::{Deserialize, Deserializer};

use super::{is_current, is_not_found, page_limit, ConfluenceApi};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_types::{
    BlogPostSummary, BlogPostSummaryPage, ChildPage, ConfluenceContentType, ConfluenceLabel,
    ConfluenceSpace, ConfluenceSpaceDetails, ConfluenceSpacePage, PageMetadata, PageSummary,
    PageSummaryPage, PageVersion, SinceFilter, PAGE_CONTENT_TYPE,
};
use crate::atlassian::request_url::{list_items, path_segment, query_value};

mod attachments;
mod removal;

pub(super) use removal::v1_queries;

/// The most labels one v1 label listing returns.
const LABEL_LIMIT: u32 = 200;

/// One response of a v1 listing.
#[derive(Deserialize)]
struct V1Listing<T> {
    #[serde(default = "Vec::new")]
    results: Vec<T>,
    #[serde(rename = "_links", default)]
    links: Option<V1Links>,
}

/// The `_links` of a v1 listing.
#[derive(Deserialize)]
struct V1Links {
    #[serde(default)]
    next: Option<String>,
}

impl<T> V1Listing<T> {
    /// The `_links.next` of this response, if there is a next one.
    fn next(&self) -> Option<&str> {
        self.links.as_ref().and_then(|l| l.next.as_deref())
    }
}

/// Reads an ID that v1 sends as a number (spaces, labels) or a string
/// (content).
fn id_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Id {
        Text(String),
        Number(u64),
    }
    Ok(match Id::deserialize(deserializer)? {
        Id::Text(text) => text,
        Id::Number(number) => number.to_string(),
    })
}

/// A v1 label.
#[derive(Deserialize)]
struct V1Label {
    #[serde(deserialize_with = "id_string")]
    id: String,
    name: String,
    #[serde(default)]
    prefix: String,
}

impl From<V1Label> for ConfluenceLabel {
    fn from(label: V1Label) -> Self {
        Self {
            id: label.id,
            name: label.name,
            prefix: label.prefix,
        }
    }
}

/// Something v1 refers to by ID only, such as an ancestor or a homepage.
#[derive(Deserialize)]
struct V1Ref {
    #[serde(deserialize_with = "id_string")]
    id: String,
}

/// A v1 user. Server and Data Center name users by user name and key.
#[derive(Deserialize)]
struct V1User {
    #[serde(default)]
    username: Option<String>,
    #[serde(rename = "userKey", default)]
    user_key: Option<String>,
}

impl V1User {
    /// The user name, or the user key when there is none.
    fn name(self) -> Option<String> {
        self.username.or(self.user_key)
    }
}

/// The `version` of v1 content.
#[derive(Deserialize)]
struct V1Version {
    number: u32,
    #[serde(default)]
    by: Option<V1User>,
    #[serde(default)]
    when: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(rename = "minorEdit", default)]
    minor_edit: bool,
}

impl From<V1Version> for PageVersion {
    fn from(version: V1Version) -> Self {
        Self {
            number: version.number,
            created_at: version.when.unwrap_or_default(),
            author_id: version.by.and_then(V1User::name).unwrap_or_default(),
            message: version.message.unwrap_or_default(),
            minor_edit: version.minor_edit,
        }
    }
}

/// The `history` of v1 content.
#[derive(Deserialize)]
struct V1History {
    #[serde(rename = "createdBy", default)]
    created_by: Option<V1User>,
    #[serde(rename = "createdDate", default)]
    created_date: Option<String>,
}

/// v1 content, with whichever of its expansions were asked for.
#[derive(Deserialize)]
struct V1Content {
    #[serde(deserialize_with = "id_string")]
    id: String,
    #[serde(rename = "type", default)]
    content_type: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    version: Option<V1Version>,
    #[serde(default)]
    history: Option<V1History>,
    #[serde(default)]
    ancestors: Option<Vec<V1Ref>>,
    #[serde(default)]
    space: Option<V1SpaceRef>,
}

/// The space of v1 content, as its `space` expansion gives it.
#[derive(Deserialize)]
struct V1SpaceRef {
    #[serde(deserialize_with = "id_string")]
    id: String,
    #[serde(default)]
    key: Option<String>,
}

impl V1Content {
    /// The content as a listing entry under `parent_id`.
    fn into_child(self, parent_id: Option<&str>) -> ChildPage {
        ChildPage {
            id: self.id,
            content_type: self
                .content_type
                .unwrap_or_else(|| PAGE_CONTENT_TYPE.to_string()),
            title: self.title,
            status: self.status.unwrap_or_default(),
            parent_id: parent_id.map(str::to_string),
            space_key: None,
        }
    }
}

impl V1Content {
    /// The user name (or key) of the author and the creation date, from the
    /// `history` expansion.
    fn created(&mut self) -> (Option<String>, Option<String>) {
        self.history.take().map_or((None, None), |h| {
            (h.created_by.and_then(V1User::name), h.created_date)
        })
    }
}

impl From<V1Content> for BlogPostSummary {
    fn from(mut content: V1Content) -> Self {
        let (author_id, created_at) = content.created();
        let (space_id, space_key) = content
            .space
            .map_or((None, None), |space| (Some(space.id), space.key));
        Self {
            id: content.id,
            title: content.title,
            status: content.status.unwrap_or_else(|| "current".to_string()),
            space_id,
            space_key,
            author_id,
            created_at,
        }
    }
}

impl From<V1Content> for PageSummary {
    fn from(mut content: V1Content) -> Self {
        let (author_id, created_at) = content.created();
        Self {
            id: content.id,
            title: content.title,
            status: content.status.unwrap_or_default(),
            parent_id: content
                .ancestors
                .and_then(|ancestors| ancestors.into_iter().last())
                .map(|parent| parent.id),
            author_id,
            created_at,
        }
    }
}

/// A v1 space, with whichever of its expansions were asked for.
#[derive(Deserialize)]
struct V1Space {
    #[serde(deserialize_with = "id_string")]
    id: String,
    #[serde(default)]
    key: String,
    #[serde(default)]
    name: String,
    #[serde(rename = "type", default)]
    type_: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    homepage: Option<V1Ref>,
    #[serde(default)]
    description: Option<V1SpaceDescription>,
    #[serde(default)]
    metadata: Option<V1SpaceMetadata>,
}

/// A v1 space description, in the representation that was asked for.
#[derive(Deserialize)]
struct V1SpaceDescription {
    #[serde(default)]
    plain: Option<V1SpaceDescriptionValue>,
}

/// One representation of a v1 space description.
#[derive(Deserialize)]
struct V1SpaceDescriptionValue {
    #[serde(default)]
    value: String,
}

/// The `metadata` of a v1 space.
#[derive(Deserialize)]
struct V1SpaceMetadata {
    #[serde(default)]
    labels: Option<V1Listing<V1Label>>,
}

impl From<V1Space> for ConfluenceSpace {
    fn from(space: V1Space) -> Self {
        Self {
            id: space.id,
            key: space.key,
            name: space.name,
            type_: space.type_.unwrap_or_default(),
            status: space.status.unwrap_or_default(),
            homepage_id: space.homepage.map(|h| h.id),
        }
    }
}

/// How an error names content of v1 type `found`, with its article.
fn type_noun(found: &str) -> String {
    let noun = if found == ConfluenceContentType::BlogPost.as_str() {
        ConfluenceContentType::BlogPost.noun()
    } else {
        found
    };
    let article = if noun.starts_with(['a', 'e', 'i', 'o', 'u']) {
        "an"
    } else {
        "a"
    };
    format!("{article} {noun}")
}

/// Fails, ending with `outcome` ("nothing was deleted"), unless content `id`
/// is of v1 type `wanted`, which `wanted_noun` names with its article.
/// Content whose type Confluence does not give fails too: v1 deletes content
/// of any type by ID, so a delete must know what it deletes.
fn ensure_type(
    id: &str,
    found: Option<&str>,
    wanted: &str,
    wanted_noun: &str,
    outcome: &str,
) -> Result<()> {
    match found {
        Some(found) if found == wanted => Ok(()),
        Some(found) => anyhow::bail!(
            "Confluence content {id} is {}, not {wanted_noun}, so {outcome}",
            type_noun(found)
        ),
        None => anyhow::bail!("Confluence did not say what content {id} is, so {outcome}"),
    }
}

/// `space_key` without surrounding blanks, as Cloud's key lookup reads it.
fn space_key_of(space_key: &str) -> Result<&str> {
    let space_key = space_key.trim();
    if space_key.is_empty() {
        anyhow::bail!("Space key must not be empty");
    }
    Ok(space_key)
}

/// The offset a cursor names, for a v1 listing. A cursor that a Server/Data
/// Center listing handed back is the offset of its next response.
fn cursor_offset(cursor: Option<&str>) -> Result<Option<u64>> {
    cursor
        .map(|cursor| {
            cursor.trim().parse::<u64>().map_err(|_| {
                anyhow::anyhow!(
                    "Invalid cursor {cursor:?}: on Confluence Server/Data Center a cursor is the \
                     offset (a number) that the previous listing returned"
                )
            })
        })
        .transpose()
}

/// The cursor for the response after one that started at `start` and held
/// `count` entries: the `start` of `next`, its `_links.next`, or `start +
/// count` if that link has none. `None` when there is no next response.
pub(super) fn next_cursor(next: Option<&str>, start: u64, count: usize) -> Option<String> {
    let next = next?;
    let offset = next
        .split_once('?')
        .and_then(|(_, query)| {
            query
                .split('&')
                .find_map(|pair| pair.strip_prefix("start="))
                .and_then(|value| value.parse::<u64>().ok())
        })
        .unwrap_or(start + count as u64);
    Some(offset.to_string())
}

impl ConfluenceApi {
    /// Fetches one response of a v1 listing, `what` naming it in errors.
    async fn v1_listing<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        what: &str,
    ) -> Result<V1Listing<T>> {
        let response = self
            .client
            .get_json(url)
            .await
            .with_context(|| format!("Failed to fetch {what}"))?;
        AtlassianClient::ensure_success(response)
            .await?
            .json()
            .await
            .with_context(|| format!("Failed to parse the {what} response"))
    }

    /// Fetches v1 content `id` with `query` (empty, or starting with `?`),
    /// as `T`, or `None` when Confluence answers 404.
    async fn v1_content<T: serde::de::DeserializeOwned>(
        &self,
        id: &str,
        query: &str,
    ) -> Result<Option<T>> {
        let url = format!(
            "{}{query}",
            self.client
                .confluence_rest_url(&format!("content/{}", path_segment("content ID", id)?))
        );
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch Confluence content")?;
        let response = match AtlassianClient::ensure_success(response).await {
            Err(error) if is_not_found(&error) => return Ok(None),
            response => response?,
        };
        Ok(Some(
            AtlassianClient::parse_json(
                response,
                "Failed to parse the Confluence content response",
            )
            .await?,
        ))
    }

    /// [`Self::get_labels_of`] on Server and Data Center:
    /// `GET /rest/api/content/{id}/label`, every response.
    pub(super) async fn v1_labels(&self, id: &str) -> Result<Vec<ConfluenceLabel>> {
        let url = self.client.confluence_rest_url(&format!(
            "content/{}/label?limit={LABEL_LIMIT}",
            path_segment("content ID", id)?
        ));
        let labels: Vec<V1Label> = self.drain_listing(url, "Confluence labels").await?;
        Ok(labels.into_iter().map(Into::into).collect())
    }

    /// [`Self::get_children`] on Server and Data Center:
    /// `GET /rest/api/content/{id}/child/page`, every response. Pages are the
    /// only content there that holds pages.
    pub(super) async fn v1_children(&self, id: &str) -> Result<Vec<ChildPage>> {
        let url = self.client.confluence_rest_url(&format!(
            "content/{}/child/page?limit={}",
            path_segment("content ID", id)?,
            page_limit(0)
        ));
        let children: Vec<V1Content> = self.drain_listing(url, "child pages").await?;
        Ok(children
            .into_iter()
            .filter(|child| is_current(child.status.as_deref()))
            .map(|child| child.into_child(Some(id)))
            .collect())
    }

    /// [`Self::get_space_roots`] on Server and Data Center:
    /// `GET /rest/api/space/{key}/content/page?depth=root`, every response.
    pub(super) async fn v1_space_roots(&self, space_key: &str) -> Result<Vec<ChildPage>> {
        let space_key = space_key_of(space_key)?;
        let url = self.client.confluence_rest_url(&format!(
            "space/{}/content/page?depth=root&limit={}",
            path_segment("space key", space_key)?,
            page_limit(0)
        ));
        let roots: Vec<V1Content> = self.drain_listing(url, "space root pages").await?;
        Ok(roots
            .into_iter()
            .filter(|root| is_current(root.status.as_deref()))
            .map(|root| root.into_child(None))
            .collect())
    }

    /// [`Self::list_spaces`] on Server and Data Center: `GET /rest/api/space`,
    /// with each key as its own `spaceKey` parameter. The cursor is an
    /// offset.
    pub(super) async fn v1_list_spaces(
        &self,
        keys: &[&str],
        type_: Option<&str>,
        status: Option<&str>,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<ConfluenceSpacePage> {
        let start = cursor_offset(cursor)?.unwrap_or(0);
        let mut url = self.client.confluence_rest_url(&format!(
            "space?limit={}&expand=homepage",
            page_limit(limit)
        ));
        for key in list_items(keys.iter().copied()) {
            url.push_str("&spaceKey=");
            url.push_str(&query_value(key));
        }
        if let Some(t) = type_ {
            url.push_str("&type=");
            url.push_str(&query_value(t));
        }
        if let Some(s) = status {
            url.push_str("&status=");
            url.push_str(&query_value(s));
        }
        if start > 0 {
            url.push_str(&format!("&start={start}"));
        }

        if limit == 0 {
            let spaces: Vec<V1Space> = self.drain_listing(url, "Confluence spaces").await?;
            return Ok(ConfluenceSpacePage {
                results: spaces.into_iter().map(Into::into).collect(),
                next_cursor: None,
            });
        }
        let listing: V1Listing<V1Space> = self.v1_listing(&url, "Confluence spaces").await?;
        let next_cursor = next_cursor(listing.next(), start, listing.results.len());
        Ok(ConfluenceSpacePage {
            results: listing.results.into_iter().map(Into::into).collect(),
            next_cursor,
        })
    }

    /// [`Self::get_space`] on Server and Data Center:
    /// `GET /rest/api/space/{key}`. v1 looks a space up only by key, and
    /// reports no permitted operations, creator or creation date.
    pub(super) async fn v1_get_space(&self, space_key: &str) -> Result<ConfluenceSpaceDetails> {
        let space_key = space_key_of(space_key)?;
        let url = self.client.confluence_rest_url(&format!(
            "space/{}?expand=description.plain,homepage,metadata.labels",
            path_segment("space key", space_key)?
        ));
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch Confluence space")?;
        let response = match AtlassianClient::ensure_success(response).await {
            Err(error) if is_not_found(&error) => {
                anyhow::bail!("Space with key \"{space_key}\" not found")
            }
            response => response?,
        };
        let mut space: V1Space =
            AtlassianClient::parse_json(response, "Failed to parse Confluence space response")
                .await?;
        let description = space
            .description
            .take()
            .and_then(|d| d.plain)
            .map(|p| p.value)
            .filter(|v| !v.is_empty());
        let mut labels: Vec<ConfluenceLabel> = Vec::new();
        if let Some(listing) = space.metadata.take().and_then(|m| m.labels) {
            let next = listing.next().map(str::to_string);
            labels.extend(listing.results.into_iter().map(ConfluenceLabel::from));
            // The expansion holds only the first labels of many.
            if let Some(next) = next {
                let url = self.client.confluence_rest_next_url(&next);
                let rest: Vec<V1Label> = self.drain_listing(url, "space labels").await?;
                labels.extend(rest.into_iter().map(ConfluenceLabel::from));
            }
        }
        Ok(ConfluenceSpaceDetails {
            space: space.into(),
            description,
            created_at: None,
            author_id: None,
            labels,
            operations: None,
        })
    }

    /// [`Self::list_blog_posts_by_key`] on Server and Data Center:
    /// `GET /rest/api/content?type=blogpost`, in one space with `spaceKey`.
    /// Each status, `current` or `trashed`, goes in its own `status`
    /// parameter. v1 cannot sort the listing, so a sort is refused before
    /// anything is sent. The cursor is an offset.
    pub(super) async fn v1_blog_posts(
        &self,
        space_key: Option<&str>,
        status: Option<&str>,
        sort: Option<&str>,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<BlogPostSummaryPage> {
        let statuses = list_items(status.unwrap_or_default().split(','));
        if let Some(other) = statuses
            .iter()
            .find(|s| !matches!(s.to_ascii_lowercase().as_str(), "current" | "trashed"))
        {
            anyhow::bail!(
                "Confluence Server/Data Center list blog posts by the status current or trashed, \
                 so the status {other:?} is not supported there"
            );
        }
        if let Some(sort) = sort {
            anyhow::bail!(
                "Confluence Server/Data Center cannot sort blog posts, so the sort order {sort:?} \
                 is not supported there"
            );
        }
        let space_key = space_key.map(space_key_of).transpose()?;
        let start = cursor_offset(cursor)?.unwrap_or(0);
        let mut url = self.client.confluence_rest_url(&format!(
            "content?type=blogpost&expand=space,history&limit={}",
            page_limit(limit)
        ));
        if let Some(key) = space_key {
            url.push_str("&spaceKey=");
            url.push_str(&query_value(key));
        }
        for status in statuses {
            url.push_str("&status=");
            url.push_str(&query_value(status));
        }
        if start > 0 {
            url.push_str(&format!("&start={start}"));
        }

        if limit == 0 {
            let posts: Vec<V1Content> = self.drain_listing(url, "Confluence blog posts").await?;
            return Ok(BlogPostSummaryPage {
                results: posts.into_iter().map(Into::into).collect(),
                next_cursor: None,
            });
        }
        let listing: V1Listing<V1Content> = self.v1_listing(&url, "Confluence blog posts").await?;
        let next_cursor = next_cursor(listing.next(), start, listing.results.len());
        Ok(BlogPostSummaryPage {
            results: listing.results.into_iter().map(Into::into).collect(),
            next_cursor,
        })
    }

    /// [`Self::list_space_pages_by_key`] on Server and Data Center:
    /// `GET /rest/api/space/{key}/content/page`. v1 lists only the current
    /// pages of a space, in its own order, so another status or any sort is
    /// refused before anything is sent. The cursor is an offset.
    pub(super) async fn v1_space_pages(
        &self,
        space_key: &str,
        status: Option<&str>,
        sort: Option<&str>,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<PageSummaryPage> {
        if let Some(status) = status.filter(|s| !s.trim().eq_ignore_ascii_case("current")) {
            anyhow::bail!(
                "Confluence Server/Data Center list only the current pages of a space, so the \
                 status {status:?} is not supported there"
            );
        }
        if let Some(sort) = sort {
            anyhow::bail!(
                "Confluence Server/Data Center cannot sort the pages of a space, so the sort \
                 order {sort:?} is not supported there"
            );
        }
        let space_key = space_key_of(space_key)?;
        let start = cursor_offset(cursor)?.unwrap_or(0);
        let mut url = self.client.confluence_rest_url(&format!(
            "space/{}/content/page?depth=all&expand=history,ancestors&limit={}",
            path_segment("space key", space_key)?,
            page_limit(limit)
        ));
        if start > 0 {
            url.push_str(&format!("&start={start}"));
        }

        if limit == 0 {
            let pages: Vec<V1Content> = self.drain_listing(url, "Confluence space pages").await?;
            return Ok(PageSummaryPage {
                results: pages.into_iter().map(Into::into).collect(),
                next_cursor: None,
            });
        }
        let listing: V1Listing<V1Content> = self.v1_listing(&url, "Confluence space pages").await?;
        let next_cursor = next_cursor(listing.next(), start, listing.results.len());
        Ok(PageSummaryPage {
            results: listing.results.into_iter().map(Into::into).collect(),
            next_cursor,
        })
    }

    /// Reads content `id` with its current version, and checks that it is
    /// `content_type` content: v1 reads any type by ID.
    async fn v1_current(&self, content_type: ConfluenceContentType, id: &str) -> Result<V1Content> {
        let Some(content) = self.v1_content::<V1Content>(id, "?expand=version").await? else {
            anyhow::bail!("No Confluence {content_type} has ID {id}");
        };
        match content.content_type.as_deref() {
            Some(found) if found != content_type.as_str() => anyhow::bail!(
                "Confluence content {id} is {}, not a {content_type}",
                type_noun(found)
            ),
            _ => Ok(content),
        }
    }

    /// [`Self::get_metadata_of`] on Server and Data Center:
    /// `GET /rest/api/content/{id}?expand=version`.
    pub(super) async fn v1_metadata(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
    ) -> Result<PageMetadata> {
        let content = self.v1_current(content_type, id).await?;
        Ok(PageMetadata {
            id: content.id,
            title: content.title,
            current_version: content.version.map(|v| v.number),
        })
    }

    /// [`Self::list_versions_of`] on Server and Data Center. See
    /// [`Self::v1_versions_from`].
    pub(super) async fn v1_versions(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        since: Option<&SinceFilter>,
        limit: u32,
    ) -> Result<(Vec<PageVersion>, bool)> {
        let current = self.v1_current(content_type, id).await?;
        self.v1_versions_from(current, since, limit).await
    }

    /// [`Self::get_history_of`] on Server and Data Center: the metadata and
    /// the versions from one read of the current version.
    pub(super) async fn v1_history(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        since: Option<&SinceFilter>,
        limit: u32,
    ) -> Result<(PageMetadata, Vec<PageVersion>, bool)> {
        let mut current = self.v1_current(content_type, id).await?;
        let metadata = PageMetadata {
            id: current.id.clone(),
            title: std::mem::take(&mut current.title),
            current_version: current.version.as_ref().map(|v| v.number),
        };
        let (versions, truncated) = self.v1_versions_from(current, since, limit).await?;
        Ok((metadata, versions, truncated))
    }

    /// The versions of `current`, newest first. v1 on Server and Data Center
    /// has no version listing, so after the current version this reads each
    /// older one with
    /// `GET /rest/api/content/{id}?status=historical&version={n}`: one
    /// request per version, until `limit` or `since` stops it. A version that
    /// answers 404 (deleted from the history) is skipped.
    async fn v1_versions_from(
        &self,
        current: V1Content,
        since: Option<&SinceFilter>,
        limit: u32,
    ) -> Result<(Vec<PageVersion>, bool)> {
        let id = current.id.as_str();
        let Some(latest) = current.version else {
            return Ok((Vec::new(), false));
        };
        let newest = latest.number;
        let mut collected = Vec::new();
        let mut next = Some(latest);
        for number in (1..=newest).rev() {
            if let Some(SinceFilter::Version(min)) = since {
                if number < *min {
                    break;
                }
            }
            let version = if let Some(version) = next.take() {
                version
            } else {
                let query = format!("?status=historical&version={number}&expand=version");
                match self.v1_content::<V1Content>(id, &query).await? {
                    Some(V1Content {
                        version: Some(version),
                        ..
                    }) => version,
                    _ => continue,
                }
            };
            let version = PageVersion::from(version);
            if since.is_some_and(|filter| !filter.matches(&version)) {
                break;
            }
            collected.push(version);
            if limit > 0 && collected.len() as u32 >= limit {
                // An older version is left out, unless `since` stops before it.
                let older = match since {
                    Some(SinceFilter::Version(min)) => number > *min,
                    _ => number > 1,
                };
                return Ok((collected, older));
            }
        }
        Ok((collected, false))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::{json, Value};
    use wiremock::matchers::{method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::auth::AtlassianAuth;
    use crate::atlassian::confluence_types::ConfluenceContentType::{BlogPost, Page};

    /// The context path the mock Server/Data Center site is installed under.
    pub(super) const CONTEXT: &str = "/confluence";

    /// A PAT API on `server` under [`CONTEXT`].
    pub(super) fn pat(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(
            AtlassianClient::with_auth(
                &format!("{}{CONTEXT}", server.uri()),
                &AtlassianAuth::Bearer {
                    token: "pat".into(),
                },
            )
            .unwrap(),
        )
    }

    /// Answers `GET {CONTEXT}{route}` (with `start`, when given, and with no
    /// `start` otherwise) with `body`.
    pub(super) async fn answer(server: &MockServer, route: &str, start: Option<&str>, body: Value) {
        let mock = Mock::given(method("GET")).and(path(format!("{CONTEXT}{route}")));
        let mock = match start {
            Some(start) => mock.and(query_param("start", start)),
            None => mock.and(query_param_is_missing("start")),
        };
        mock.respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    /// Every request `server` received, as `METHOD /path?query`.
    pub(super) async fn sent(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| {
                let query = r.url.query().map(|q| format!("?{q}")).unwrap_or_default();
                format!("{} {}{query}", r.method, r.url.path())
            })
            .collect()
    }

    /// A v1 listing of `results`, linking to `next` when given.
    pub(super) fn listing(results: Value, next: Option<&str>) -> Value {
        let size = results.as_array().map_or(0, Vec::len);
        let mut links = json!({"base": "https://host.example.com/confluence", "context": CONTEXT});
        if let Some(next) = next {
            links["next"] = json!(next);
        }
        json!({"results": results, "start": 0, "limit": 2, "size": size, "_links": links})
    }

    #[tokio::test]
    async fn labels_are_read_across_responses() {
        let server = MockServer::start().await;
        answer(
            &server,
            "/rest/api/content/12345/label",
            None,
            listing(
                json!([{"prefix": "global", "name": "release", "id": "7", "label": "release"}]),
                Some("/rest/api/content/12345/label?limit=200&start=1"),
            ),
        )
        .await;
        answer(
            &server,
            "/rest/api/content/12345/label",
            Some("1"),
            listing(json!([{"prefix": "my", "name": "todo", "id": 8}]), None),
        )
        .await;
        let labels = pat(&server).get_labels_of(BlogPost, "12345").await.unwrap();
        let labels: Vec<_> = labels
            .iter()
            .map(|l| (l.id.as_str(), l.name.as_str(), l.prefix.as_str()))
            .collect();
        assert_eq!(labels, [("7", "release", "global"), ("8", "todo", "my")]);
        assert_eq!(
            sent(&server).await,
            [
                "GET /confluence/rest/api/content/12345/label?limit=200",
                "GET /confluence/rest/api/content/12345/label?limit=200&start=1",
            ]
        );
    }

    #[tokio::test]
    async fn children_follow_a_next_link_that_holds_the_context_path() {
        let server = MockServer::start().await;
        answer(
            &server,
            "/rest/api/content/12345/child/page",
            None,
            listing(
                json!([
                    {"id": "1", "type": "page", "status": "current", "title": "One"},
                    {"id": "2", "type": "page", "status": "draft", "title": "Draft"}
                ]),
                Some("/confluence/rest/api/content/12345/child/page?limit=250&start=2"),
            ),
        )
        .await;
        answer(
            &server,
            "/rest/api/content/12345/child/page",
            Some("2"),
            listing(json!([{"id": "3", "title": "Three"}]), None),
        )
        .await;
        let api = pat(&server);
        for children in [
            api.get_children("12345").await.unwrap(),
            api.get_children_of("12345", "page").await.unwrap(),
        ] {
            let children: Vec<_> = children
                .iter()
                .map(|c| {
                    (
                        c.id.as_str(),
                        c.content_type.as_str(),
                        c.title.as_str(),
                        c.status.as_str(),
                        c.parent_id.as_deref(),
                    )
                })
                .collect();
            assert_eq!(
                children,
                [
                    ("1", "page", "One", "current", Some("12345")),
                    ("3", "page", "Three", "", Some("12345")),
                ]
            );
        }
        assert_eq!(sent(&server).await.len(), 4);
    }

    #[tokio::test]
    async fn only_pages_have_children_on_server_dc() {
        let server = MockServer::start().await;
        let error = pat(&server)
            .get_children_of("12345", "folder")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("have no \"folder\" content"), "{error}");
        assert!(sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn space_roots_are_the_root_pages() {
        let server = MockServer::start().await;
        answer(
            &server,
            "/rest/api/space/SPACE/content/page",
            None,
            listing(
                json!([
                    {"id": "1", "type": "page", "status": "current", "title": "Home"},
                    {"id": "2", "type": "page", "status": "trashed", "title": "Gone"}
                ]),
                None,
            ),
        )
        .await;
        let roots = pat(&server).get_space_roots("SPACE").await.unwrap();
        let roots: Vec<_> = roots
            .iter()
            .map(|r| (r.id.as_str(), r.title.as_str(), r.parent_id.is_none()))
            .collect();
        assert_eq!(roots, [("1", "Home", true)]);
        assert_eq!(
            sent(&server).await,
            ["GET /confluence/rest/api/space/SPACE/content/page?depth=root&limit=250"]
        );
    }

    /// A v1 space as `GET /rest/api/space` lists it with `expand=homepage`.
    fn space(id: u64, key: &str) -> Value {
        json!({
            "id": id, "key": key, "name": format!("Space {key}"), "type": "global",
            "status": "current",
            "homepage": {"id": "100", "type": "page", "status": "current", "title": "Home"},
            "_links": {"webui": format!("/display/{key}")}
        })
    }

    #[tokio::test]
    async fn spaces_page_by_offset() {
        let server = MockServer::start().await;
        answer(
            &server,
            "/rest/api/space",
            Some("25"),
            listing(
                json!([space(98306, "A"), {"id": 98307, "key": "B"}]),
                Some("/rest/api/space?spaceKey=A&spaceKey=B&limit=2&start=27"),
            ),
        )
        .await;
        let page = pat(&server)
            .list_spaces(
                &["A", " ", "B&x"],
                Some("global"),
                Some("current"),
                Some("25"),
                2,
            )
            .await
            .unwrap();
        assert_eq!(page.next_cursor.as_deref(), Some("27"));
        let first = &page.results[0];
        assert_eq!(
            (
                first.id.as_str(),
                first.key.as_str(),
                first.name.as_str(),
                first.type_.as_str(),
                first.status.as_str(),
                first.homepage_id.as_deref()
            ),
            ("98306", "A", "Space A", "global", "current", Some("100"))
        );
        let second = &page.results[1];
        assert_eq!(
            (
                second.id.as_str(),
                second.name.as_str(),
                second.homepage_id.as_deref()
            ),
            ("98307", "", None)
        );
        assert_eq!(
            sent(&server).await,
            [
                "GET /confluence/rest/api/space?limit=2&expand=homepage&spaceKey=A&spaceKey=B%26x\
              &type=global&status=current&start=25"
            ]
        );
    }

    #[tokio::test]
    async fn every_space_is_listed_with_a_limit_of_zero() {
        let server = MockServer::start().await;
        answer(
            &server,
            "/rest/api/space",
            None,
            listing(
                json!([space(1, "A")]),
                Some("/rest/api/space?limit=250&start=1"),
            ),
        )
        .await;
        answer(
            &server,
            "/rest/api/space",
            Some("1"),
            listing(json!([space(2, "B")]), None),
        )
        .await;
        let page = pat(&server)
            .list_spaces(&[], None, None, None, 0)
            .await
            .unwrap();
        let keys: Vec<_> = page.results.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(keys, ["A", "B"]);
        assert_eq!(page.next_cursor, None);
    }

    #[tokio::test]
    async fn a_cursor_that_is_no_offset_sends_nothing() {
        let server = MockServer::start().await;
        let api = pat(&server);
        let errors = [
            api.list_spaces(&[], None, None, Some("abc"), 10)
                .await
                .unwrap_err(),
            api.list_space_pages_by_key("SPACE", None, None, Some("abc"), 10)
                .await
                .unwrap_err(),
        ];
        for error in errors {
            assert!(
                error.to_string().contains("cursor is the offset"),
                "{error}"
            );
        }
        assert!(sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_space_is_read_by_key_with_its_labels() {
        let server = MockServer::start().await;
        let mut body = space(98306, "SPACE");
        body["description"] = json!({"plain": {"value": "About it", "representation": "plain"}});
        body["metadata"] = json!({"labels": listing(
            json!([{"prefix": "global", "name": "team", "id": 5}]),
            None,
        )});
        answer(&server, "/rest/api/space/SPACE", None, body).await;
        let details = pat(&server).get_space(" SPACE ").await.unwrap();
        assert_eq!(details.space.id, "98306");
        assert_eq!(details.space.homepage_id.as_deref(), Some("100"));
        assert_eq!(details.description.as_deref(), Some("About it"));
        let labels: Vec<_> = details.labels.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(labels, ["team"]);
        assert!(details.operations.is_none());
        assert_eq!((&details.created_at, &details.author_id), (&None, &None));
        assert_eq!(
            sent(&server).await,
            ["GET /confluence/rest/api/space/SPACE\
                 ?expand=description.plain,homepage,metadata.labels"]
        );
        let json = serde_json::to_value(&details).unwrap();
        assert!(json.get("operations").is_none(), "{json}");
    }

    #[tokio::test]
    async fn space_labels_beyond_the_expansion_are_read_too() {
        let server = MockServer::start().await;
        let mut body = space(98306, "SPACE");
        body["metadata"] = json!({"labels": listing(
            json!([{"prefix": "global", "name": "team", "id": 5}]),
            Some("/rest/api/space/SPACE/label?start=1"),
        )});
        answer(&server, "/rest/api/space/SPACE", None, body).await;
        answer(
            &server,
            "/rest/api/space/SPACE/label",
            Some("1"),
            listing(json!([{"prefix": "global", "name": "docs", "id": 6}]), None),
        )
        .await;
        let details = pat(&server).get_space("SPACE").await.unwrap();
        let labels: Vec<_> = details.labels.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(labels, ["team", "docs"]);
    }

    #[tokio::test]
    async fn space_keys_are_trimmed_and_must_not_be_blank() {
        let server = MockServer::start().await;
        answer(
            &server,
            "/rest/api/space/ENG/content/page",
            None,
            listing(json!([{"id": "1", "title": "Home"}]), None),
        )
        .await;
        let api = pat(&server);
        assert_eq!(api.get_space_roots(" ENG ").await.unwrap().len(), 1);
        let page = api
            .list_space_pages_by_key("ENG ", None, None, None, 10)
            .await
            .unwrap();
        assert_eq!(page.results.len(), 1);
        for error in [
            api.get_space_roots(" ").await.unwrap_err(),
            api.list_space_pages_by_key("", None, None, None, 10)
                .await
                .unwrap_err(),
        ] {
            assert_eq!(error.to_string(), "Space key must not be empty");
        }
        assert_eq!(sent(&server).await.len(), 2);
    }

    #[tokio::test]
    async fn a_space_without_a_description_or_labels_reads_as_empty() {
        let server = MockServer::start().await;
        let mut body = space(98306, "SPACE");
        body["description"] = json!({"plain": {"value": ""}});
        answer(&server, "/rest/api/space/SPACE", None, body).await;
        let details = pat(&server).get_space("SPACE").await.unwrap();
        assert_eq!(details.description, None);
        assert!(details.labels.is_empty());
    }

    #[tokio::test]
    async fn a_missing_space_or_blank_key_is_an_error() {
        let server = MockServer::start().await;
        let api = pat(&server);
        let error = api.get_space("NOPE").await.unwrap_err().to_string();
        assert_eq!(error, "Space with key \"NOPE\" not found");
        let error = api.get_space("  ").await.unwrap_err().to_string();
        assert_eq!(error, "Space key must not be empty");
        assert_eq!(sent(&server).await.len(), 1);

        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        assert!(api.get_space("SPACE").await.is_err());
    }

    #[tokio::test]
    async fn space_pages_are_read_with_their_parent_and_author() {
        let server = MockServer::start().await;
        answer(
            &server,
            "/rest/api/space/SPACE/content/page",
            Some("4"),
            listing(
                json!([
                    {
                        "id": "11", "type": "page", "status": "current", "title": "Child",
                        "ancestors": [{"id": "1"}, {"id": "10"}],
                        "history": {
                            "latest": true,
                            "createdBy": {"type": "known", "username": "alice", "userKey": "k1"},
                            "createdDate": "2024-01-02T03:04:05.000+10:00"
                        }
                    },
                    {"id": "1", "title": "Home", "ancestors": [], "history": {"latest": true}}
                ]),
                Some("/rest/api/space/SPACE/content/page?limit=2&start=6"),
            ),
        )
        .await;
        let page = pat(&server)
            .list_space_pages_by_key("SPACE", Some("Current"), None, Some("4"), 2)
            .await
            .unwrap();
        assert_eq!(page.next_cursor.as_deref(), Some("6"));
        let child = &page.results[0];
        assert_eq!(
            (
                child.id.as_str(),
                child.status.as_str(),
                child.parent_id.as_deref(),
                child.author_id.as_deref(),
                child.created_at.as_deref()
            ),
            (
                "11",
                "current",
                Some("10"),
                Some("alice"),
                Some("2024-01-02T03:04:05.000+10:00")
            )
        );
        let home = &page.results[1];
        assert_eq!(
            (home.parent_id.as_deref(), home.author_id.as_deref()),
            (None, None)
        );
        assert_eq!(
            sent(&server).await,
            ["GET /confluence/rest/api/space/SPACE/content/page\
                 ?depth=all&expand=history,ancestors&limit=2&start=4"]
        );
    }

    #[tokio::test]
    async fn every_space_page_is_listed_with_a_limit_of_zero() {
        let server = MockServer::start().await;
        answer(
            &server,
            "/rest/api/space/SPACE/content/page",
            None,
            listing(json!([{"id": "1", "title": "Home"}]), None),
        )
        .await;
        let page = pat(&server)
            .list_space_pages_by_key("SPACE", None, None, None, 0)
            .await
            .unwrap();
        assert_eq!(page.results.len(), 1);
        assert_eq!(page.next_cursor, None);
    }

    #[tokio::test]
    async fn space_pages_refuse_another_status_or_a_sort() {
        let server = MockServer::start().await;
        let api = pat(&server);
        let error = api
            .list_space_pages_by_key("SPACE", Some("trashed"), None, None, 10)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("the status \"trashed\""), "{error}");
        let error = api
            .list_space_pages_by_key("SPACE", None, Some("-title"), None, 10)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("the sort order \"-title\""), "{error}");
        assert!(sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn blog_posts_of_a_space_are_read_with_their_space_and_author() {
        let server = MockServer::start().await;
        answer(
            &server,
            "/rest/api/content",
            Some("4"),
            listing(
                json!([
                    {
                        "id": "21", "type": "blogpost", "status": "current", "title": "News",
                        "space": {"id": 98_305, "key": "SPACE", "name": "Space"},
                        "history": {
                            "latest": true,
                            "createdBy": {"type": "known", "userKey": "k1"},
                            "createdDate": "2024-01-02T03:04:05.000+10:00"
                        }
                    },
                    {"id": "22", "type": "blogpost", "title": "Old"}
                ]),
                Some("/rest/api/content?type=blogpost&limit=2&start=6"),
            ),
        )
        .await;
        let page = pat(&server)
            .list_blog_posts_by_key(
                Some(" SPACE "),
                Some("current, trashed"),
                None,
                Some("4"),
                2,
            )
            .await
            .unwrap();
        assert_eq!(page.next_cursor.as_deref(), Some("6"));
        let post = &page.results[0];
        assert_eq!(
            (
                post.id.as_str(),
                post.title.as_str(),
                post.status.as_str(),
                post.space_id.as_deref(),
                post.author_id.as_deref(),
                post.created_at.as_deref()
            ),
            (
                "21",
                "News",
                "current",
                Some("98305"),
                Some("k1"),
                Some("2024-01-02T03:04:05.000+10:00")
            )
        );
        assert_eq!(post.space_key.as_deref(), Some("SPACE"));
        let old = &page.results[1];
        assert_eq!(old.space_key, None);
        assert_eq!(
            (
                old.status.as_str(),
                old.space_id.as_deref(),
                old.author_id.as_deref()
            ),
            ("current", None, None)
        );
        assert_eq!(
            sent(&server).await,
            [
                "GET /confluence/rest/api/content?type=blogpost&expand=space,history&limit=2\
                 &spaceKey=SPACE&status=current&status=trashed&start=4"
            ]
        );
    }

    #[tokio::test]
    async fn every_blog_post_of_the_site_is_listed_with_a_limit_of_zero() {
        let server = MockServer::start().await;
        answer(
            &server,
            "/rest/api/content",
            None,
            listing(
                json!([{"id": "21", "title": "One"}]),
                Some("/confluence/rest/api/content?type=blogpost&limit=250&start=1"),
            ),
        )
        .await;
        answer(
            &server,
            "/rest/api/content",
            Some("1"),
            listing(json!([{"id": "22", "title": "Two"}]), None),
        )
        .await;
        let page = pat(&server)
            .list_blog_posts_by_key(None, None, None, None, 0)
            .await
            .unwrap();
        let ids: Vec<_> = page.results.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["21", "22"]);
        assert_eq!(page.next_cursor, None);
        assert_eq!(
            sent(&server).await,
            [
                "GET /confluence/rest/api/content?type=blogpost&expand=space,history&limit=250",
                "GET /confluence/rest/api/content?type=blogpost&limit=250&start=1",
            ]
        );
    }

    #[tokio::test]
    async fn blog_posts_refuse_drafts_a_sort_a_blank_space_and_a_bad_cursor() {
        let server = MockServer::start().await;
        let api = pat(&server);
        for (space, status, sort, cursor, expected) in [
            (
                None,
                Some("current,Draft"),
                None,
                None,
                "the status \"Draft\" is not supported",
            ),
            (
                None,
                Some("deleted"),
                None,
                None,
                "the status \"deleted\" is not supported",
            ),
            (
                None,
                None,
                Some("-created-date"),
                None,
                "the sort order \"-created-date\"",
            ),
            (Some(" "), None, None, None, "Space key must not be empty"),
            (None, None, None, Some("abc"), "Invalid cursor \"abc\""),
        ] {
            let error = api
                .list_blog_posts_by_key(space, status, sort, cursor, 10)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{error}");
        }
        assert!(sent(&server).await.is_empty());
    }

    /// v1 content `12345` at version `number`.
    fn version(number: u32, content_type: &str) -> Value {
        json!({
            "id": "12345", "type": content_type, "status": "current", "title": "Title",
            "version": {
                "by": {"type": "known", "username": format!("user{number}")},
                "when": format!("2024-01-0{number}T00:00:00.000Z"),
                "message": format!("edit {number}"),
                "number": number,
                "minorEdit": number == 2
            }
        })
    }

    /// Mounts content `12345` at version 4, with versions 3 and 1 in its
    /// history and version 2 deleted from it.
    async fn mount_history(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path(format!("{CONTEXT}/rest/api/content/12345")))
            .and(query_param_is_missing("status"))
            .respond_with(ResponseTemplate::new(200).set_body_json(version(4, "page")))
            .mount(server)
            .await;
        for number in [3, 1] {
            Mock::given(method("GET"))
                .and(path(format!("{CONTEXT}/rest/api/content/12345")))
                .and(query_param("status", "historical"))
                .and(query_param("version", number.to_string()))
                .respond_with(ResponseTemplate::new(200).set_body_json(version(number, "page")))
                .mount(server)
                .await;
        }
    }

    #[tokio::test]
    async fn metadata_reads_the_current_version() {
        let server = MockServer::start().await;
        mount_history(&server).await;
        let metadata = pat(&server).get_metadata_of(Page, "12345").await.unwrap();
        assert_eq!(
            (
                metadata.id.as_str(),
                metadata.title.as_str(),
                metadata.current_version
            ),
            ("12345", "Title", Some(4))
        );
        assert_eq!(
            sent(&server).await,
            ["GET /confluence/rest/api/content/12345?expand=version"]
        );
    }

    #[tokio::test]
    async fn metadata_names_the_type_the_id_belongs_to() {
        let server = MockServer::start().await;
        let api = pat(&server);
        let error = api.get_metadata_of(Page, "12345").await.unwrap_err();
        assert_eq!(error.to_string(), "No Confluence page has ID 12345");

        for (found, expected, message) in [
            (
                "blogpost",
                Page,
                "Confluence content 12345 is a blog post, not a page",
            ),
            (
                "page",
                BlogPost,
                "Confluence content 12345 is a page, not a blog post",
            ),
            (
                "comment",
                Page,
                "Confluence content 12345 is a comment, not a page",
            ),
        ] {
            server.reset().await;
            answer(&server, "/rest/api/content/12345", None, version(1, found)).await;
            let error = api.get_metadata_of(expected, "12345").await.unwrap_err();
            assert_eq!(error.to_string(), message);
        }
        server.reset().await;
        answer(
            &server,
            "/rest/api/content/12345",
            None,
            version(1, "blogpost"),
        )
        .await;
        let metadata = api.get_metadata_of(BlogPost, "12345").await.unwrap();
        assert_eq!(metadata.current_version, Some(1));
    }

    #[tokio::test]
    async fn versions_are_read_one_by_one_newest_first() {
        let server = MockServer::start().await;
        mount_history(&server).await;
        let (versions, truncated) = pat(&server)
            .list_versions_of(Page, "12345", None, 0)
            .await
            .unwrap();
        assert!(!truncated);
        let read: Vec<_> = versions
            .iter()
            .map(|v| {
                (
                    v.number,
                    v.author_id.as_str(),
                    v.created_at.as_str(),
                    v.message.as_str(),
                    v.minor_edit,
                )
            })
            .collect();
        assert_eq!(
            read,
            [
                (4, "user4", "2024-01-04T00:00:00.000Z", "edit 4", false),
                (3, "user3", "2024-01-03T00:00:00.000Z", "edit 3", false),
                (1, "user1", "2024-01-01T00:00:00.000Z", "edit 1", false),
            ]
        );
        let base = "GET /confluence/rest/api/content/12345";
        assert_eq!(
            sent(&server).await,
            [
                format!("{base}?expand=version"),
                format!("{base}?status=historical&version=3&expand=version"),
                format!("{base}?status=historical&version=2&expand=version"),
                format!("{base}?status=historical&version=1&expand=version"),
            ]
        );
    }

    #[tokio::test]
    async fn versions_stop_at_the_limit_or_since() {
        let server = MockServer::start().await;
        mount_history(&server).await;
        let api = pat(&server);
        let numbers =
            |versions: &[PageVersion]| versions.iter().map(|v| v.number).collect::<Vec<_>>();

        let (versions, truncated) = api.list_versions_of(Page, "12345", None, 2).await.unwrap();
        assert_eq!((numbers(&versions), truncated), (vec![4, 3], true));

        server.reset().await;
        mount_history(&server).await;
        let since = SinceFilter::Version(3);
        let (versions, truncated) = api
            .list_versions_of(Page, "12345", Some(&since), 0)
            .await
            .unwrap();
        assert_eq!((numbers(&versions), truncated), (vec![4, 3], false));
        // Version 2 and older are never asked for.
        assert_eq!(sent(&server).await.len(), 2);

        let since = SinceFilter::parse("2024-01-04").unwrap();
        let (versions, truncated) = api
            .list_versions_of(Page, "12345", Some(&since), 0)
            .await
            .unwrap();
        assert_eq!((numbers(&versions), truncated), (vec![4], false));

        let (versions, truncated) = api.list_versions_of(Page, "12345", None, 1).await.unwrap();
        assert_eq!((numbers(&versions), truncated), (vec![4], true));
    }

    #[tokio::test]
    async fn history_reads_the_current_version_once() {
        let server = MockServer::start().await;
        mount_history(&server).await;
        let (metadata, versions, truncated) = pat(&server)
            .get_history_of(Page, "12345", None, 2)
            .await
            .unwrap();
        assert_eq!(
            (
                metadata.id.as_str(),
                metadata.title.as_str(),
                metadata.current_version
            ),
            ("12345", "Title", Some(4))
        );
        let numbers: Vec<_> = versions.iter().map(|v| v.number).collect();
        assert_eq!((numbers, truncated), (vec![4, 3], true));
        assert_eq!(
            sent(&server).await,
            [
                "GET /confluence/rest/api/content/12345?expand=version",
                "GET /confluence/rest/api/content/12345?status=historical&version=3&expand=version",
            ]
        );
    }

    #[tokio::test]
    async fn a_limit_that_meets_since_is_not_truncated() {
        let server = MockServer::start().await;
        mount_history(&server).await;
        let since = SinceFilter::Version(3);
        let (versions, truncated) = pat(&server)
            .list_versions_of(Page, "12345", Some(&since), 2)
            .await
            .unwrap();
        assert_eq!((versions.len(), truncated), (2, false));
        let since = SinceFilter::Version(2);
        let (versions, truncated) = pat(&server)
            .list_versions_of(Page, "12345", Some(&since), 2)
            .await
            .unwrap();
        assert_eq!((versions.len(), truncated), (2, true));
    }

    #[tokio::test]
    async fn the_only_version_is_not_truncated() {
        let server = MockServer::start().await;
        answer(&server, "/rest/api/content/12345", None, version(1, "page")).await;
        let (versions, truncated) = pat(&server)
            .list_versions_of(Page, "12345", None, 1)
            .await
            .unwrap();
        assert_eq!((versions.len(), truncated), (1, false));
    }

    #[tokio::test]
    async fn content_without_a_version_has_no_history() {
        let server = MockServer::start().await;
        answer(
            &server,
            "/rest/api/content/12345",
            None,
            json!({"id": 12345, "type": "page", "title": "Title"}),
        )
        .await;
        let api = pat(&server);
        let (versions, truncated) = api.list_versions_of(Page, "12345", None, 0).await.unwrap();
        assert_eq!((versions.len(), truncated), (0, false));
        let metadata = api.get_metadata_of(Page, "12345").await.unwrap();
        assert_eq!(metadata.current_version, None);
    }

    #[tokio::test]
    async fn an_unreachable_listing_names_what_it_fetched() {
        let api = ConfluenceApi::new(
            AtlassianClient::with_auth(
                "http://127.0.0.1:1",
                &AtlassianAuth::Bearer {
                    token: "pat".into(),
                },
            )
            .unwrap(),
        );
        let error = api
            .list_spaces(&[], None, None, None, 10)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("Failed to fetch Confluence spaces"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn a_failed_listing_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&server)
            .await;
        let api = pat(&server);
        let error = api
            .list_spaces(&[], None, None, None, 10)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("Failed to parse the Confluence spaces response"),
            "{error:#}"
        );
        assert!(api.get_metadata_of(Page, "12345").await.is_err());
    }

    #[test]
    fn a_cursor_is_an_offset() {
        assert_eq!(cursor_offset(None).unwrap(), None);
        assert_eq!(cursor_offset(Some(" 25 ")).unwrap(), Some(25));
        let error = cursor_offset(Some("abc")).unwrap_err().to_string();
        assert!(error.contains("a cursor is the offset"), "{error}");
    }

    #[test]
    fn the_next_cursor_comes_from_the_next_link() {
        assert_eq!(next_cursor(None, 0, 3), None);
        assert_eq!(
            next_cursor(Some("/rest/api/space?limit=3&start=3"), 0, 3),
            Some("3".to_string())
        );
        assert_eq!(
            next_cursor(Some("/rest/api/space?next=true"), 10, 3),
            Some("13".to_string())
        );
        assert_eq!(
            next_cursor(Some("/rest/api/space"), 4, 2),
            Some("6".to_string())
        );
    }

    #[test]
    fn ids_are_read_as_numbers_or_text() {
        let label: V1Label =
            serde_json::from_value(serde_json::json!({"id": 7, "name": "a"})).unwrap();
        assert_eq!((label.id.as_str(), label.prefix.as_str()), ("7", ""));
        let label: V1Label =
            serde_json::from_value(serde_json::json!({"id": "8", "name": "b", "prefix": "my"}))
                .unwrap();
        assert_eq!(label.id, "8");
        assert!(
            serde_json::from_value::<V1Label>(serde_json::json!({"id": true, "name": "c"}))
                .is_err()
        );
    }

    #[test]
    fn a_user_is_named_by_user_name_then_key() {
        let user = |json| serde_json::from_value::<V1User>(json).unwrap().name();
        assert_eq!(
            user(serde_json::json!({"username": "alice", "userKey": "k1"})),
            Some("alice".to_string())
        );
        assert_eq!(
            user(serde_json::json!({"userKey": "k1"})),
            Some("k1".to_string())
        );
        assert_eq!(user(serde_json::json!({"type": "anonymous"})), None);
    }

    /// A task as the Server REST reference's schema describes it, with an `id`
    /// that is an object, as its 8.5 form says.
    #[tokio::test]
    async fn a_long_task_is_read_without_saying_whether_it_finished() {
        let server = MockServer::start().await;
        answer(
            &server,
            "/rest/api/longtask/task-1",
            None,
            json!({
                "id": {"id": "task-1"},
                "name": {"key": "com.example.task", "args": []},
                "elapsedTime": 1234,
                "percentageComplete": 100,
                "successful": false,
                "messages": [
                    {"key": "a.key", "args": [], "translation": "It broke"},
                    {"key": "b.key", "args": []}
                ]
            }),
        )
        .await;

        let task = pat(&server).get_long_task("task-1").await.unwrap();

        assert_eq!(task.finished, None);
        assert_eq!(task.failure(), None);
        assert_eq!(
            serde_json::to_value(&task).unwrap(),
            json!({
                "id": "task-1",
                "name": "com.example.task",
                "successful": false,
                "percentage_complete": 100,
                "elapsed_ms": 1234,
                "messages": ["It broke", "{\"args\":[],\"key\":\"b.key\"}"]
            })
        );
    }

    #[tokio::test]
    async fn a_long_task_without_its_required_fields_is_an_error() {
        let server = MockServer::start().await;
        answer(
            &server,
            "/rest/api/longtask/1",
            None,
            json!({"id": "1", "finished": true}),
        )
        .await;
        let error = pat(&server).get_long_task("1").await.unwrap_err();
        assert!(
            format!("{error:#}").contains("Failed to parse Confluence long-running task"),
            "{error:#}"
        );
    }

    /// A draft that the server does report is not sent to `--draft`, which is
    /// refused there, and is not deleted.
    #[tokio::test]
    async fn a_draft_is_neither_deleted_nor_discarded() {
        let server = MockServer::start().await;
        answer(
            &server,
            "/rest/api/content/1",
            None,
            json!({"id": "1", "type": "page", "status": "draft", "title": "D"}),
        )
        .await;
        let api = pat(&server);
        for purge in [false, true] {
            let error = api.delete_page("1", purge).await.unwrap_err().to_string();
            assert!(error.contains("discard it in Confluence itself"), "{error}");
            assert!(!error.contains("--draft"), "{error}");
        }
        let error = api.discard_draft("1").await.unwrap_err().to_string();
        assert!(error.contains("published page alone"), "{error}");
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
    }
}
