//! Page statuses, which Confluence's API calls content states: the coloured
//! label shown beside the title of a page or blog post.
//!
//! Confluence REST API v2 has no content-state API, so these use v1:
//! `GET`, `PUT` and `DELETE /wiki/rest/api/content/{id}/state`, and
//! `GET .../state/available`. Setting and removing a status each publish a new
//! version of the content without changing its body, so a change is checked
//! against the draft in the Confluence editor as other changes to published
//! content are (see [`crate::atlassian::editor_draft`]).
//!
//! The statuses a space suggests, and whether it allows custom ones, are space
//! settings, which jiraiya only sees through what a page is offered.
//!
//! Server and Data Center do not serve these, so under a personal access token
//! each is refused before anything is sent.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{
    may_be_another_content_type, ConfluenceApi, ContentTypeHint, Gap, OtherTarget, RemovalSubject,
};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_types::{ConfluenceContentType, PageStatus};
use crate::atlassian::editor_draft::{check_status_draft, OnEditorDraft};
use crate::atlassian::request_url::{path_segment, query_value};
use crate::atlassian::unconfirmed_create::Create;

/// A status that content has, or can be given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentState {
    /// Its ID, by which it can be set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    /// Its name, such as `In progress`.
    pub name: String,
    /// Its colour, as `#rrggbb`.
    #[serde(default)]
    pub color: String,
}

impl ContentState {
    /// The status as messages name it: `"In progress" (#2684ff)`.
    pub fn described(&self) -> String {
        if self.color.is_empty() {
            format!("{:?}", self.name)
        } else {
            format!("{:?} ({})", self.name, self.color)
        }
    }
}

/// Where an available status comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StateSource {
    /// One the space suggests.
    Space,
    /// A custom one of the authenticated user's.
    Custom,
}

impl StateSource {
    /// The name of the source in listings.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Space => "space",
            Self::Custom => "custom",
        }
    }
}

/// A status that can be set on a page or blog post.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AvailableState {
    /// The status.
    #[serde(flatten)]
    pub state: ContentState,
    /// Where it comes from.
    pub source: StateSource,
}

/// The status of a page or blog post, as [`ConfluenceApi::read_state`] reads
/// it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PageState {
    /// The ID of the page or blog post.
    pub id: String,
    /// Whether it is a page or a blog post.
    #[serde(rename = "type")]
    pub content_type: ConfluenceContentType,
    /// Its title.
    pub title: String,
    /// Whether it is `current`, a `draft` or `archived`.
    pub content_status: String,
    /// Its status; `None` (`null`) when it has none.
    pub status: Option<ContentState>,
    /// When the status was last changed, as Confluence says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_updated: Option<String>,
}

/// The status to set, as a caller names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateRequest {
    /// An existing status, by ID.
    Id(i64),
    /// A status by name, among those available on the content. With a colour,
    /// the one of that name and colour, which Confluence makes as a custom
    /// status of the user's when there is none and the space allows it.
    Named {
        /// The name.
        name: String,
        /// The colour, as `#rrggbb`.
        color: Option<String>,
    },
}

/// How a caller spells the parts of a [`StateRequest`], for its refusals.
#[derive(Debug, Clone, Copy)]
pub struct StateSpelling {
    /// The name.
    pub name: &'static str,
    /// The colour.
    pub color: &'static str,
    /// The ID.
    pub id: &'static str,
    /// The listing of what is available.
    pub list: &'static str,
}

/// [`StateSpelling`] in the CLI's spelling.
pub const STATE_CLI: StateSpelling = StateSpelling {
    name: "NAME",
    color: "`--color`",
    id: "`--state-id`",
    list: "`confluence status list`",
};

/// [`StateSpelling`] in MCP's spelling.
pub const STATE_MCP: StateSpelling = StateSpelling {
    name: "`name`",
    color: "`color`",
    id: "`state_id`",
    list: "`confluence_status_list`",
};

impl StateRequest {
    /// The request that `name`, `color` and `id` make: an ID alone, or a name
    /// with or without a colour.
    ///
    /// # Errors
    ///
    /// When they make neither, the name is blank or the colour is not
    /// `#rrggbb`.
    pub fn from_parts(
        name: Option<&str>,
        color: Option<&str>,
        id: Option<i64>,
        spelling: StateSpelling,
    ) -> Result<Self> {
        let StateSpelling {
            name: name_word,
            color: color_word,
            id: id_word,
            ..
        } = spelling;
        match (name, color, id) {
            (None, None, Some(id)) => Ok(Self::Id(id)),
            (Some(name), color, None) => {
                let name = name.trim();
                if name.is_empty() {
                    anyhow::bail!("The status name must not be blank. Nothing was changed.");
                }
                if let Some(color) = color {
                    if !is_hex_color(color) {
                        anyhow::bail!(
                            "Invalid status colour {color:?}: give it as `#rrggbb`, such as the \
                             colour of a status {} shows. Nothing was changed.",
                            spelling.list
                        );
                    }
                }
                Ok(Self::Named {
                    name: name.to_string(),
                    color: color.map(str::to_string),
                })
            }
            (None, Some(_), None) => anyhow::bail!(
                "Give {name_word} with {color_word}: a colour alone names no status. Nothing was \
                 changed."
            ),
            (None, None, None) => {
                anyhow::bail!("Give the status as {name_word} or {id_word}. Nothing was changed.")
            }
            _ => anyhow::bail!(
                "{id_word} names a status by itself: leave out {name_word} and {color_word}. \
                 Nothing was changed."
            ),
        }
    }
}

/// Whether `color` is written `#rrggbb`.
fn is_hex_color(color: &str) -> bool {
    color
        .strip_prefix('#')
        .is_some_and(|hex| hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit()))
}

/// The status a planned change sets: the body of the `PUT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateTarget {
    /// An existing status, with what is known of it.
    Existing {
        /// Its ID.
        id: i64,
        /// The status, when it is among those available.
        known: Option<ContentState>,
    },
    /// A status by name and colour, which Confluence matches or makes.
    Matched {
        /// The name.
        name: String,
        /// The colour.
        color: String,
    },
}

impl StateTarget {
    /// The status as messages name it.
    pub fn described(&self) -> String {
        match self {
            Self::Existing {
                known: Some(state), ..
            } => state.described(),
            Self::Existing { id, known: None } => format!("status ID {id}"),
            Self::Matched { name, color } => format!("{name:?} ({color})"),
        }
    }

    /// The JSON body that sets it.
    pub fn body(&self) -> Value {
        let mut body = Map::new();
        match self {
            Self::Existing { id, .. } => {
                body.insert("id".to_string(), (*id).into());
            }
            Self::Matched { name, color } => {
                body.insert("name".to_string(), name.as_str().into());
                body.insert("color".to_string(), color.as_str().into());
            }
        }
        Value::Object(body)
    }

    /// Whether content whose status is `current` already has it.
    ///
    /// A status is also the one content has when both are named and coloured
    /// alike: before one of a space's suggested statuses was first used,
    /// Confluence was seen to list it by another ID than content then reports.
    fn is_status(&self, current: &ContentState) -> bool {
        let alike = |name: &str, color: &str| {
            same_name(&current.name, name) && current.color.eq_ignore_ascii_case(color)
        };
        match self {
            Self::Existing { id, known } => {
                current.id == Some(*id)
                    || known
                        .as_ref()
                        .is_some_and(|state| alike(&state.name, &state.color))
            }
            Self::Matched { name, color } => alike(name, color),
        }
    }
}

/// Whether two listed statuses are the same one: of one ID, or, listed without
/// IDs, of one name and colour.
fn same_entry(a: &ContentState, b: &ContentState) -> bool {
    a.id == b.id
        && (a.id.is_some()
            || (same_name(&a.name, &b.name) && a.color.eq_ignore_ascii_case(&b.color)))
}

/// Whether two status names differ at most in case.
fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// A change of the status of a page or blog post, planned by
/// [`ConfluenceApi::plan_state_change`] and not sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateChange {
    /// Whether the content is a page or a blog post.
    pub content_type: ConfluenceContentType,
    /// Its ID.
    pub id: String,
    /// Its title.
    pub title: String,
    /// The status it has.
    pub current: Option<ContentState>,
    /// The status it is to have; `None` removes it.
    pub target: Option<StateTarget>,
    /// Whether it has that status already, so that nothing is to be sent.
    pub unchanged: bool,
    /// What the change may lose.
    pub warnings: Vec<String>,
}

impl StateChange {
    /// The method of the request the change sends.
    pub fn method(&self) -> &'static str {
        if self.target.is_some() {
            "PUT"
        } else {
            "DELETE"
        }
    }

    /// The content as messages name it: `page 123 (Title)`.
    fn subject(&self) -> String {
        format!("{} {} ({})", self.content_type.noun(), self.id, self.title)
    }

    /// The status the content has, as messages name it.
    fn current_described(&self) -> Option<String> {
        self.current.as_ref().map(ContentState::described)
    }

    /// What to say of a change that is `unchanged`.
    pub fn nothing_to_do(&self) -> String {
        let subject = format!(
            "{} {} ({})",
            self.content_type.capitalized(),
            self.id,
            self.title
        );
        match self.current_described() {
            Some(current) if self.target.is_some() => {
                format!("{subject} already has the status {current}; nothing was changed.")
            }
            _ => format!("{subject} has no status; nothing was removed."),
        }
    }

    /// What a dry run says the change would do.
    pub fn would(&self) -> String {
        match &self.target {
            Some(target) => {
                let from = self
                    .current_described()
                    .map(|current| format!(", replacing {current}"))
                    .unwrap_or_default();
                format!(
                    "Would set the status of {} to {}{from}.",
                    self.subject(),
                    target.described()
                )
            }
            None => format!(
                "Would remove the status {} from {}.",
                self.current_described().unwrap_or_default(),
                self.subject()
            ),
        }
    }

    /// The question asked before a removal.
    pub fn question(&self) -> String {
        format!(
            "Remove the status {} from {}?",
            self.current_described().unwrap_or_default(),
            self.subject()
        )
    }

    /// What was done, where `now` is the status Confluence answered with.
    pub fn done(&self, now: Option<&ContentState>) -> String {
        match &self.target {
            Some(target) => format!(
                "Set the status of {} to {}.",
                self.subject(),
                now.map_or_else(|| target.described(), ContentState::described)
            ),
            None => format!(
                "Removed the status {} from {}.",
                self.current_described().unwrap_or_default(),
                self.subject()
            ),
        }
    }
}

/// `GET`, `PUT` and `DELETE .../state` as answered.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StateResponse {
    #[serde(default)]
    content_state: Option<ContentState>,
    #[serde(default)]
    last_updated: Option<String>,
}

/// `GET .../state/available` as answered.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AvailableResponse {
    #[serde(default)]
    space_content_states: Vec<ContentState>,
    #[serde(default)]
    custom_content_states: Vec<ContentState>,
}

impl ConfluenceApi {
    /// The v1 URL of the status of content `id`, with `suffix` after
    /// `/state`.
    fn state_url(&self, id: &str, suffix: &str) -> Result<String> {
        Ok(format!("{}/state{suffix}", self.content_url(id)?))
    }

    /// The path of the request that `change` sends, under the site's address.
    pub fn state_change_path(&self, change: &StateChange) -> Result<String> {
        Ok(format!(
            "/wiki/rest/api/content/{}/state?status={}",
            path_segment("content ID", &change.id)?,
            PageStatus::Current.as_str()
        ))
    }

    /// The page or blog post `id`, given as `asked` content: its title and
    /// where it stands.
    ///
    /// An ID given as a page's may be a blog post's, as the status requests
    /// take either; one given as a blog post's must be a blog post's. An ID
    /// that is anything else fails, saying what it is with `hint`'s advice.
    pub async fn find_page_or_blog_post(
        &self,
        asked: ConfluenceContentType,
        id: &str,
        hint: ContentTypeHint,
    ) -> Result<(ConfluenceContentType, RemovalSubject)> {
        path_segment("content ID", id)?;
        let error = match self.removal_subject(asked, id).await {
            Ok(subject) => return Ok((asked, subject)),
            Err(error) if !may_be_another_content_type(&error) => return Err(error),
            Err(error) => error,
        };
        let why = if asked.is_page() {
            let blog_post = ConfluenceContentType::BlogPost;
            match self.removal_subject(blog_post, id).await {
                Ok(subject) => return Ok((blog_post, subject)),
                Err(other) if !may_be_another_content_type(&other) => return Err(other),
                Err(_) => self
                    .other_content_named(id, "page or blog post", hint)
                    .await
                    .map_or(OtherTarget::Unnamed, OtherTarget::Is),
            }
        } else {
            self.other_target(asked, id, hint).await
        };
        Err(match why {
            OtherTarget::Is(why) | OtherTarget::MayBe(why) => error.context(why),
            OtherTarget::Unnamed => error,
        })
    }

    /// Reads the status of page or blog post `id`, of its draft when it has
    /// never been published. Trashed content is refused.
    ///
    /// `GET /wiki/rest/api/content/{id}/state`.
    pub async fn read_state(
        &self,
        asked: ConfluenceContentType,
        id: &str,
        hint: ContentTypeHint,
    ) -> Result<PageState> {
        self.require_cloud("Reading the status of a Confluence page", Gap::CloudOnly)?;
        let (content_type, subject) = self.find_page_or_blog_post(asked, id, hint).await?;
        match PageStatus::parse(&subject.status) {
            Some(PageStatus::Current | PageStatus::Draft) => {}
            _ if subject.status == "archived" => {}
            _ => anyhow::bail!(
                "{} {id} is {}, so its status is not read: restore it first",
                content_type.capitalized(),
                subject.status
            ),
        }
        let response = self.get_state(id, &subject.status).await?;
        Ok(PageState {
            id: id.to_string(),
            content_type,
            title: subject.title,
            content_status: subject.status,
            status: response.content_state,
            last_updated: response.last_updated,
        })
    }

    /// `GET .../state` of content `id` whose content status is
    /// `content_status`.
    async fn get_state(&self, id: &str, content_status: &str) -> Result<StateResponse> {
        let url = format!(
            "{}?status={}",
            self.state_url(id, "")?,
            query_value(content_status)
        );
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch the status of the Confluence content")?;
        AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse the Confluence status response",
        )
        .await
    }

    /// The statuses that can be set on page or blog post `id`: those its
    /// space suggests, then the custom ones of the authenticated user, of
    /// which Confluence gives only the three published last. Reading them
    /// needs permission to edit the content.
    ///
    /// `GET /wiki/rest/api/content/{id}/state/available`.
    pub async fn list_available_states(
        &self,
        asked: ConfluenceContentType,
        id: &str,
        hint: ContentTypeHint,
    ) -> Result<Vec<AvailableState>> {
        self.require_cloud("Listing the statuses of a Confluence page", Gap::CloudOnly)?;
        let (content_type, subject) = self.find_page_or_blog_post(asked, id, hint).await?;
        refuse_unpublished(content_type, id, &subject.status, StateUse::List)?;
        self.available_states(id).await
    }

    /// `GET .../state/available` of content `id`.
    async fn available_states(&self, id: &str) -> Result<Vec<AvailableState>> {
        let url = self.state_url(id, "/available")?;
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch the statuses available on the Confluence content")?;
        let available: AvailableResponse = AtlassianClient::parse_json(
            AtlassianClient::ensure_success(response).await?,
            "Failed to parse the available Confluence statuses",
        )
        .await?;
        let space = available
            .space_content_states
            .into_iter()
            .map(|state| AvailableState {
                state,
                source: StateSource::Space,
            });
        let custom = available
            .custom_content_states
            .into_iter()
            .map(|state| AvailableState {
                state,
                source: StateSource::Custom,
            });
        Ok(space.chain(custom).collect())
    }

    /// Reads page or blog post `id` and plans giving it the status `request`
    /// names, or with `None` removing its status, without changing anything.
    ///
    /// Only published, current content is changed. A change that would send
    /// nothing (the content has the status already, or none to remove) is
    /// marked `unchanged`. Any other is checked against the draft in the
    /// Confluence editor as `on_draft` says.
    pub async fn plan_state_change(
        &self,
        asked: ConfluenceContentType,
        id: &str,
        request: Option<&StateRequest>,
        spelling: StateSpelling,
        hint: ContentTypeHint,
        on_draft: OnEditorDraft,
    ) -> Result<StateChange> {
        self.require_cloud("Changing the status of a Confluence page", Gap::CloudOnly)?;
        let (content_type, subject) = self.find_page_or_blog_post(asked, id, hint).await?;
        refuse_unpublished(content_type, id, &subject.status, StateUse::Change)?;
        let current = self
            .get_state(id, PageStatus::Current.as_str())
            .await?
            .content_state;
        let (target, unchanged) = match request {
            None => (None, current.is_none()),
            Some(StateRequest::Named { name, color: None })
                if current
                    .as_ref()
                    .is_some_and(|state| same_name(&state.name, name)) =>
            {
                let target = current.as_ref().map(|state| match state.id {
                    Some(id) => StateTarget::Existing {
                        id,
                        known: Some(state.clone()),
                    },
                    None => StateTarget::Matched {
                        name: state.name.clone(),
                        color: state.color.clone(),
                    },
                });
                (target, true)
            }
            Some(request) => {
                let target = self
                    .resolve_state(content_type, id, request, spelling)
                    .await?;
                let unchanged = current.as_ref().is_some_and(|now| target.is_status(now));
                (Some(target), unchanged)
            }
        };
        let warnings = if unchanged {
            Vec::new()
        } else {
            check_status_draft(self, content_type, id, subject.live_doc, on_draft).await?
        };
        Ok(StateChange {
            content_type,
            id: id.to_string(),
            title: subject.title,
            current,
            target,
            unchanged,
            warnings,
        })
    }

    /// What to send to set the status `request` names on content `id`.
    ///
    /// A name without a colour must be that of exactly one available status.
    async fn resolve_state(
        &self,
        content_type: ConfluenceContentType,
        id: &str,
        request: &StateRequest,
        spelling: StateSpelling,
    ) -> Result<StateTarget> {
        let available = self.available_states(id).await?;
        let (name, color) = match request {
            StateRequest::Id(state_id) => {
                return Ok(StateTarget::Existing {
                    id: *state_id,
                    known: available
                        .into_iter()
                        .map(|available| available.state)
                        .find(|state| state.id == Some(*state_id)),
                });
            }
            StateRequest::Named { name, color } => (name, color.as_deref()),
        };
        let mut matches: Vec<&ContentState> = Vec::new();
        for state in available.iter().map(|available| &available.state) {
            let colored = color.is_none_or(|color| state.color.eq_ignore_ascii_case(color));
            // The same status listed twice is one match.
            if same_name(&state.name, name)
                && colored
                && !matches.iter().any(|seen| same_entry(seen, state))
            {
                matches.push(state);
            }
        }
        match (matches.as_slice(), color) {
            ([state, ..], Some(color)) => Ok(existing_or_matched(state, color)),
            ([state], None) => Ok(existing_or_matched(state, &state.color)),
            ([], Some(color)) => Ok(StateTarget::Matched {
                name: name.clone(),
                color: color.to_string(),
            }),
            ([], None) => anyhow::bail!(
                "No status named {name:?} is available on {} {id}. Available: {}. {} shows them; \
                 to set a custom status of your own, give {} too, or one by {}. Nothing was \
                 changed.",
                content_type.noun(),
                named_states(available.iter().map(|available| &available.state)),
                spelling.list,
                spelling.color,
                spelling.id
            ),
            (several, None) => anyhow::bail!(
                "Several statuses named {name:?} are available on {} {id}: {}. Give {} or {} to \
                 say which. Nothing was changed.",
                content_type.noun(),
                named_states(several.iter().copied()),
                spelling.color,
                spelling.id
            ),
        }
    }

    /// Sends a planned change of status, and returns the status the content
    /// then has. An `unchanged` plan sends nothing.
    ///
    /// `PUT` or `DELETE /wiki/rest/api/content/{id}/state?status=current`.
    pub async fn send_state_change(&self, change: &StateChange) -> Result<Option<ContentState>> {
        if change.unchanged {
            return Ok(change.current.clone());
        }
        let noun = change.content_type.noun();
        let url = format!(
            "{}?status={}",
            self.state_url(&change.id, "")?,
            PageStatus::Current.as_str()
        );
        let unconfirmed = Create::new(
            format!("The status of {noun} {} may have been changed", change.id),
            format!(
                "it with `confluence status get {}` (MCP: `confluence_status_get`)",
                change.id
            ),
        );
        let sent = match &change.target {
            Some(target) => self.client.put_json(&url, &target.body()).await,
            None => self.client.delete(&url).await,
        };
        let response = sent.map_err(|error| {
            unconfirmed
                .send_failed(error.context("Failed to send the Confluence status change request"))
        })?;
        let status = response.status().as_u16();
        let response = AtlassianClient::ensure_success(response)
            .await
            .map_err(|error| unconfirmed.answered(status, error))?;
        let answer: StateResponse =
            AtlassianClient::parse_json(response, "Failed to parse the Confluence status response")
                .await
                .map_err(|error| unconfirmed.response_unread(error))?;
        Ok(answer.content_state)
    }
}

/// `state` as a target: by its ID, or when it has none by its name and
/// `color`.
fn existing_or_matched(state: &ContentState, color: &str) -> StateTarget {
    match state.id {
        Some(id) => StateTarget::Existing {
            id,
            known: Some(state.clone()),
        },
        None => StateTarget::Matched {
            name: state.name.clone(),
            color: color.to_string(),
        },
    }
}

/// `states` listed in a sentence, each with its ID.
fn named_states<'a>(states: impl Iterator<Item = &'a ContentState>) -> String {
    let mut listed: Vec<String> = Vec::new();
    for state in states {
        let id = state.id.map(|id| format!(" [ID {id}]")).unwrap_or_default();
        listed.push(format!("{}{id}", state.described()));
    }
    if listed.is_empty() {
        "none".to_string()
    } else {
        listed.join(", ")
    }
}

/// What a status request is for.
#[derive(Debug, Clone, Copy)]
enum StateUse {
    /// Listing the available statuses.
    List,
    /// Setting or removing a status.
    Change,
}

/// Fails unless content `id`, whose status is `status`, is published and
/// current, as `used` needs.
fn refuse_unpublished(
    content_type: ConfluenceContentType,
    id: &str,
    status: &str,
    used: StateUse,
) -> Result<()> {
    let why = match PageStatus::parse(status) {
        Some(PageStatus::Current) => return Ok(()),
        Some(PageStatus::Draft) => "a draft that has never been published",
        None if status == "archived" => "archived (it is restored in Confluence)",
        None => status,
    };
    let refused = match used {
        StateUse::List => "statuses are listed for published, current content only",
        StateUse::Change => {
            "only the status of published, current content is changed. Nothing was changed"
        }
    };
    anyhow::bail!("{} {id} is {why}: {refused}.", content_type.capitalized())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::confluence_api::{STATE_CLI, STATUS_CLI};
    use crate::atlassian::unconfirmed_create::is_unconfirmed;
    use crate::test_support::{
        in_progress_state, mount_available_states, mount_content_state, mount_editor_draft,
        mount_state_page, paragraph_body, pat_client, sent_requests,
    };

    const PAGE: ConfluenceContentType = ConfluenceContentType::Page;
    const BLOG: ConfluenceContentType = ConfluenceContentType::BlogPost;
    const REFUSE: OnEditorDraft = OnEditorDraft::Refuse(Some("pass --overwrite-editor-draft"));
    const STATE_PATH: &str = "/wiki/rest/api/content/123/state";

    fn api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "token").unwrap())
    }

    /// A site holding current page 123, whose status is `state`.
    async fn site(state: Value) -> MockServer {
        let server = MockServer::start().await;
        mount_state_page(&server, "pages", "123", "current").await;
        mount_content_state(&server, "123", state).await;
        mount_available_states(&server, "123").await;
        server
    }

    fn named(name: &str, color: Option<&str>) -> StateRequest {
        StateRequest::Named {
            name: name.to_string(),
            color: color.map(str::to_string),
        }
    }

    async fn plan(server: &MockServer, request: Option<StateRequest>) -> Result<StateChange> {
        api(server)
            .plan_state_change(PAGE, "123", request.as_ref(), STATE_CLI, STATUS_CLI, REFUSE)
            .await
    }

    #[test]
    fn a_request_is_a_name_with_or_without_a_colour_or_an_id() {
        let parts = |name, color, id| StateRequest::from_parts(name, color, id, STATE_CLI);
        assert_eq!(parts(None, None, Some(0)).unwrap(), StateRequest::Id(0));
        assert_eq!(
            parts(Some(" In progress "), None, None).unwrap(),
            named("In progress", None)
        );
        assert_eq!(
            parts(Some("X"), Some("#AbCdEf"), None).unwrap(),
            named("X", Some("#AbCdEf"))
        );
        for (name, color, id, why) in [
            (Some("  "), None, None, "must not be blank"),
            (Some("X"), Some("blue"), None, "as `#rrggbb`"),
            (Some("X"), Some("#12345"), None, "as `#rrggbb`"),
            (Some("X"), Some("#12345g"), None, "as `#rrggbb`"),
            (
                None,
                Some("#123456"),
                None,
                "a colour alone names no status",
            ),
            (None, None, None, "Give the status as NAME or `--state-id`"),
            (Some("X"), None, Some(1), "names a status by itself"),
            (None, Some("#123456"), Some(1), "names a status by itself"),
        ] {
            let error = parts(name, color, id).unwrap_err().to_string();
            assert!(error.contains(why), "{error}");
            assert!(error.ends_with("Nothing was changed."), "{error}");
        }
    }

    #[test]
    fn states_are_described_and_sources_named() {
        let state = |color: &str| ContentState {
            id: None,
            name: "Done".to_string(),
            color: color.to_string(),
        };
        assert_eq!(state("#123456").described(), "\"Done\" (#123456)");
        assert_eq!(state("").described(), "\"Done\"");
        assert_eq!(StateSource::Space.as_str(), "space");
        assert_eq!(StateSource::Custom.as_str(), "custom");
        assert_eq!(named_states(std::iter::empty()), "none");
        assert_eq!(named_states([state("")].iter()), "\"Done\"");
    }

    #[tokio::test]
    async fn reading_a_status_asks_for_the_content_s_own_state() {
        for content_status in ["current", "draft", "archived"] {
            let server = MockServer::start().await;
            mount_state_page(&server, "pages", "123", content_status).await;
            mount_content_state(&server, "123", in_progress_state()).await;
            let read = api(&server)
                .read_state(PAGE, "123", STATUS_CLI)
                .await
                .unwrap();
            assert_eq!(read.content_status, content_status);
            assert_eq!(read.title, "Plan");
            assert_eq!(read.status.unwrap().name, "In progress");
            assert_eq!(
                read.last_updated.as_deref(),
                Some("2026-01-02T03:04:05.000Z")
            );
            assert_eq!(
                sent_requests(&server).await[1],
                format!("GET {STATE_PATH}?status={content_status}")
            );
        }
    }

    #[tokio::test]
    async fn the_status_of_trashed_content_is_not_read() {
        let server = MockServer::start().await;
        mount_state_page(&server, "pages", "123", "trashed").await;
        let error = api(&server)
            .read_state(PAGE, "123", STATUS_CLI)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Page 123 is trashed, so its status is not read: restore it first"
        );
        assert_eq!(sent_requests(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn a_page_id_may_be_a_blog_post_s_but_not_the_other_way_round() {
        let server = MockServer::start().await;
        mount_state_page(&server, "blogposts", "123", "current").await;
        mount_content_state(&server, "123", Value::Null).await;
        let read = api(&server)
            .read_state(PAGE, "123", STATUS_CLI)
            .await
            .unwrap();
        assert_eq!(read.content_type, BLOG);
        assert_eq!(read.status, None);

        let server = MockServer::start().await;
        mount_state_page(&server, "pages", "123", "current").await;
        let error = api(&server)
            .read_state(BLOG, "123", STATUS_CLI)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").starts_with("123 is a page, not a blog post"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn an_id_that_is_neither_fails_with_the_page_s_error() {
        let server = MockServer::start().await;
        let error = api(&server)
            .read_state(PAGE, "123", STATUS_CLI)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("Page 123 not found"),
            "{error:#}"
        );
        let error = api(&server)
            .read_state(BLOG, "123", STATUS_CLI)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("Blog post 123 not found"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn a_failure_that_is_not_a_missing_id_is_returned_as_it_is() {
        for (page, blog) in [(403, 200), (404, 403)] {
            let server = MockServer::start().await;
            for (collection, status) in [("pages", page), ("blogposts", blog)] {
                Mock::given(method("GET"))
                    .and(path(format!("/wiki/api/v2/{collection}/123")))
                    .respond_with(ResponseTemplate::new(status))
                    .mount(&server)
                    .await;
            }
            let error = api(&server)
                .read_state(PAGE, "123", STATUS_CLI)
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains("403"), "{error:#}");
        }
    }

    #[tokio::test]
    async fn available_states_are_the_space_s_then_the_custom_ones() {
        let server = site(Value::Null).await;
        let states = api(&server)
            .list_available_states(PAGE, "123", STATUS_CLI)
            .await
            .unwrap();
        let listed: Vec<_> = states
            .iter()
            .map(|a| (a.state.id.unwrap(), a.source))
            .collect();
        assert_eq!(
            listed,
            [
                (11, StateSource::Space),
                (12, StateSource::Space),
                (21, StateSource::Custom),
                (22, StateSource::Custom),
            ]
        );
    }

    #[tokio::test]
    async fn only_published_current_content_is_listed_or_changed() {
        for (status, why) in [
            ("draft", "is a draft that has never been published"),
            ("archived", "is archived (it is restored in Confluence)"),
            ("trashed", "is trashed"),
        ] {
            let server = MockServer::start().await;
            mount_state_page(&server, "pages", "123", status).await;
            let error = api(&server)
                .list_available_states(PAGE, "123", STATUS_CLI)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(
                error,
                format!("Page 123 {why}: statuses are listed for published, current content only.")
            );
            let error = plan(&server, None).await.unwrap_err().to_string();
            assert_eq!(
                error,
                format!(
                    "Page 123 {why}: only the status of published, current content is changed. \
                     Nothing was changed."
                )
            );
        }
    }

    #[tokio::test]
    async fn a_name_is_resolved_to_the_id_of_the_available_status() {
        let server = site(Value::Null).await;
        let change = plan(&server, Some(named("in PROGRESS", None)))
            .await
            .unwrap();
        assert!(!change.unchanged);
        assert_eq!(change.method(), "PUT");
        assert_eq!(change.target.as_ref().unwrap().body(), json!({"id": 11}));
        assert_eq!(
            change.would(),
            "Would set the status of page 123 (Plan) to \"In progress\" (#2684ff)."
        );
        assert_eq!(
            api(&server).state_change_path(&change).unwrap(),
            "/wiki/rest/api/content/123/state?status=current"
        );
        assert_eq!(
            sent_requests(&server).await,
            [
                "GET /wiki/api/v2/pages/123".to_string(),
                format!("GET {STATE_PATH}?status=current"),
                format!("GET {STATE_PATH}/available"),
                "GET /wiki/api/v2/pages/123?body-format=atlas_doc_format".to_string(),
                "GET /wiki/api/v2/pages/123?get-draft=true&body-format=atlas_doc_format"
                    .to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn a_colour_chooses_between_names_or_names_a_new_status() {
        let server = site(Value::Null).await;
        let target = |color: &'static str| {
            let server = &server;
            async move {
                plan(server, Some(named("Verified", Some(color))))
                    .await
                    .unwrap()
                    .target
                    .unwrap()
            }
        };
        assert_eq!(target("#57D9A3").await.body(), json!({"id": 21}));
        let new = target("#000000").await;
        assert_eq!(new.body(), json!({"name": "Verified", "color": "#000000"}));
        assert_eq!(new.described(), "\"Verified\" (#000000)");
    }

    #[tokio::test]
    async fn an_unknown_or_ambiguous_name_is_refused_listing_what_there_is() {
        let server = site(Value::Null).await;
        let error = plan(&server, Some(named("Nope", None)))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with(
                "No status named \"Nope\" is available on page 123. Available: \"In progress\" \
                 (#2684ff) [ID 11], "
            ),
            "{error}"
        );
        assert!(error.contains("give `--color` too"), "{error}");
        let error = plan(&server, Some(named("Verified", None)))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "Several statuses named \"Verified\" are available on page 123: \"Verified\" \
             (#1d7afc) [ID 12], \"Verified\" (#57d9a3) [ID 21]. Give `--color` or `--state-id` to \
             say which. Nothing was changed."
        );
    }

    #[tokio::test]
    async fn an_id_is_sent_whether_or_not_it_is_among_the_available_ones() {
        let server = site(Value::Null).await;
        let known = plan(&server, Some(StateRequest::Id(22))).await.unwrap();
        assert_eq!(known.target.unwrap().described(), "\"Parked\" (#ffc400)");
        let unknown = plan(&server, Some(StateRequest::Id(99))).await.unwrap();
        let target = unknown.target.unwrap();
        assert_eq!(target.described(), "status ID 99");
        assert_eq!(target.body(), json!({"id": 99}));
    }

    #[tokio::test]
    async fn a_status_without_an_id_is_set_by_name_and_colour() {
        let server = MockServer::start().await;
        mount_state_page(&server, "pages", "123", "current").await;
        mount_content_state(&server, "123", Value::Null).await;
        Mock::given(method("GET"))
            .and(path(format!("{STATE_PATH}/available")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "spaceContentStates": [{"name": "Odd", "color": "#111111"}]
            })))
            .mount(&server)
            .await;
        let change = plan(&server, Some(named("odd", None))).await.unwrap();
        assert_eq!(
            change.target.unwrap().body(),
            json!({"name": "Odd", "color": "#111111"})
        );
    }

    #[tokio::test]
    async fn statuses_listed_without_ids_are_told_apart_by_colour() {
        let server = MockServer::start().await;
        mount_state_page(&server, "pages", "123", "current").await;
        mount_content_state(&server, "123", Value::Null).await;
        Mock::given(method("GET"))
            .and(path(format!("{STATE_PATH}/available")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "spaceContentStates": [
                    {"name": "Odd", "color": "#111111"},
                    {"name": "Odd", "color": "#222222"}
                ],
                // The first one again.
                "customContentStates": [{"name": "odd", "color": "#111111"}]
            })))
            .mount(&server)
            .await;
        let error = plan(&server, Some(named("Odd", None)))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with(
                "Several statuses named \"Odd\" are available on page 123: \"Odd\" (#111111), \
                 \"Odd\" (#222222). "
            ),
            "{error}"
        );
        let chosen = plan(&server, Some(named("Odd", Some("#222222"))))
            .await
            .unwrap();
        assert_eq!(
            chosen.target.unwrap().body(),
            json!({"name": "Odd", "color": "#222222"})
        );
    }

    #[tokio::test]
    async fn content_that_has_the_status_is_left_alone() {
        // By name (nothing else is read), by ID, by another ID of a status
        // alike, and by name and colour.
        for request in [
            named("in progress", None),
            StateRequest::Id(11),
            named("In progress", Some("#2684FF")),
        ] {
            let server = site(in_progress_state()).await;
            let change = plan(&server, Some(request)).await.unwrap();
            assert!(change.unchanged, "{change:?}");
            assert_eq!(
                change.nothing_to_do(),
                "Page 123 (Plan) already has the status \"In progress\" (#2684ff); nothing was \
                 changed."
            );
            let now = api(&server).send_state_change(&change).await.unwrap();
            assert_eq!(now.unwrap().id, Some(11));
            let sent = sent_requests(&server).await;
            assert!(sent.iter().all(|r| r.starts_with("GET ")), "{sent:?}");
            assert!(!sent.iter().any(|r| r.contains("get-draft")), "{sent:?}");
        }
        let other_id = json!({"id": 900, "name": "In progress", "color": "#2684ff"});
        let server = site(other_id).await;
        assert!(
            plan(&server, Some(StateRequest::Id(11)))
                .await
                .unwrap()
                .unchanged
        );
        assert!(
            !plan(&server, Some(StateRequest::Id(12)))
                .await
                .unwrap()
                .unchanged
        );
    }

    #[tokio::test]
    async fn a_current_status_without_an_id_is_recognised_by_name() {
        let server = site(json!({"name": "Odd", "color": "#111111"})).await;
        let change = plan(&server, Some(named("odd", None))).await.unwrap();
        assert!(change.unchanged);
        assert_eq!(
            change.target.unwrap().body(),
            json!({"name": "Odd", "color": "#111111"})
        );
    }

    #[tokio::test]
    async fn removing_no_status_changes_nothing() {
        let server = site(Value::Null).await;
        let change = plan(&server, None).await.unwrap();
        assert!(change.unchanged);
        assert_eq!(
            change.nothing_to_do(),
            "Page 123 (Plan) has no status; nothing was removed."
        );
    }

    #[tokio::test]
    async fn setting_sends_a_put_and_removing_a_delete() {
        let server = site(Value::Null).await;
        Mock::given(method("PUT"))
            .and(path(STATE_PATH))
            .and(query_param("status", "current"))
            .and(body_json(json!({"id": 12})))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"contentState": {"id": 512, "name": "Verified", "color": "#1d7afc"}}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        let change = plan(&server, Some(StateRequest::Id(12))).await.unwrap();
        let now = api(&server).send_state_change(&change).await.unwrap();
        assert_eq!(
            change.done(now.as_ref()),
            "Set the status of page 123 (Plan) to \"Verified\" (#1d7afc)."
        );
        assert_eq!(
            change.done(None),
            "Set the status of page 123 (Plan) to \"Verified\" (#1d7afc)."
        );

        let server = site(in_progress_state()).await;
        Mock::given(method("DELETE"))
            .and(path(STATE_PATH))
            .and(query_param("status", "current"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let change = plan(&server, None).await.unwrap();
        assert_eq!(change.method(), "DELETE");
        assert_eq!(
            change.would(),
            "Would remove the status \"In progress\" (#2684ff) from page 123 (Plan)."
        );
        assert_eq!(
            change.question(),
            "Remove the status \"In progress\" (#2684ff) from page 123 (Plan)?"
        );
        assert_eq!(api(&server).send_state_change(&change).await.unwrap(), None);
        assert_eq!(
            change.done(None),
            "Removed the status \"In progress\" (#2684ff) from page 123 (Plan)."
        );
    }

    #[tokio::test]
    async fn replacing_a_status_says_which() {
        let server = site(in_progress_state()).await;
        let change = plan(&server, Some(StateRequest::Id(12))).await.unwrap();
        assert_eq!(
            change.would(),
            "Would set the status of page 123 (Plan) to \"Verified\" (#1d7afc), replacing \"In \
             progress\" (#2684ff)."
        );
    }

    #[tokio::test]
    async fn a_failed_change_says_when_it_may_have_happened() {
        for (status, body, unconfirmed) in
            [(502, "", true), (403, "", false), (200, "not json", true)]
        {
            let server = site(in_progress_state()).await;
            Mock::given(method("DELETE"))
                .and(path(STATE_PATH))
                .respond_with(ResponseTemplate::new(status).set_body_string(body))
                .mount(&server)
                .await;
            let change = plan(&server, None).await.unwrap();
            let error = api(&server).send_state_change(&change).await.unwrap_err();
            assert_eq!(is_unconfirmed(&error), unconfirmed, "{status}: {error:#}");
            if unconfirmed {
                assert!(
                    format!("{error:#}").contains("The status of page 123 may have been changed"),
                    "{error:#}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_change_that_cannot_be_sent_says_so() {
        let server = site(in_progress_state()).await;
        for request in [None, Some(StateRequest::Id(12))] {
            let change = plan(&server, request).await.unwrap();
            // Nothing listens there, so nothing can have been changed.
            let nowhere = ConfluenceApi::new(
                AtlassianClient::new("http://127.0.0.1:1", "u@t.com", "token").unwrap(),
            );
            let error = nowhere.send_state_change(&change).await.unwrap_err();
            assert!(
                format!("{error:#}").contains("Failed to send the Confluence status change"),
                "{error:#}"
            );
        }
    }

    #[tokio::test]
    async fn a_new_status_by_name_and_colour_replaces_the_one_there_is() {
        let server = site(in_progress_state()).await;
        let change = plan(&server, Some(named("Brand new", Some("#000000"))))
            .await
            .unwrap();
        assert!(!change.unchanged);
        assert_eq!(
            change.would(),
            "Would set the status of page 123 (Plan) to \"Brand new\" (#000000), replacing \"In \
             progress\" (#2684ff)."
        );
    }

    #[tokio::test]
    async fn a_differing_draft_of_a_live_doc_says_to_wait() {
        let server = MockServer::start().await;
        let read = |text: &str, status: &str| {
            ResponseTemplate::new(200).set_body_json(json!({
                "id": "123", "title": "Plan", "status": status, "subtype": "live",
                "spaceId": "1", "version": {"number": 4},
                "body": {"atlas_doc_format": {"value": paragraph_body(text).to_string()}}
            }))
        };
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/123"))
            .and(query_param("get-draft", "true"))
            .respond_with(read("Typed.", "draft"))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/123"))
            .respond_with(read("Published.", "current"))
            .mount(&server)
            .await;
        mount_content_state(&server, "123", in_progress_state()).await;
        let error = plan(&server, None).await.unwrap_err().to_string();
        assert!(
            error.contains("Wait, then change the status if you still want to"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_differing_editor_draft_refuses_the_change_unless_allowed() {
        let server = MockServer::start().await;
        mount_editor_draft(&server, "pages", "123", "Plan", &paragraph_body("Pending.")).await;
        mount_state_page(&server, "pages", "123", "current").await;
        mount_content_state(&server, "123", in_progress_state()).await;
        let error = plan(&server, None).await.unwrap_err().to_string();
        assert_eq!(
            error,
            "Refusing to change the status of page 123: its draft in the Confluence editor \
             differs from the published page in its body, so it may hold unpublished changes, \
             which the status change can discard. Nothing was changed: publish or discard them \
             in the Confluence editor first. To change it anyway, pass --overwrite-editor-draft"
        );
        let change = api(&server)
            .plan_state_change(
                PAGE,
                "123",
                None,
                STATE_CLI,
                STATUS_CLI,
                OnEditorDraft::Overwrite,
            )
            .await
            .unwrap();
        assert_eq!(change.warnings.len(), 1, "{:?}", change.warnings);
        assert!(
            change.warnings[0].contains("the status change can discard"),
            "{:?}",
            change.warnings
        );
    }

    #[tokio::test]
    async fn a_change_to_a_live_doc_warns() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "123", "title": "Live", "status": "current", "subtype": "live",
                "spaceId": "1", "version": {"number": 1},
                "body": {"atlas_doc_format": {"value": paragraph_body("Same.").to_string()}}
            })))
            .with_priority(2)
            .mount(&server)
            .await;
        mount_editor_draft(&server, "pages", "123", "Live", &paragraph_body("Same.")).await;
        mount_content_state(&server, "123", in_progress_state()).await;
        let change = plan(&server, None).await.unwrap();
        assert_eq!(change.warnings.len(), 1, "{:?}", change.warnings);
        assert!(
            change.warnings[0].starts_with("page 123 is a live doc"),
            "{:?}",
            change.warnings
        );
    }

    #[tokio::test]
    async fn every_status_request_is_refused_under_a_pat() {
        let server = MockServer::start().await;
        let api = ConfluenceApi::new(pat_client(&server.uri()));
        assert!(api.read_state(PAGE, "123", STATUS_CLI).await.is_err());
        assert!(api
            .list_available_states(PAGE, "123", STATUS_CLI)
            .await
            .is_err());
        assert!(api
            .plan_state_change(PAGE, "123", None, STATE_CLI, STATUS_CLI, REFUSE)
            .await
            .is_err());
        assert!(sent_requests(&server).await.is_empty());
    }
}
