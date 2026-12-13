//! Creating and deleting agile boards, and reading a board's quick filters,
//! versions and projects (rust-works/jiraiya#471).
//!
//! Jira has no validate-only form of `POST /rest/agile/1.0/board`, so the dry
//! run of a create reads instead, and each refusal it reports repeats one
//! that Jira Cloud was seen to make:
//!
//! - a name is required, and is at most 255 UTF-16 code units;
//! - the filter exists and the caller may see it;
//! - the project exists, its key written in the case Jira has it.
//!
//! Jira allows two boards of the same name, so a create is not safe to
//! repeat: the dry run warns of a board that already has the name, and a lost
//! response says the board may exist.
//!
//! The delete's target is read by
//! [`AtlassianClient::board_delete_target`](crate::atlassian::delete_target).

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::atlassian::client::{listing_count, AtlassianClient, PlannedRequest, PAGE_SIZE};
use crate::atlassian::error::AtlassianError;
use crate::atlassian::jira_types::{listing_note, string_or_number, JiraProject, JiraProjectList};
use crate::atlassian::request_url::path_segment;
use crate::atlassian::unconfirmed_create::Create;

/// The longest board name Jira takes, in UTF-16 code units.
const MAX_BOARD_NAME_UNITS: usize = 255;

/// The kind of board to create.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, schemars::JsonSchema, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum BoardType {
    /// A board that works in sprints.
    Scrum,
    /// A board without sprints.
    Kanban,
}

impl BoardType {
    /// The name Jira gives the type.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Scrum => "scrum",
            Self::Kanban => "kanban",
        }
    }
}

/// Where a new board is located.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoardLocation {
    /// In the project of this key or numeric ID.
    Project(String),
    /// Among the current user's own boards.
    User,
}

/// A board to create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewBoard {
    /// The board's name.
    pub name: String,
    /// Scrum or kanban.
    pub board_type: BoardType,
    /// ID of the saved filter whose issues the board shows.
    pub filter_id: String,
    /// Where the board goes; without one it has no location.
    pub location: Option<BoardLocation>,
}

impl NewBoard {
    /// The filter's ID and the body of the `POST`.
    ///
    /// # Errors
    ///
    /// When the name, the filter ID or the project is empty or blank, or the
    /// filter ID is not a number. Nothing is read for it.
    fn request_body(&self) -> Result<(u64, Value)> {
        if self.name.trim().is_empty() {
            bail!("The board name is blank. Nothing was sent");
        }
        let filter_id = self.filter_id.trim();
        let Some(filter_id) = filter_id
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| filter_id.parse::<u64>().ok())
            .flatten()
        else {
            bail!(
                "The filter ID must be a number, such as 10040; got {:?}. Nothing was sent",
                self.filter_id
            );
        };
        let mut body = json!({
            "name": self.name,
            "type": self.board_type.as_str(),
            "filterId": filter_id,
        });
        match &self.location {
            Some(BoardLocation::Project(project)) => {
                if project.trim().is_empty() {
                    bail!("The board's project is blank. Nothing was sent");
                }
                body["location"] = json!({"type": "project", "projectKeyOrId": project});
            }
            Some(BoardLocation::User) => body["location"] = json!({"type": "user"}),
            None => {}
        }
        Ok((filter_id, body))
    }
}

/// A board as `POST /rest/agile/1.0/board` and
/// `GET /rest/agile/1.0/board/{boardId}` answer it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgileBoardSummary {
    /// Board ID.
    pub id: u64,
    /// Board name.
    pub name: String,
    /// `scrum`, `kanban`, or `simple` for a team-managed project's board.
    #[serde(rename(deserialize = "type"))]
    pub board_type: String,
}

/// The request a board create would send, and what was found about it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BoardCreatePlan {
    /// The `POST` that would create the board.
    pub request: PlannedRequest,
    /// What would not stop the create.
    pub warnings: Vec<String>,
    /// What Jira may still refuse the board for, each a phrase that says why
    /// it was not checked.
    pub not_checked: Vec<String>,
}

/// One quick filter of a board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgileQuickFilter {
    /// Quick filter ID.
    pub id: u64,
    /// Name.
    pub name: String,
    /// The JQL it narrows the board by.
    #[serde(default)]
    pub jql: String,
    /// Description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Its place among the board's quick filters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<u32>,
}

/// A board's quick filters, in their order on the board.
#[derive(Debug, Clone, Serialize)]
pub struct AgileQuickFilterList {
    /// Quick filters returned.
    pub quick_filters: Vec<AgileQuickFilter>,
    /// How many there are: the count Jira reports, or the number returned
    /// when Jira reports none.
    pub total: u32,
    /// Whether the limit cut the list short.
    pub has_more: bool,
}

impl AgileQuickFilterList {
    /// The line a table ends with when it does not show every quick filter.
    #[must_use]
    pub fn truncation_note(&self) -> Option<String> {
        listing_note(
            self.quick_filters.len(),
            self.total,
            self.has_more,
            "quick filters",
        )
    }
}

/// One version of a board's projects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgileBoardVersion {
    /// Version ID.
    #[serde(deserialize_with = "required_id")]
    pub id: String,
    /// Version name.
    pub name: String,
    /// ID of the project the version belongs to.
    #[serde(
        default,
        rename(deserialize = "projectId"),
        deserialize_with = "string_or_number"
    )]
    pub project_id: Option<String>,
    /// Description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Whether the version is released.
    #[serde(default)]
    pub released: bool,
    /// Whether the version is archived.
    #[serde(default)]
    pub archived: bool,
    /// Release date, as Jira sends it.
    #[serde(
        default,
        rename(deserialize = "releaseDate"),
        skip_serializing_if = "Option::is_none"
    )]
    pub release_date: Option<String>,
    /// Start date, as Jira sends it.
    #[serde(
        default,
        rename(deserialize = "startDate"),
        skip_serializing_if = "Option::is_none"
    )]
    pub start_date: Option<String>,
}

/// The versions of a board's projects, in Jira's order.
#[derive(Debug, Clone, Serialize)]
pub struct AgileBoardVersionList {
    /// Versions returned.
    pub versions: Vec<AgileBoardVersion>,
    /// How many there are: the count Jira reports, or the number returned
    /// when Jira reports none, as it does for this listing.
    pub total: u32,
    /// Whether the limit cut the list short.
    pub has_more: bool,
}

impl AgileBoardVersionList {
    /// The line a table ends with when it does not show every version.
    #[must_use]
    pub fn truncation_note(&self) -> Option<String> {
        listing_note(self.versions.len(), self.total, self.has_more, "versions")
    }
}

/// An ID Jira sends as a number or a string.
fn required_id<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    string_or_number(deserializer)?.ok_or_else(|| serde::de::Error::custom("the ID is null"))
}

/// A project as a board lists it.
#[derive(Deserialize)]
struct BoardProjectEntry {
    #[serde(deserialize_with = "required_id")]
    id: String,
    key: String,
    name: String,
    #[serde(rename = "projectTypeKey", default)]
    project_type: Option<String>,
}

/// What identifies a project.
#[derive(Deserialize)]
struct ProjectIdentity {
    #[serde(deserialize_with = "required_id")]
    id: String,
    key: String,
}

/// One page of a board's listing.
#[derive(Deserialize)]
struct BoardPage<T> {
    values: Vec<T>,
    #[serde(default)]
    total: Option<u32>,
    #[serde(rename = "isLast", default)]
    is_last: bool,
}

/// True when `err` is Jira's answer with HTTP `status`.
fn is_status(err: &anyhow::Error, status: u16) -> bool {
    matches!(
        err.downcast_ref::<AtlassianError>(),
        Some(AtlassianError::ApiRequestFailed { status: s, .. }) if *s == status
    )
}

impl AtlassianClient {
    /// `{instance}/rest/agile/1.0/board/{board_id}`, which reads and deletes
    /// the board.
    pub(crate) fn board_url(&self, board_id: u64) -> String {
        format!("{}/rest/agile/1.0/board/{board_id}", self.instance_url())
    }

    /// Reads a board's ID, name and type.
    ///
    /// `GET /rest/agile/1.0/board/{boardId}`.
    pub async fn get_board(&self, board_id: u64) -> Result<AgileBoardSummary> {
        let response = self.get_json(&self.board_url(board_id)).await?;
        Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse board response",
        )
        .await
    }

    /// Creates a board (`POST /rest/agile/1.0/board`).
    ///
    /// Jira allows two boards of one name, so a failure that does not show
    /// whether the board was made says it may have been.
    ///
    /// # Errors
    ///
    /// Before any request when a value is blank or the filter ID is not a
    /// number; otherwise when the request fails.
    pub async fn create_board(&self, new: &NewBoard) -> Result<AgileBoardSummary> {
        let (_, body) = new.request_body()?;
        let name = &new.name;
        // One shell word, and not taken for a flag when it starts with `-`.
        let word = format!("'{}'", name.replace('\'', "'\\''"));
        let flag = if name.starts_with('-') { "=" } else { " " };
        let create = Create::new(
            format!("A board named {name:?} may have been created"),
            format!(
                "with `jira board list --name{flag}{word} --limit 0` (MCP: `jira_board_list` \
                 with `name` set to it and `limit: 0`): Jira allows two boards of one name, so \
                 creating again would make a second"
            ),
        );
        let url = format!("{}/rest/agile/1.0/board", self.instance_url());
        let response = self.post_create(&url, &body, &create).await?;
        Self::parse_created(
            Self::ensure_created(response, &create).await?,
            "Failed to parse board create response",
            &create,
        )
        .await
    }

    /// The request that would create `new`, after reading what Jira would
    /// check. Writes nothing.
    ///
    /// # Errors
    ///
    /// As [`Self::create_board`] fails before it posts, when Jira would
    /// refuse the board, or when it does not accept the credentials.
    pub(crate) async fn plan_board_create(&self, new: &NewBoard) -> Result<BoardCreatePlan> {
        let (filter_id, body) = new.request_body()?;
        let mut refusals = Vec::new();
        let mut warnings = Vec::new();
        let mut not_checked = Vec::new();

        let units = new.name.encode_utf16().count();
        if units > MAX_BOARD_NAME_UNITS {
            refusals.push(format!(
                "the name is {units} characters long; the most Jira takes is \
                 {MAX_BOARD_NAME_UNITS}"
            ));
        }

        let wanted = filter_id.to_string();
        match self.get_filter(&wanted).await {
            Ok(filter) if filter.id == wanted => {}
            Ok(filter) => refusals.push(format!(
                "Jira answered a lookup of filter {wanted} with filter {}",
                filter.id
            )),
            Err(err) if is_status(&err, 400) || is_status(&err, 404) => {
                refusals.push(format!("there is no filter {wanted} (or none you may see)"));
            }
            Err(err) if is_status(&err, 401) => return Err(err),
            Err(err) => not_checked.push(format!("the filter ({err:#})")),
        }

        if let Some(BoardLocation::Project(project)) = &new.location {
            match self.project_identity(project).await {
                Ok(found) if found.key == *project || found.id == *project => {}
                Ok(found) => refusals.push(format!(
                    "no project has the key {project:?}; a key's case counts, and Jira has {:?}",
                    found.key
                )),
                Err(err) if is_status(&err, 404) => refusals.push(format!(
                    "there is no project {project:?} (or none you may see); a key's case \
                     counts"
                )),
                Err(err) if is_status(&err, 401) => return Err(err),
                Err(err) => not_checked.push(format!("the project ({err:#})")),
            }
        }

        // Jira's `name` keeps the names that contain the text.
        match self.search_boards(None, None, Some(&new.name), 0).await {
            Ok(found) => {
                let ids: Vec<String> = found
                    .boards
                    .iter()
                    .filter(|board| board.name == new.name)
                    .map(|board| board.id.to_string())
                    .collect();
                if !ids.is_empty() {
                    warnings.push(format!(
                        "a board already has this name (id: {}); Jira allows it, and would make \
                         another",
                        ids.join(", ")
                    ));
                }
            }
            Err(err) if is_status(&err, 401) => return Err(err),
            Err(err) => not_checked.push(format!("whether a board has this name ({err:#})")),
        }

        match refusals.as_slice() {
            [] => {}
            [why] => bail!("Jira would refuse to create board {:?}: {why}.", new.name),
            several => bail!(
                "Jira would refuse to create board {:?}:\n- {}",
                new.name,
                several.join("\n- ")
            ),
        }
        Ok(BoardCreatePlan {
            request: PlannedRequest {
                method: "POST",
                url: format!("{}/rest/agile/1.0/board", self.instance_url()),
                body: Some(body),
            },
            warnings,
            not_checked,
        })
    }

    /// Reads the ID and key of the project `project` names.
    async fn project_identity(&self, project: &str) -> Result<ProjectIdentity> {
        let segment = path_segment("project", project)?;
        let url = self.jira_api_url(&format!("project/{segment}"));
        let response = self.get_json(&url).await?;
        Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse project response",
        )
        .await
    }

    /// Deletes a board (`DELETE /rest/agile/1.0/board/{boardId}`), which
    /// cannot be undone. Jira keeps its filter, its issues and the sprints
    /// created on it.
    pub async fn delete_board(&self, board_id: u64) -> Result<()> {
        let delete = Create::new(
            format!("Board {board_id} may have been deleted"),
            format!(
                "with `jira board config --board-id {board_id}` (MCP: `jira_board_config` with \
                 `board_id: {board_id}`), which reports a deleted board as one that does not \
                 exist"
            ),
        );
        let response = self
            .delete(&self.board_url(board_id))
            .await
            .map_err(|error| delete.send_failed(error))?;
        Self::ensure_created(response, &delete).await?;
        Ok(())
    }

    /// Lists a board's quick filters, with auto-pagination. `limit` 0 means
    /// no limit.
    ///
    /// `GET /rest/agile/1.0/board/{boardId}/quickfilter`.
    pub async fn get_board_quick_filters(
        &self,
        board_id: u64,
        limit: u32,
    ) -> Result<AgileQuickFilterList> {
        let (quick_filters, total, has_more) = self
            .board_listing(board_id, "quickfilter", "", limit)
            .await?;
        Ok(AgileQuickFilterList {
            quick_filters,
            total,
            has_more,
        })
    }

    /// Lists the versions of a board's projects, with auto-pagination.
    /// `released` keeps only the released (`Some(true)`) or unreleased
    /// (`Some(false)`) ones. `limit` 0 means no limit.
    ///
    /// `GET /rest/agile/1.0/board/{boardId}/version`.
    pub async fn get_board_versions(
        &self,
        board_id: u64,
        released: Option<bool>,
        limit: u32,
    ) -> Result<AgileBoardVersionList> {
        let query = released.map_or_else(String::new, |released| format!("&released={released}"));
        let (versions, total, has_more) = self
            .board_listing(board_id, "version", &query, limit)
            .await?;
        Ok(AgileBoardVersionList {
            versions,
            total,
            has_more,
        })
    }

    /// Lists the projects of a board: those its filter refers to, and those
    /// with an issue on it. `limit` 0 means no limit. Their lead is not
    /// listed.
    ///
    /// `GET /rest/agile/1.0/board/{boardId}/project`.
    pub async fn get_board_projects(&self, board_id: u64, limit: u32) -> Result<JiraProjectList> {
        let (entries, total, has_more): (Vec<BoardProjectEntry>, _, _) =
            self.board_listing(board_id, "project", "", limit).await?;
        let projects = entries
            .into_iter()
            .map(|entry| JiraProject {
                id: entry.id,
                key: entry.key,
                name: entry.name,
                project_type: entry.project_type,
                lead: None,
            })
            .collect();
        Ok(JiraProjectList {
            projects,
            total,
            has_more,
        })
    }

    /// Reads the pages of `board/{board_id}/{resource}` up to `limit` items
    /// (0 for all), with `query` added to each, and returns the items, how
    /// many there are and whether the limit cut them short.
    async fn board_listing<T: serde::de::DeserializeOwned>(
        &self,
        board_id: u64,
        resource: &str,
        query: &str,
        limit: u32,
    ) -> Result<(Vec<T>, u32, bool)> {
        let effective_limit = if limit == 0 { u32::MAX } else { limit };
        let mut all: Vec<T> = Vec::new();
        let mut start_at: u32 = 0;
        let mut reported = None;
        let mut reached_limit = false;
        loop {
            let held = u32::try_from(all.len()).unwrap_or(u32::MAX);
            let remaining = effective_limit.saturating_sub(held);
            if remaining == 0 {
                reached_limit = true;
                break;
            }
            let url = format!(
                "{}/{resource}?maxResults={}&startAt={start_at}{query}",
                self.board_url(board_id),
                remaining.min(PAGE_SIZE)
            );
            let response = self.get_json(&url).await?;
            let page: BoardPage<T> = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse board listing response",
            )
            .await?;
            let count = u32::try_from(page.values.len()).unwrap_or(u32::MAX);
            reported = page.total.or(reported);
            all.extend(page.values);
            if page.is_last || count == 0 {
                break;
            }
            start_at = start_at.saturating_add(count);
        }
        let (total, has_more) = listing_count(all.len(), reached_limit, reported);
        Ok((all, total, has_more))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_json, method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
    }

    fn new_board() -> NewBoard {
        NewBoard {
            name: "Team".to_string(),
            board_type: BoardType::Scrum,
            filter_id: "10040".to_string(),
            location: Some(BoardLocation::Project("PROJ".to_string())),
        }
    }

    async fn get(server: &MockServer, at: &str, status: u16, body: Value) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(server)
            .await;
    }

    fn filter_body(id: &str) -> Value {
        json!({"id": id, "name": "f", "jql": "project = PROJ"})
    }

    fn boards_body(boards: Value) -> Value {
        json!({"values": boards, "isLast": true})
    }

    #[tokio::test]
    async fn create_posts_the_name_type_filter_and_location() {
        for (location, expected) in [
            (
                Some(BoardLocation::Project("PROJ".to_string())),
                Some(json!({"type": "project", "projectKeyOrId": "PROJ"})),
            ),
            (Some(BoardLocation::User), Some(json!({"type": "user"}))),
            (None, None),
        ] {
            let server = MockServer::start().await;
            let mut body = json!({"name": "Team", "type": "scrum", "filterId": 10040});
            if let Some(expected) = expected {
                body["location"] = expected;
            }
            Mock::given(method("POST"))
                .and(path("/rest/agile/1.0/board"))
                .and(body_json(body))
                .respond_with(
                    ResponseTemplate::new(201)
                        .set_body_json(json!({"id": 84, "name": "Team", "type": "scrum"})),
                )
                .expect(1)
                .mount(&server)
                .await;
            let new = NewBoard {
                location,
                ..new_board()
            };
            let board = client(&server).create_board(&new).await.unwrap();
            assert_eq!(board.id, 84);
            assert_eq!(board.board_type, "scrum");
        }
    }

    #[tokio::test]
    async fn create_and_its_plan_refuse_blank_values_without_a_request() {
        let server = MockServer::start().await;
        let client = client(&server);
        let blank_name = NewBoard {
            name: " ".to_string(),
            ..new_board()
        };
        let mut cases = vec![(blank_name, "name is blank")];
        for filter_id in ["", "  ", "abc", "+5", "-1"] {
            let new = NewBoard {
                filter_id: filter_id.to_string(),
                ..new_board()
            };
            cases.push((new, "filter ID must be a number"));
        }
        for project in ["", "  "] {
            let new = NewBoard {
                location: Some(BoardLocation::Project(project.to_string())),
                ..new_board()
            };
            cases.push((new, "project is blank"));
        }
        for (new, why) in cases {
            let create = client.create_board(&new).await.unwrap_err().to_string();
            assert!(create.contains(why), "{create}");
            let plan = client
                .plan_board_create(&new)
                .await
                .unwrap_err()
                .to_string();
            assert!(plan.contains(why), "{plan}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn create_says_the_board_may_exist_after_a_gateway_error_and_is_sent_once() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/board"))
            .respond_with(ResponseTemplate::new(502))
            .expect(1)
            .mount(&server)
            .await;
        let err = client(&server)
            .create_board(&new_board())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("A board named \"Team\" may have been created"),
            "{err}"
        );
        assert!(err.contains("two boards of one name"), "{err}");
    }

    /// Mocks a `verb` of `at` that is received, and whose connection is then
    /// dropped with no response. It must be sent once.
    async fn drop_connection(server: &MockServer, verb: &str, at: &str) {
        Mock::given(method(verb))
            .and(path(at))
            .respond_with_err(|_: &wiremock::Request| {
                std::io::Error::from(std::io::ErrorKind::ConnectionReset)
            })
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn create_with_a_dropped_connection_says_how_to_look_for_the_board() {
        for (name, flag) in [("Team's board", r" 'Team'\''s board'"), ("-x", "='-x'")] {
            let server = MockServer::start().await;
            drop_connection(&server, "POST", "/rest/agile/1.0/board").await;
            let new = NewBoard {
                name: name.to_string(),
                ..new_board()
            };
            let err = client(&server)
                .create_board(&new)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("no response came back"), "{err}");
            let command = format!("jira board list --name{flag} --limit 0");
            assert!(err.contains(&format!("`{command}`")), "{err}");
            let mut argv = vec!["jiraiya".to_string()];
            argv.extend(shlex::split(&command).unwrap());
            <crate::cli::Cli as clap::Parser>::try_parse_from(&argv).unwrap();
        }
    }

    #[tokio::test]
    async fn create_with_an_unreadable_success_says_the_board_may_exist() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/board"))
            .respond_with(ResponseTemplate::new(201).set_body_string("not json"))
            .expect(1)
            .mount(&server)
            .await;
        let err = client(&server)
            .create_board(&new_board())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("A board named \"Team\" may have been created"),
            "{err}"
        );
        assert!(err.contains("could not be read"), "{err}");
    }

    #[tokio::test]
    async fn delete_with_a_dropped_connection_says_the_board_may_be_gone() {
        let server = MockServer::start().await;
        drop_connection(&server, "DELETE", "/rest/agile/1.0/board/7").await;
        let err = client(&server)
            .delete_board(7)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("Board 7 may have been deleted: the request was sent"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn plan_counts_the_name_in_utf16_code_units() {
        let server = MockServer::start().await;
        get(
            &server,
            "/rest/api/3/filter/10040",
            200,
            filter_body("10040"),
        )
        .await;
        get(
            &server,
            "/rest/agile/1.0/board",
            200,
            boards_body(json!([])),
        )
        .await;
        let client = client(&server);
        let named = |name: String| NewBoard {
            name,
            location: None,
            ..new_board()
        };
        // 255 units in 128 characters, then 256 units in 128 characters.
        let fits = format!("x{}", "\u{1F600}".repeat(127));
        client.plan_board_create(&named(fits)).await.unwrap();
        let too_long = "\u{1F600}".repeat(128);
        let err = client
            .plan_board_create(&named(too_long))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("256 characters long"), "{err}");
    }

    #[tokio::test]
    async fn create_reports_a_refusal_as_it_is() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/board"))
            .respond_with(ResponseTemplate::new(400).set_body_string("No project"))
            .mount(&server)
            .await;
        let err = client(&server)
            .create_board(&new_board())
            .await
            .unwrap_err();
        assert!(is_status(&err, 400), "{err:#}");
        assert!(!err.to_string().contains("may have been"), "{err}");
    }

    #[tokio::test]
    async fn plan_reads_and_posts_nothing_and_warns_of_a_taken_name() {
        let server = MockServer::start().await;
        get(
            &server,
            "/rest/api/3/filter/10040",
            200,
            filter_body("10040"),
        )
        .await;
        get(
            &server,
            "/rest/api/3/project/PROJ",
            200,
            json!({"id": "10000", "key": "PROJ"}),
        )
        .await;
        get(
            &server,
            "/rest/agile/1.0/board",
            200,
            boards_body(json!([
                {"id": 3, "name": "Team", "type": "scrum"},
                {"id": 4, "name": "Team two", "type": "scrum"},
            ])),
        )
        .await;
        let plan = client(&server)
            .plan_board_create(&new_board())
            .await
            .unwrap();
        assert_eq!(plan.request.method, "POST");
        assert_eq!(plan.request.body.unwrap()["filterId"], 10040);
        assert!(plan.not_checked.is_empty(), "{:?}", plan.not_checked);
        assert_eq!(plan.warnings.len(), 1);
        assert!(plan.warnings[0].contains("(id: 3)"), "{:?}", plan.warnings);
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
    }

    #[tokio::test]
    async fn plan_reports_every_refusal() {
        let server = MockServer::start().await;
        get(&server, "/rest/api/3/filter/10040", 404, json!({})).await;
        get(&server, "/rest/api/3/project/PROJ", 404, json!({})).await;
        get(
            &server,
            "/rest/agile/1.0/board",
            200,
            boards_body(json!([])),
        )
        .await;
        let new = NewBoard {
            name: "x".repeat(256),
            ..new_board()
        };
        let err = client(&server)
            .plan_board_create(&new)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("256 characters long"), "{err}");
        assert!(err.contains("no filter 10040"), "{err}");
        assert!(err.contains("no project \"PROJ\""), "{err}");
    }

    #[tokio::test]
    async fn plan_refuses_lookups_that_answer_with_something_else() {
        let server = MockServer::start().await;
        get(&server, "/rest/api/3/filter/10040", 200, filter_body("999")).await;
        get(
            &server,
            "/rest/api/3/project/proj",
            200,
            json!({"id": "10000", "key": "PROJ"}),
        )
        .await;
        get(
            &server,
            "/rest/agile/1.0/board",
            200,
            boards_body(json!([])),
        )
        .await;
        let new = NewBoard {
            location: Some(BoardLocation::Project("proj".to_string())),
            ..new_board()
        };
        let err = client(&server)
            .plan_board_create(&new)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("with filter 999"), "{err}");
        assert!(err.contains("Jira has \"PROJ\""), "{err}");
    }

    #[tokio::test]
    async fn plan_takes_a_project_id_and_says_what_it_could_not_check() {
        let server = MockServer::start().await;
        get(&server, "/rest/api/3/filter/10040", 500, json!({})).await;
        get(
            &server,
            "/rest/api/3/project/10000",
            200,
            json!({"id": "10000", "key": "PROJ"}),
        )
        .await;
        get(&server, "/rest/agile/1.0/board", 500, json!({})).await;
        let new = NewBoard {
            location: Some(BoardLocation::Project("10000".to_string())),
            ..new_board()
        };
        let plan = client(&server).plan_board_create(&new).await.unwrap();
        assert_eq!(plan.not_checked.len(), 2, "{:?}", plan.not_checked);
    }

    #[tokio::test]
    async fn plan_fails_on_refused_credentials() {
        let server = MockServer::start().await;
        get(&server, "/rest/api/3/filter/10040", 401, json!({})).await;
        assert!(client(&server)
            .plan_board_create(&new_board())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn delete_sends_one_delete() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/agile/1.0/board/7"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        client(&server).delete_board(7).await.unwrap();
    }

    #[tokio::test]
    async fn delete_says_it_may_have_happened_only_when_the_answer_does_not_show() {
        for (status, unconfirmed) in [(500, true), (502, true), (403, false), (404, false)] {
            let server = MockServer::start().await;
            Mock::given(method("DELETE"))
                .and(path("/rest/agile/1.0/board/7"))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
            let err = client(&server).delete_board(7).await.unwrap_err();
            assert_eq!(
                err.to_string().starts_with("Board 7 may have been deleted"),
                unconfirmed,
                "{status}: {err:#}"
            );
        }
    }

    #[tokio::test]
    async fn quick_filters_are_paged_and_limited() {
        let server = MockServer::start().await;
        let page = |id: u64, is_last: bool| {
            json!({"values": [{"id": id, "name": "Mine", "jql": "a = b", "position": 0}],
                   "total": 3, "isLast": is_last})
        };
        for (start, id) in [("0", 1), ("1", 2), ("2", 3)] {
            Mock::given(method("GET"))
                .and(path("/rest/agile/1.0/board/7/quickfilter"))
                .and(query_param("startAt", start))
                .respond_with(ResponseTemplate::new(200).set_body_json(page(id, id == 3)))
                .mount(&server)
                .await;
        }
        let client = client(&server);
        let all = client.get_board_quick_filters(7, 0).await.unwrap();
        assert_eq!(all.quick_filters.len(), 3);
        assert!(!all.has_more);
        let two = client.get_board_quick_filters(7, 2).await.unwrap();
        assert_eq!(two.quick_filters.len(), 2);
        assert_eq!((two.total, two.has_more), (3, true));
    }

    #[tokio::test]
    async fn versions_send_the_released_filter_only_when_given() {
        let server = MockServer::start().await;
        let body = json!({"values": [{"id": 10004, "projectId": 10000, "name": "1.0",
                          "released": true, "releaseDate": "2026-01-01T00:00:00.000Z"}],
                          "isLast": true});
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board/7/version"))
            .and(query_param("released", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body.clone()))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board/7/version"))
            .and(query_param_is_missing("released"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;
        let client = client(&server);
        let released = client.get_board_versions(7, Some(true), 50).await.unwrap();
        let version = &released.versions[0];
        assert_eq!(version.id, "10004");
        assert_eq!(version.project_id.as_deref(), Some("10000"));
        assert_eq!(
            version.release_date.as_deref(),
            Some("2026-01-01T00:00:00.000Z")
        );
        assert_eq!((released.total, released.has_more), (1, false));
        client.get_board_versions(7, None, 50).await.unwrap();
    }

    #[tokio::test]
    async fn projects_are_listed_and_a_missing_board_fails() {
        let server = MockServer::start().await;
        get(
            &server,
            "/rest/agile/1.0/board/7/project",
            200,
            json!({"values": [{"id": "10000", "key": "PROJ", "name": "P",
                   "projectTypeKey": "software"}], "total": 1, "isLast": true}),
        )
        .await;
        get(&server, "/rest/agile/1.0/board/8/project", 404, json!({})).await;
        let client = client(&server);
        let list = client.get_board_projects(7, 0).await.unwrap();
        assert_eq!(list.projects[0].key, "PROJ");
        assert_eq!(list.projects[0].project_type.as_deref(), Some("software"));
        let err = client.get_board_projects(8, 0).await.unwrap_err();
        assert!(is_status(&err, 404), "{err:#}");
    }
}
