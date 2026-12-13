//! Sprint lifecycle: picking a board's current, previous or next sprint,
//! closing a sprint and moving its open issues on, and swapping two sprints.
//!
//! Closing is several requests that cannot be undone, so it is planned first
//! ([`AtlassianClient::plan_sprint_close`], which only reads) and then carried
//! out ([`AtlassianClient::close_sprint`]). The sprint is closed *before* its
//! open issues are moved. In that order Jira's sprint report lists them as not
//! completed; an issue moved out of a sprint that is still active is reported
//! as removed from it. Jira puts the open issues of a closed sprint in the
//! backlog, so a move that fails leaves them there, and adding them to a
//! sprint again is safe.
//!
//! An issue is open when its status is not in the board's done column, which
//! is the last column with statuses mapped to it: Jira's own rule, whatever
//! the status's category. A sub-task goes with its parent and cannot be moved
//! by itself (Jira answers success and does nothing).

use std::collections::HashSet;

use anyhow::{anyhow, bail, Context, Result};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atlassian::auth::{selected_target, AuthMode};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::error::{profile_flag, AtlassianError};
use crate::atlassian::interrupt::{self, Cancelled, NOTHING_SUBMITTED};
use crate::atlassian::jira_types::{AgileIssueResult, AgileSprint};
use crate::atlassian::unconfirmed_create::{is_unconfirmed, Create, UnreadBody};
use crate::utils::env::SystemEnv;

/// How many issues are asked for in each page of a sprint's issues.
const PAGE_SIZE: u32 = 100;

/// Which of a board's sprints to pick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SprintPosition {
    /// The board's active sprint.
    Current,
    /// The closed sprint that was closed last.
    Previous,
    /// The first future sprint in the board's backlog order.
    Next,
}

impl SprintPosition {
    /// The sprint state the position is picked from.
    const fn state(self) -> &'static str {
        match self {
            Self::Current => "active",
            Self::Previous => "closed",
            Self::Next => "future",
        }
    }
}

/// Where the open issues of a closing sprint are to go.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SprintDestination {
    /// The board's next sprint ([`SprintPosition::Next`]).
    #[default]
    Next,
    /// The backlog.
    Backlog,
    /// The sprint with this ID.
    Sprint(u64),
}

impl std::str::FromStr for SprintDestination {
    type Err = String;

    /// `next`, `backlog` or a sprint ID. A sprint's URL is resolved to its ID
    /// before this, as every sprint ID argument is.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim() {
            "next" => Ok(Self::Next),
            "backlog" => Ok(Self::Backlog),
            other => other.parse().map(Self::Sprint).map_err(|_| {
                format!("{other:?} is not `next`, `backlog`, a sprint ID or a sprint's URL")
            }),
        }
    }
}

/// Where a planned close moves the open issues.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum SprintCloseTarget {
    /// A sprint.
    Sprint {
        /// The sprint's ID.
        sprint_id: u64,
        /// The sprint's name.
        name: String,
    },
    /// The backlog, where closing leaves them.
    Backlog {
        /// Always `true`.
        backlog: bool,
    },
}

/// What closing a sprint will do, as read before anything is changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SprintClosePlan {
    /// The sprint to close.
    pub sprint_id: u64,
    /// Its name.
    pub name: String,
    /// The board whose done column says which issues are open.
    pub board_id: u64,
    /// Where the open issues go. Absent when there are none to move and no
    /// sprint or backlog was named.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub move_to: Option<SprintCloseTarget>,
    /// The issues, not counting sub-tasks, that are not in the done column:
    /// the ones to move.
    pub open_issues: Vec<String>,
    /// The issues, not counting sub-tasks, in the done column.
    pub completed_issues: Vec<String>,
    /// The sub-tasks of the open issues, which go where their parents go.
    pub subtasks_moving_with_parent: Vec<String>,
    /// Open sub-tasks whose parent is not being moved: they stay with the
    /// closed sprint.
    pub subtasks_staying: Vec<String>,
}

impl SprintClosePlan {
    /// The sprint the open issues are to be added to, when there is one and
    /// there are issues to add.
    fn sprint_to_move_to(&self) -> Option<u64> {
        match &self.move_to {
            Some(SprintCloseTarget::Sprint { sprint_id, .. }) if !self.open_issues.is_empty() => {
                Some(*sprint_id)
            }
            _ => None,
        }
    }
}

/// What closing a sprint did.
#[derive(Debug, Clone, Serialize)]
pub struct SprintCloseResult {
    /// The open issues Jira did not add to the sprint, which are in the
    /// backlog. First, so that a long reply cut short still says so.
    pub not_moved: Vec<AgileIssueResult>,
    /// How to add the issues in `not_moved` to the sprint, once what Jira
    /// refused is put right.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub move_them_with: Option<String>,
    /// What was planned, all of which was closed.
    #[serde(flatten)]
    pub plan: SprintClosePlan,
    /// The open issues that were added to the sprint.
    pub moved: Vec<String>,
}

/// Two sprints whose places were exchanged, as read before the swap.
#[derive(Debug, Clone, Serialize)]
pub struct SprintSwap {
    /// The first sprint named.
    pub sprint: AgileSprint,
    /// The sprint it was swapped with.
    pub with: AgileSprint,
}

/// What the commands and tool calls a message suggests need, to reach the
/// site and use the credentials the failed one did.
struct Rerun {
    /// Added to each command, such as ` --profile work`.
    flags: String,
    /// Added to each tool call's arguments.
    args: String,
}

impl Rerun {
    fn current() -> Self {
        let (profile, instance) = selected_target(&SystemEnv);
        let mut flags = String::new();
        let mut args = Vec::new();
        if let Some(instance) = instance {
            let plain = instance
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ":/.-_".contains(c));
            if plain {
                flags.push_str(&format!(" --instance {instance}"));
            } else {
                flags.push_str(&format!(" --instance '{instance}'"));
            }
            args.push("`instance`");
        }
        if let Some(profile) = profile {
            flags.push_str(&format!(" {}", profile_flag(&profile)));
            args.push("`profile`");
        }
        let args = if args.is_empty() {
            String::new()
        } else {
            format!(", with the same {}", args.join(" and "))
        };
        Self { flags, args }
    }

    /// The command and tool call that add `keys` to sprint `target`.
    fn add(&self, target: u64, keys: &[&str]) -> String {
        let Self { flags, args } = self;
        format!(
            "`jira sprint add --sprint-id {target} --issues {}{flags}` (MCP: `jira_sprint_add` \
             with `sprint_id: {target}` and `issue_keys`{args})",
            keys.join(",")
        )
    }
}

/// `error`, from adding the open issues of closed sprint `sprint_id` to
/// sprint `target`: it says that they may have been moved when the answer
/// does not show what became of the request, and otherwise that they were not
/// all moved.
fn move_failed(sprint_id: u64, target: u64, keys: &[&str], error: anyhow::Error) -> anyhow::Error {
    let rerun = Rerun::current();
    let add = rerun.add(target, keys);
    let Rerun { flags, args } = &rerun;
    let unconfirmed = Create::new(
        format!(
            "Sprint {sprint_id} is closed, and some or all of its open issues may have been \
             moved to sprint {target}"
        ),
        format!(
            "which of them sprint {target} holds, with `jira sprint issues --sprint-id \
             {target} --limit 0{flags}` (MCP: `jira_sprint_issues` with `sprint_id: {target}` \
             and `limit: 0`{args}). The others are in the backlog: move them with {add}"
        ),
    );
    let error = match error.downcast_ref::<AtlassianError>() {
        Some(AtlassianError::ApiRequestFailed { status, .. }) => {
            let status = *status;
            unconfirmed.answered(status, error)
        }
        // A success whose body does not parse. A body that never arrived is
        // left to `send_failed`, which goes by its status.
        _ if error.downcast_ref::<UnreadBody>().is_none()
            && error
                .downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_decode) =>
        {
            unconfirmed.response_unread(error)
        }
        _ => unconfirmed.send_failed(error),
    };
    if is_unconfirmed(&error) {
        return error;
    }
    error.context(format!(
        "Sprint {sprint_id} is closed, but its open issues were not all moved to sprint \
         {target}; those not moved are in the backlog. Move them with {add}"
    ))
}

/// The sprint at `position` among `listed`, the sprints of board `board_id`
/// that are in the position's state. See [`AtlassianClient::select_sprint`].
fn pick_sprint(
    board_id: u64,
    position: SprintPosition,
    listed: Vec<AgileSprint>,
) -> Result<AgileSprint> {
    let state = position.state();
    let (own, others): (Vec<_>, Vec<_>) = listed
        .into_iter()
        .partition(|s| s.origin_board_id.is_none_or(|origin| origin == board_id));
    if position == SprintPosition::Current && own.len() > 1 {
        let names: Vec<String> = own.iter().map(named).collect();
        bail!(
            "Board {board_id} has {} active sprints: {}. Name one by its sprint ID",
            own.len(),
            names.join(", ")
        );
    }
    let picked = match position {
        SprintPosition::Current | SprintPosition::Next => own.into_iter().next(),
        SprintPosition::Previous => own.into_iter().max_by_key(closed_at),
    };
    picked.ok_or_else(|| {
        if others.is_empty() {
            anyhow!("Board {board_id} has no {state} sprint")
        } else {
            let names: Vec<String> = others.iter().map(named).collect();
            anyhow!(
                "Board {board_id} has no {state} sprint of its own. It also shows {} of \
                 other boards: name one by its sprint ID if you mean it",
                names.join(", ")
            )
        }
    })
}

/// One issue of a sprint, as far as a close needs it.
struct Member {
    key: String,
    status_id: String,
    subtask: bool,
    parent: Option<String>,
}

impl Member {
    fn from_issue(issue: &Value) -> Result<Self> {
        let key = issue["key"]
            .as_str()
            .ok_or_else(|| anyhow!("Jira listed a sprint issue without a key"))?
            .to_string();
        let fields = &issue["fields"];
        let status_id = fields["status"]["id"]
            .as_str()
            .ok_or_else(|| anyhow!("Jira listed {key} without a status"))?
            .to_string();
        Ok(Self {
            status_id,
            subtask: fields["issuetype"]["subtask"].as_bool().unwrap_or(false),
            parent: fields["parent"]["key"].as_str().map(str::to_string),
            key,
        })
    }
}

/// `sprint 7 (Name)`.
fn named(sprint: &AgileSprint) -> String {
    format!("sprint {} ({})", sprint.id, sprint.name)
}

/// When a closed sprint was closed, or failing that when it was to end.
fn closed_at(sprint: &AgileSprint) -> Option<Timestamp> {
    [&sprint.complete_date, &sprint.end_date]
        .into_iter()
        .flatten()
        .find_map(|date| date.parse().ok())
}

impl AtlassianClient {
    /// The current, previous or next sprint of board `board_id`.
    ///
    /// Only sprints created on the board are picked: a board also lists the
    /// sprints of other boards that hold its issues. `Current` fails when the
    /// board has no active sprint, or has several (parallel sprints), so that
    /// none is chosen for the caller. `Next` is the first future sprint in the
    /// order Jira lists them, which is the backlog's.
    pub async fn select_sprint(
        &self,
        board_id: u64,
        position: SprintPosition,
    ) -> Result<AgileSprint> {
        let listed = self
            .get_sprints(board_id, Some(position.state()), 0)
            .await?;
        pick_sprint(board_id, position, listed.sprints)
    }

    /// Reads what closing sprint `sprint_id` will do, changing nothing.
    ///
    /// `board_id` is the board whose done column and next sprint are used, by
    /// default the one the sprint was created on. Fails when the sprint is not
    /// active, when there are open issues and `destination` names no sprint
    /// that can take them, and when the done column cannot be told.
    pub async fn plan_sprint_close(
        &self,
        sprint_id: u64,
        board_id: Option<u64>,
        destination: SprintDestination,
    ) -> Result<SprintClosePlan> {
        let sprint = self.get_sprint(sprint_id).await?;
        if sprint.state != "active" {
            let mut refusal = format!(
                "Only an active sprint can be closed, and {} is {}. Nothing was sent",
                named(&sprint),
                sprint.state
            );
            if sprint.state == "closed" {
                // What a close that did not finish left behind.
                let Rerun { flags, args } = Rerun::current();
                refusal.push_str(&format!(
                    ". To find unfinished issues it left in the backlog, run `jira search \
                     --jql 'sprint = {sprint_id} AND statusCategory != Done AND sprint not in \
                     (openSprints(), futureSprints())' --limit 0{flags}` (MCP: `jira_search` \
                     with `jql`{args}), and add them to a sprint with `jira sprint add` (MCP: \
                     `jira_sprint_add`)"
                ));
            }
            bail!(refusal);
        }
        let board_id = match board_id {
            Some(board_id) => {
                if sprint.origin_board_id != Some(board_id) {
                    // A board without sprints refuses the listing.
                    let shown = self
                        .get_sprints(board_id, Some("active"), 0)
                        .await
                        .with_context(|| {
                            format!(
                                "Could not tell whether board {board_id} shows {}. Nothing was \
                                 sent",
                                named(&sprint)
                            )
                        })?;
                    if !shown.sprints.iter().any(|s| s.id == sprint_id) {
                        bail!(
                            "Board {board_id} does not show {}. Nothing was sent",
                            named(&sprint)
                        );
                    }
                }
                board_id
            }
            None => sprint.origin_board_id.ok_or_else(|| {
                anyhow!(
                    "Jira does not say which board {} belongs to: name the board. Nothing was sent",
                    named(&sprint)
                )
            })?,
        };

        let config = self.get_board_configuration(board_id).await?;
        let done: HashSet<&str> = config
            .columns
            .iter()
            .rev()
            .find(|column| !column.statuses.is_empty())
            .map(|column| column.statuses.iter().map(|s| s.id.as_str()).collect())
            .unwrap_or_default();
        if done.is_empty() {
            bail!(
                "Board {board_id} has no column with statuses, so which issues are done cannot \
                 be told. Nothing was sent"
            );
        }

        let members = self.sprint_members(sprint_id).await?;
        let (subtasks, issues): (Vec<_>, Vec<_>) = members.into_iter().partition(|m| m.subtask);
        let (completed, open): (Vec<_>, Vec<_>) = issues
            .into_iter()
            .partition(|m| done.contains(m.status_id.as_str()));
        let open_issues: Vec<String> = open.into_iter().map(|m| m.key).collect();
        let moving: HashSet<&str> = open_issues.iter().map(String::as_str).collect();
        let mut subtasks_moving_with_parent = Vec::new();
        let mut subtasks_staying = Vec::new();
        for subtask in subtasks {
            if subtask
                .parent
                .as_deref()
                .is_some_and(|parent| moving.contains(parent))
            {
                subtasks_moving_with_parent.push(subtask.key);
            } else if !done.contains(subtask.status_id.as_str()) {
                subtasks_staying.push(subtask.key);
            }
        }

        let move_to = match destination {
            SprintDestination::Backlog => Some(SprintCloseTarget::Backlog { backlog: true }),
            SprintDestination::Sprint(target_id) => {
                if target_id == sprint_id {
                    bail!("The open issues cannot be moved to the sprint being closed. Nothing was sent");
                }
                let target = self.get_sprint(target_id).await.with_context(|| {
                    format!(
                        "Could not read sprint {target_id}, where the open issues were to go. \
                         Nothing was sent"
                    )
                })?;
                if target.state == "closed" {
                    bail!(
                        "Issues cannot be moved to {}, which is closed. Nothing was sent",
                        named(&target)
                    );
                }
                Some(SprintCloseTarget::Sprint {
                    sprint_id: target.id,
                    name: target.name,
                })
            }
            SprintDestination::Next if open_issues.is_empty() => None,
            SprintDestination::Next => {
                let count = open_issues.len();
                // A failure to read is not a board without a next sprint:
                // saying so would lead to closing with the issues elsewhere.
                let listed = self
                    .get_sprints(board_id, Some(SprintPosition::Next.state()), 0)
                    .await
                    .with_context(|| {
                        format!(
                            "The future sprints of board {board_id} could not be read, so where \
                             the {count} open issue(s) would go cannot be told. Nothing was sent"
                        )
                    })?;
                let next = pick_sprint(board_id, SprintPosition::Next, listed.sprints)
                    .with_context(|| {
                        format!(
                            "There is no next sprint for the {count} open issue(s): create one, \
                             or name `backlog` or a sprint ID as where they go. Nothing was sent"
                        )
                    })?;
                Some(SprintCloseTarget::Sprint {
                    sprint_id: next.id,
                    name: next.name,
                })
            }
        };

        Ok(SprintClosePlan {
            sprint_id,
            name: sprint.name,
            board_id,
            move_to,
            open_issues,
            completed_issues: completed.into_iter().map(|m| m.key).collect(),
            subtasks_moving_with_parent,
            subtasks_staying,
        })
    }

    /// Carries out `plan`: closes the sprint, then adds its open issues to the
    /// sprint the plan names, at most 50 per request.
    ///
    /// A cancel that arrives before the close stops it. One that arrives after
    /// does not: the issues are moved all the same, rather than left half
    /// moved. A failure after the close says that the sprint is closed and how
    /// to move the issues.
    pub async fn close_sprint(&self, plan: &SprintClosePlan) -> Result<SprintCloseResult> {
        let sprint_id = plan.sprint_id;
        let target = plan.sprint_to_move_to();
        let issues: Vec<&str> = plan.open_issues.iter().map(String::as_str).collect();
        let rerun = Rerun::current();
        let add = target.map(|target| rerun.add(target, &issues));
        let Rerun { flags, args } = &rerun;

        let mut outcome = format!("Sprint {sprint_id} may have been closed");
        let mut check = format!(
            "with `jira sprint read --sprint-id {sprint_id}{flags}` (MCP: `jira_sprint_read` \
             with `sprint_id: {sprint_id}`{args})"
        );
        if let Some(add) = &add {
            outcome.push_str(", and none of its open issues were moved");
            check.push_str(&format!(
                ". If it is closed, its open issues are in the backlog: move them with {add}"
            ));
        }
        let unconfirmed = Create::new(outcome, check);

        if interrupt::requested() {
            return Err(Cancelled(NOTHING_SUBMITTED.to_string()).into());
        }
        let url = format!("{}/rest/agile/1.0/sprint/{sprint_id}", self.instance_url());
        let body = serde_json::json!({"state": "closed"});
        let response = self.post_create(&url, &body, &unconfirmed).await?;
        Self::ensure_created(response, &unconfirmed).await?;

        let mut moved = Vec::new();
        let mut not_moved = Vec::new();
        let mut move_them_with = None;
        if let Some(target) = target {
            let results = interrupt::run_to_end(self.add_issues_to_sprint(target, &issues))
                .await
                .map_err(|error| move_failed(sprint_id, target, &issues, error))?;
            for result in results.issues {
                if result.ok {
                    moved.push(result.issue);
                } else {
                    not_moved.push(result);
                }
            }
            if !not_moved.is_empty() {
                let refused: Vec<&str> = not_moved.iter().map(|r| r.issue.as_str()).collect();
                move_them_with = Some(rerun.add(target, &refused));
            }
        }

        Ok(SprintCloseResult {
            not_moved,
            move_them_with,
            plan: plan.clone(),
            moved,
        })
    }

    /// Exchanges the places of two sprints in the backlog's order
    /// (`POST /rest/agile/1.0/sprint/{sprintId}/swap`). Their names, dates and
    /// issues stay with them.
    ///
    /// A closed sprint is refused: Jira would take the swap and move the other
    /// sprint to where the closed one was.
    pub async fn swap_sprints(&self, sprint_id: u64, with: u64) -> Result<SprintSwap> {
        if sprint_id == with {
            bail!("A sprint cannot be swapped with itself. Nothing was sent");
        }
        let first = self.get_sprint(sprint_id).await?;
        let second = self.get_sprint(with).await?;
        if let Some(closed) = [&first, &second].into_iter().find(|s| s.state == "closed") {
            bail!(
                "A closed sprint cannot be swapped, and {} is closed. Nothing was sent",
                named(closed)
            );
        }
        let Rerun { flags, args } = Rerun::current();
        let list = first.origin_board_id.map_or_else(
            || "with `jira sprint list` for their board".to_string(),
            |board| {
                format!(
                    "with `jira sprint list --board-id {board} --state active,future --limit \
                     0{flags}` (MCP: `jira_sprint_list` with `board_id: {board}`, `state: \
                     active,future` and `limit: 0`{args})"
                )
            },
        );
        // Swapping is not safe to repeat: a second swap puts them back.
        let unconfirmed = Create::new(
            format!("Sprints {sprint_id} and {with} may have been swapped"),
            format!("{list}, since swapping them again would put them back"),
        );
        let url = format!(
            "{}/rest/agile/1.0/sprint/{sprint_id}/swap",
            self.instance_url()
        );
        let body = serde_json::json!({"sprintToSwapWith": with});
        let response = self.post_create(&url, &body, &unconfirmed).await?;
        Self::ensure_created(response, &unconfirmed).await?;
        Ok(SprintSwap {
            sprint: first,
            with: second,
        })
    }

    /// Every issue of a sprint, from the listing the deployment has (see
    /// `list_agile_issues`).
    async fn sprint_members(&self, sprint_id: u64) -> Result<Vec<Member>> {
        let api = match self.auth_mode() {
            AuthMode::Basic | AuthMode::OAuth => "software",
            AuthMode::Bearer => "agile",
        };
        let base = format!(
            "{}/rest/{api}/1.0/sprint/{sprint_id}/issue",
            self.instance_url()
        );
        let page_size = PAGE_SIZE.to_string();
        let mut members = Vec::new();
        let mut start_at = 0;
        let mut token: Option<String> = None;
        loop {
            let start = start_at.to_string();
            let mut params = vec![
                ("maxResults", page_size.as_str()),
                ("fields", "status,issuetype,parent"),
            ];
            match self.auth_mode() {
                AuthMode::Basic | AuthMode::OAuth => {
                    if let Some(token) = &token {
                        params.push(("nextPageToken", token));
                    }
                }
                AuthMode::Bearer => params.push(("startAt", &start)),
            }
            let url = reqwest::Url::parse_with_params(&base, &params)
                .context("Failed to build sprint issues URL")?;
            let response = Self::ensure_success(self.get_json(url.as_str()).await?).await?;
            let page: Value =
                Self::parse_json(response, "Failed to parse sprint issues response").await?;
            let issues = page["issues"]
                .as_array()
                .ok_or_else(|| anyhow!("Jira answered the sprint's issues without a list"))?;
            for issue in issues {
                members.push(Member::from_issue(issue)?);
            }
            start_at += issues.len();
            token = page["nextPageToken"].as_str().map(str::to_string);
            let more = page["isLast"].as_bool() != Some(true)
                && match self.auth_mode() {
                    AuthMode::Basic | AuthMode::OAuth => token.is_some(),
                    AuthMode::Bearer => page["total"]
                        .as_u64()
                        .map_or(!issues.is_empty(), |total| (start_at as u64) < total),
                };
            if !more {
                return Ok(members);
            }
            // Going on would read the same page again, and stopping would
            // leave the issues after it unmoved.
            if issues.is_empty() {
                bail!(
                    "Jira answered an empty page of sprint {sprint_id}'s issues and said more \
                     follow, so not all of them are known. Nothing was sent"
                );
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{body_json, method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    use clap::Parser as _;

    use super::*;
    use crate::atlassian::auth::{with_call_target, CallTarget};
    use crate::test_support::sprint::{
        accept_writes, board_config, closing_site, issues, mount_closing_site,
    };
    use crate::test_support::writes_sent;

    /// Runs `future` as a tool call that selected nothing, so that no
    /// `JIRAIYA_INSTANCE` another test sets gets into the commands quoted.
    async fn unselected<F: std::future::Future>(future: F) -> F::Output {
        with_call_target(CallTarget::default(), future).await
    }

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap()
    }

    async fn serve(server: &MockServer, at: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    /// A server whose board 3 has `sprints` in every state asked for.
    async fn board_with(sprints: Value) -> MockServer {
        let server = MockServer::start().await;
        serve(
            &server,
            "/rest/agile/1.0/board/3/sprint",
            json!({"values": sprints, "isLast": true}),
        )
        .await;
        server
    }

    fn of(id: u64, board: u64, complete: Option<&str>) -> Value {
        json!({
            "id": id, "name": format!("S{id}"), "state": "x",
            "originBoardId": board, "completeDate": complete
        })
    }

    async fn select(server: &MockServer, position: SprintPosition) -> Result<u64> {
        Ok(client(server).select_sprint(3, position).await?.id)
    }

    fn message<T: std::fmt::Debug>(result: Result<T>) -> String {
        format!("{:#}", result.unwrap_err())
    }

    // ── selection ──────────────────────────────────────────────────

    #[tokio::test]
    async fn each_position_asks_for_its_state() {
        for (position, state) in [
            (SprintPosition::Current, "active"),
            (SprintPosition::Previous, "closed"),
            (SprintPosition::Next, "future"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/rest/agile/1.0/board/3/sprint"))
                .and(query_param("state", state))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"values": [of(9, 3, None)], "isLast": true})),
                )
                .expect(1)
                .mount(&server)
                .await;
            assert_eq!(select(&server, position).await.unwrap(), 9);
        }
    }

    #[tokio::test]
    async fn next_is_the_first_future_sprint_of_the_board_itself() {
        let server = board_with(json!([of(4, 8, None), of(7, 3, None), of(5, 3, None)])).await;
        assert_eq!(select(&server, SprintPosition::Next).await.unwrap(), 7);
    }

    #[tokio::test]
    async fn previous_is_the_sprint_closed_last() {
        let server = board_with(json!([
            of(1, 3, Some("2026-03-01T00:00:00.000Z")),
            // Later, although its text sorts earlier.
            of(2, 3, Some("2026-03-01T09:00:00.000+08:00")),
            of(3, 3, Some("2026-02-01T00:00:00.000Z")),
            of(4, 3, None),
            of(5, 8, Some("2026-04-01T00:00:00.000Z"))
        ]))
        .await;
        assert_eq!(select(&server, SprintPosition::Previous).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn current_is_not_chosen_among_several() {
        let server = board_with(json!([of(7, 3, None), of(5, 3, None)])).await;
        assert_eq!(
            message(select(&server, SprintPosition::Current).await),
            "Board 3 has 2 active sprints: sprint 7 (S7), sprint 5 (S5). Name one by its \
             sprint ID"
        );
    }

    #[tokio::test]
    async fn a_position_without_a_sprint_says_so() {
        let server = board_with(json!([])).await;
        assert_eq!(
            message(select(&server, SprintPosition::Current).await),
            "Board 3 has no active sprint"
        );
        let server = board_with(json!([of(4, 8, None)])).await;
        assert_eq!(
            message(select(&server, SprintPosition::Next).await),
            "Board 3 has no future sprint of its own. It also shows sprint 4 (S4) of other \
             boards: name one by its sprint ID if you mean it"
        );
    }

    #[tokio::test]
    async fn a_sprint_without_an_origin_board_is_the_boards_own() {
        let server = board_with(json!([{"id": 7, "name": "S7", "state": "x"}])).await;
        assert_eq!(select(&server, SprintPosition::Current).await.unwrap(), 7);
        assert_eq!(select(&server, SprintPosition::Next).await.unwrap(), 7);
    }

    #[tokio::test]
    async fn a_sprint_without_a_complete_date_closed_when_it_ended() {
        let ended = |id: u64, end: &str| json!({"id": id, "name": "S", "state": "closed", "originBoardId": 3, "endDate": end});
        let server = board_with(json!([
            ended(1, "2026-02-01T00:00:00.000Z"),
            ended(2, "2026-03-01T00:00:00.000Z"),
            of(3, 3, Some("2026-01-01T00:00:00.000Z"))
        ]))
        .await;
        assert_eq!(select(&server, SprintPosition::Previous).await.unwrap(), 2);
    }

    #[test]
    fn a_destination_is_next_backlog_or_a_sprint_id() {
        assert_eq!("next".parse(), Ok(SprintDestination::Next));
        assert_eq!(" backlog ".parse(), Ok(SprintDestination::Backlog));
        assert_eq!("42".parse(), Ok(SprintDestination::Sprint(42)));
        assert!("Next sprint".parse::<SprintDestination>().is_err());
        assert!("-1".parse::<SprintDestination>().is_err());
    }

    // ── the plan ───────────────────────────────────────────────────

    async fn plan(server: &MockServer, destination: SprintDestination) -> Result<SprintClosePlan> {
        client(server).plan_sprint_close(1, None, destination).await
    }

    fn member(key: &str, status: &str, parent: Option<&str>) -> Value {
        let mut fields = json!({
            "status": {"id": status},
            "issuetype": {"subtask": parent.is_some()}
        });
        if let Some(parent) = parent {
            fields["parent"] = json!({"key": parent});
        }
        json!({"key": key, "fields": fields})
    }

    #[tokio::test]
    async fn the_plan_sorts_issues_by_the_done_column_and_subtasks_by_parent() {
        let server = MockServer::start().await;
        // Two pages, to be followed by the token.
        Mock::given(method("GET"))
            .and(path("/rest/software/1.0/sprint/1/issue"))
            .and(query_param("fields", "status,issuetype,parent"))
            .and(query_param_is_missing("nextPageToken"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [
                    member("P-1", "1", None),
                    member("P-2", "5", None),
                    member("P-3", "1", Some("P-1")),
                    member("P-4", "5", Some("P-1")),
                ],
                "nextPageToken": "two"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/software/1.0/sprint/1/issue"))
            .and(query_param("nextPageToken", "two"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [
                    member("P-5", "1", Some("P-2")),
                    member("P-6", "5", Some("P-2")),
                    // An epic's child is no sub-task: it is moved itself.
                    {"key": "P-7", "fields": {
                        "status": {"id": "3"},
                        "issuetype": {"subtask": false},
                        "parent": {"key": "P-100"}
                    }},
                ],
                "isLast": true
            })))
            .mount(&server)
            .await;
        mount_closing_site(&server).await;

        let plan = plan(&server, SprintDestination::Next).await.unwrap();
        // Status 3 is on no column, so it is not done.
        assert_eq!(plan.open_issues, ["P-1", "P-7"]);
        assert_eq!(plan.completed_issues, ["P-2"]);
        assert_eq!(plan.subtasks_moving_with_parent, ["P-3", "P-4"]);
        assert_eq!(plan.subtasks_staying, ["P-5"]);
        assert_eq!(plan.board_id, 3);
        assert_eq!(
            plan.move_to,
            Some(SprintCloseTarget::Sprint {
                sprint_id: 2,
                name: "Two".to_string()
            })
        );
        assert!(writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_personal_access_token_pages_the_agile_listing_by_offset() {
        let server = MockServer::start().await;
        for (start, key) in [("0", "P-1"), ("1", "P-2")] {
            Mock::given(method("GET"))
                .and(path("/rest/agile/1.0/sprint/1/issue"))
                .and(query_param("startAt", start))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "issues": [member(key, "1", None)], "total": 2
                })))
                .expect(1)
                .mount(&server)
                .await;
        }
        let client = AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        let members = client.sprint_members(1).await.unwrap();
        let keys: Vec<&str> = members.iter().map(|m| m.key.as_str()).collect();
        assert_eq!(keys, ["P-1", "P-2"]);
    }

    #[tokio::test]
    async fn a_software_page_without_a_token_ends_the_listing() {
        let server = MockServer::start().await;
        // The software listing says no `isLast`.
        Mock::given(method("GET"))
            .and(path("/rest/software/1.0/sprint/1/issue"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"issues": [member("P-1", "1", None)]})),
            )
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(client(&server).sprint_members(1).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_empty_page_that_says_more_follow_is_not_the_end() {
        let server = MockServer::start().await;
        serve(
            &server,
            "/rest/software/1.0/sprint/1/issue",
            json!({"issues": [], "nextPageToken": "two"}),
        )
        .await;
        mount_closing_site(&server).await;
        assert_eq!(
            message(plan(&server, SprintDestination::Backlog).await),
            "Jira answered an empty page of sprint 1's issues and said more follow, so not \
             all of them are known. Nothing was sent"
        );
    }

    #[tokio::test]
    async fn only_an_active_sprint_is_closed() {
        let server = closing_site().await;
        assert_eq!(
            message(
                client(&server)
                    .plan_sprint_close(2, None, SprintDestination::Next)
                    .await
            ),
            "Only an active sprint can be closed, and sprint 2 (Two) is future. Nothing was sent"
        );
    }

    #[tokio::test]
    async fn without_a_next_sprint_open_issues_are_not_closed_over() {
        let server = MockServer::start().await;
        serve(
            &server,
            "/rest/agile/1.0/board/3/sprint",
            json!({"values": [], "isLast": true}),
        )
        .await;
        mount_closing_site(&server).await;
        assert_eq!(
            message(plan(&server, SprintDestination::Next).await),
            "There is no next sprint for the 1 open issue(s): create one, or name `backlog` \
             or a sprint ID as where they go. Nothing was sent: Board 3 has no future sprint"
        );
        let plan = plan(&server, SprintDestination::Backlog).await.unwrap();
        assert_eq!(
            plan.move_to,
            Some(SprintCloseTarget::Backlog { backlog: true })
        );
    }

    #[tokio::test]
    async fn a_listing_that_fails_is_not_a_board_without_a_next_sprint() {
        for status in [403, 500] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/rest/agile/1.0/board/3/sprint"))
                .respond_with(ResponseTemplate::new(status))
                .mount(&server)
                .await;
            mount_closing_site(&server).await;
            let text = message(plan(&server, SprintDestination::Next).await);
            assert!(
                text.starts_with(
                    "The future sprints of board 3 could not be read, so where the 1 open \
                     issue(s) would go cannot be told. Nothing was sent: "
                ),
                "{text}"
            );
            assert!(text.contains(&status.to_string()), "{text}");
            assert!(!text.contains("backlog"), "{text}");
        }
    }

    #[tokio::test]
    async fn without_open_issues_no_next_sprint_is_needed() {
        let server = MockServer::start().await;
        serve(
            &server,
            "/rest/software/1.0/sprint/1/issue",
            issues(&[("P-2", "5")]),
        )
        .await;
        mount_closing_site(&server).await;
        accept_writes(&server).await;
        let client = client(&server);
        let plan = plan(&server, SprintDestination::Next).await.unwrap();
        assert_eq!(plan.move_to, None);
        client.close_sprint(&plan).await.unwrap();
        assert_eq!(
            writes_sent(&server).await,
            ["POST /rest/agile/1.0/sprint/1"]
        );
    }

    #[tokio::test]
    async fn a_named_destination_must_be_able_to_take_issues() {
        let server = MockServer::start().await;
        serve(
            &server,
            "/rest/agile/1.0/sprint/9",
            json!({"id": 9, "name": "Nine", "state": "closed"}),
        )
        .await;
        mount_closing_site(&server).await;
        for (target, refusal) in [
            (
                1,
                "The open issues cannot be moved to the sprint being closed",
            ),
            (
                9,
                "Issues cannot be moved to sprint 9 (Nine), which is closed",
            ),
            (
                404,
                "Could not read sprint 404, where the open issues were to go",
            ),
        ] {
            let text = message(plan(&server, SprintDestination::Sprint(target)).await);
            assert!(text.starts_with(refusal), "{text}");
        }
    }

    #[tokio::test]
    async fn another_board_must_show_the_sprint() {
        let server = closing_site().await;
        serve(
            &server,
            "/rest/agile/1.0/board/4/sprint",
            json!({"values": [], "isLast": true}),
        )
        .await;
        assert_eq!(
            message(
                client(&server)
                    .plan_sprint_close(1, Some(4), SprintDestination::Backlog)
                    .await
            ),
            "Board 4 does not show sprint 1 (One). Nothing was sent"
        );
    }

    /// A board without sprints, such as a kanban board, refuses the listing.
    #[tokio::test]
    async fn a_board_without_sprint_support_is_named_in_the_refusal() {
        let server = closing_site().await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board/9/sprint"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "errorMessages": ["The board does not support sprints"]
            })))
            .mount(&server)
            .await;
        let text = message(
            client(&server)
                .plan_sprint_close(1, Some(9), SprintDestination::Next)
                .await,
        );
        assert!(
            text.starts_with(
                "Could not tell whether board 9 shows sprint 1 (One). Nothing was sent: "
            ),
            "{text}"
        );
        assert!(
            text.contains("The board does not support sprints"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn another_board_that_shows_the_sprint_is_the_one_read() {
        let server = closing_site().await;
        serve(
            &server,
            "/rest/agile/1.0/board/4/sprint",
            json!({"values": [
                {"id": 1, "name": "One", "state": "active", "originBoardId": 3},
                {"id": 8, "name": "Eight", "state": "future", "originBoardId": 4}
            ], "isLast": true}),
        )
        .await;
        // The other way round from board 3: status 1 is its done column.
        let mut config = board_config(4);
        config["columnConfig"]["columns"] = json!([
            {"name": "To Do", "statuses": [{"id": "5"}]},
            {"name": "Done", "statuses": [{"id": "1"}]}
        ]);
        serve(&server, "/rest/agile/1.0/board/4/configuration", config).await;
        let plan = client(&server)
            .plan_sprint_close(1, Some(4), SprintDestination::Next)
            .await
            .unwrap();
        assert_eq!(plan.board_id, 4);
        assert_eq!(plan.open_issues, ["P-2"]);
        assert_eq!(plan.completed_issues, ["P-1"]);
        assert_eq!(plan.sprint_to_move_to(), Some(8));
    }

    #[tokio::test]
    async fn a_closed_sprint_says_how_to_find_what_was_left() {
        let server = MockServer::start().await;
        serve(
            &server,
            "/rest/agile/1.0/sprint/9",
            json!({"id": 9, "name": "Nine", "state": "closed"}),
        )
        .await;
        let text = message(
            unselected(client(&server).plan_sprint_close(9, None, SprintDestination::Next)).await,
        );
        assert_eq!(
            text,
            "Only an active sprint can be closed, and sprint 9 (Nine) is closed. Nothing was \
             sent. To find unfinished issues it left in the backlog, run `jira search --jql \
             'sprint = 9 AND statusCategory != Done AND sprint not in (openSprints(), \
             futureSprints())' --limit 0` (MCP: `jira_search` with `jql`), and add them to a \
             sprint with `jira sprint add` (MCP: `jira_sprint_add`)"
        );
        let command = text.split('`').nth(1).unwrap();
        let mut argv = vec!["jiraiya".to_string()];
        argv.extend(shlex::split(command).unwrap());
        crate::cli::Cli::try_parse_from(&argv).expect(command);
    }

    #[tokio::test]
    async fn a_board_without_statuses_cannot_say_what_is_done() {
        let server = MockServer::start().await;
        let mut config = board_config(3);
        config["columnConfig"]["columns"] = json!([{"name": "To Do", "statuses": []}]);
        serve(&server, "/rest/agile/1.0/board/3/configuration", config).await;
        mount_closing_site(&server).await;
        let text = message(plan(&server, SprintDestination::Backlog).await);
        assert!(
            text.starts_with("Board 3 has no column with statuses"),
            "{text}"
        );
    }

    // ── closing ────────────────────────────────────────────────────

    fn keys(count: usize) -> Vec<String> {
        (1..=count).map(|n| format!("P-{n}")).collect()
    }

    fn plan_of(open: usize) -> SprintClosePlan {
        SprintClosePlan {
            sprint_id: 1,
            name: "One".to_string(),
            board_id: 3,
            move_to: Some(SprintCloseTarget::Sprint {
                sprint_id: 2,
                name: "Two".to_string(),
            }),
            open_issues: keys(open),
            completed_issues: Vec::new(),
            subtasks_moving_with_parent: Vec::new(),
            subtasks_staying: Vec::new(),
        }
    }

    #[tokio::test]
    async fn the_sprint_is_closed_and_then_the_issues_move_in_batches() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/sprint/1"))
            .and(body_json(json!({"state": "closed"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        accept_writes(&server).await;
        let result = client(&server).close_sprint(&plan_of(120)).await.unwrap();
        assert_eq!(result.moved, keys(120));
        assert!(result.not_moved.is_empty());
        assert_eq!(
            writes_sent(&server).await,
            [
                "POST /rest/agile/1.0/sprint/1",
                "POST /rest/agile/1.0/sprint/2/issue",
                "POST /rest/agile/1.0/sprint/2/issue",
                "POST /rest/agile/1.0/sprint/2/issue",
            ]
        );
    }

    #[tokio::test]
    async fn a_refused_close_moves_nothing() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/sprint/1"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let err = client(&server).close_sprint(&plan_of(1)).await.unwrap_err();
        assert!(!crate::atlassian::unconfirmed_create::is_unconfirmed(&err));
        assert_eq!(
            writes_sent(&server).await,
            ["POST /rest/agile/1.0/sprint/1"]
        );
    }

    #[tokio::test]
    async fn a_failed_move_says_the_sprint_is_closed_and_how_to_move_the_issues() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/sprint/2/issue"))
            .respond_with(ResponseTemplate::new(204))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/sprint/2/issue"))
            .respond_with(ResponseTemplate::new(400).set_body_string("no"))
            .mount(&server)
            .await;
        accept_writes(&server).await;
        let text = message(unselected(client(&server).close_sprint(&plan_of(60))).await);
        let all = keys(60).join(",");
        assert!(
            text.starts_with(&format!(
                "Sprint 1 is closed, but its open issues were not all moved to sprint 2; those \
                 not moved are in the backlog. Move them with `jira sprint add --sprint-id 2 \
                 --issues {all}` (MCP: `jira_sprint_add` with `sprint_id: 2` and `issue_keys`): \
                 50 of 60 issues were already added to sprint 2 before this request failed"
            )),
            "{text}"
        );
    }

    #[tokio::test]
    async fn an_answer_that_does_not_show_the_move_says_issues_may_have_moved() {
        for (response, why) in [
            (ResponseTemplate::new(502), "the answer was HTTP 502"),
            (
                ResponseTemplate::new(207).set_body_string("not JSON"),
                "Atlassian answered with success, but the response could not be read",
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/rest/agile/1.0/sprint/2/issue"))
                .respond_with(response)
                .mount(&server)
                .await;
            accept_writes(&server).await;
            let err = client(&server).close_sprint(&plan_of(1)).await.unwrap_err();
            assert!(is_unconfirmed(&err), "{err:#}");
            let text = err.to_string();
            assert!(
                text.starts_with(&format!(
                    "Sprint 1 is closed, and some or all of its open issues may have been \
                     moved to sprint 2: {why}"
                )),
                "{text}"
            );
            assert!(!format!("{err:#}").contains("not all moved"), "{err:#}");
        }
    }

    #[tokio::test]
    async fn refused_issues_come_with_the_command_that_moves_them() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/sprint/2/issue"))
            .respond_with(ResponseTemplate::new(207).set_body_json(json!({"entries": [
                {"issueKey": "P-1", "status": 200},
                {"issueKey": "P-2", "status": 400, "errors": ["No"]}
            ]})))
            .mount(&server)
            .await;
        accept_writes(&server).await;
        let result = unselected(client(&server).close_sprint(&plan_of(2)))
            .await
            .unwrap();
        assert_eq!(result.moved, ["P-1"]);
        assert_eq!(
            result.move_them_with.as_deref(),
            Some(
                "`jira sprint add --sprint-id 2 --issues P-2` (MCP: `jira_sprint_add` with \
                 `sprint_id: 2` and `issue_keys`)"
            )
        );
    }

    #[tokio::test]
    async fn a_cancel_before_the_close_sends_nothing() {
        let server = closing_site().await;
        let token = CancellationToken::new();
        token.cancel();
        let client = client(&server);
        let text = message(interrupt::scope(token, client.close_sprint(&plan_of(1))).await);
        assert_eq!(text, NOTHING_SUBMITTED);
        assert!(writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_cancel_after_the_close_still_moves_every_issue() {
        let server = MockServer::start().await;
        let token = CancellationToken::new();
        let cancel = token.clone();
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/sprint/1"))
            .respond_with(move |_: &Request| {
                cancel.cancel();
                ResponseTemplate::new(200).set_body_json(json!({}))
            })
            .mount(&server)
            .await;
        accept_writes(&server).await;
        let client = client(&server);
        let result = interrupt::scope(token, client.close_sprint(&plan_of(60)))
            .await
            .unwrap();
        assert_eq!(result.moved.len(), 60);
    }

    // ── swapping ───────────────────────────────────────────────────

    #[tokio::test]
    async fn a_sprint_is_not_swapped_with_itself_or_a_closed_one() {
        let server = closing_site().await;
        serve(
            &server,
            "/rest/agile/1.0/sprint/9",
            json!({"id": 9, "name": "Nine", "state": "closed"}),
        )
        .await;
        let client = client(&server);
        assert_eq!(
            message(client.swap_sprints(2, 2).await),
            "A sprint cannot be swapped with itself. Nothing was sent"
        );
        assert_eq!(
            message(client.swap_sprints(2, 9).await),
            "A closed sprint cannot be swapped, and sprint 9 (Nine) is closed. Nothing was sent"
        );
        assert!(writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_refused_swap_fails() {
        let server = closing_site().await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/sprint/1/swap"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let err = client(&server).swap_sprints(1, 2).await.unwrap_err();
        assert!(!crate::atlassian::unconfirmed_create::is_unconfirmed(&err));
        assert!(format!("{err:#}").contains("403"), "{err:#}");
    }
}
