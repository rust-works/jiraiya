//! Comparing the settings of two boards, by reading them only
//! (rust-works/jiraiya#960).
//!
//! Jira's public API creates a board from a name, a type, a filter and a
//! location, and writes none of its settings, so a board made after another
//! can differ from it. This reads both and says where.
//!
//! The answer is never that two boards match: the public API does not expose
//! some settings (swimlanes and card layout among them), so a
//! [`BoardComparison`] always lists what it did not compare, and lists apart
//! what it should have compared and could not read.
//!
//! Status and quick filter IDs differ between projects, so "the same" is
//! decided as [`MATCHING`] says.

use std::collections::HashSet;

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::error::AtlassianError;
use crate::atlassian::jira_board::AgileQuickFilter;
use crate::atlassian::jira_types::{
    AgileBoardColumn, AgileBoardColumnStatus, AgileBoardConfig, AgileBoardEstimation,
};

/// How "the same" is decided, as every comparison says.
pub const MATCHING: [&str; 5] = [
    "Columns and quick filters are matched by name (the second of a repeated name with the \
     second), and their names and order must be equal, case and spaces included.",
    "Statuses are compared column by column and in the column's order. One status ID on both \
     boards is the same status.",
    "Two different status IDs are the same only when the boards use two filters, neither ID is \
     in any column of the other board, and their names (case included) and status categories \
     are equal. Boards over one filter hold the same issues, so there another ID is another \
     status.",
    "Estimation and rank fields are the same when their field IDs are.",
    "Sub-queries and quick filter JQL are compared as text, leading and trailing space aside: \
     queries that mean the same but are written differently, or that name each board's own \
     project, are reported as different.",
];

/// What the public API does not expose, so no comparison covers it.
const NOT_EXPOSED: [&str; 8] = [
    "swimlanes",
    "card layout and card colours",
    "the issue detail view's fields",
    "working days and days in column",
    "the time tracking statistic",
    "board administrators",
    "timeline settings",
    "any other board setting not named under `compared`",
];

/// What a comparison found. None of them says the boards match.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonResult {
    /// At least one compared setting differs.
    Different,
    /// Every setting under `compared` is the same. The settings under
    /// `not_compared` may still differ.
    NoDifferencesInComparedSettings,
    /// No difference was found, but some settings could not be read, so the
    /// boards may differ in them.
    Incomplete,
}

impl ComparisonResult {
    /// The word the serialized formats give it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Different => "different",
            Self::NoDifferencesInComparedSettings => "no_differences_in_compared_settings",
            Self::Incomplete => "incomplete",
        }
    }
}

/// A board that was compared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ComparedBoard {
    /// Board ID.
    pub id: u64,
    /// Board name.
    pub name: String,
    /// `scrum`, `kanban` or `simple`, when Jira reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub board_type: Option<String>,
    /// ID of the saved filter that selects the board's issues.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter_id: Option<String>,
}

impl From<&AgileBoardConfig> for ComparedBoard {
    fn from(config: &AgileBoardConfig) -> Self {
        Self {
            id: config.id,
            name: config.name.clone(),
            board_type: config.board_type.clone(),
            filter_id: config.filter_id.clone(),
        }
    }
}

/// One setting that differs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BoardDifference {
    /// The setting.
    pub setting: String,
    /// What the first board has.
    pub board: String,
    /// What the board it was compared with has.
    pub with: String,
}

/// A setting that should have been compared and could not be.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnreadSetting {
    /// The setting.
    pub setting: String,
    /// Why it could not be compared.
    pub reason: String,
}

/// Two statuses of different IDs that were taken to be the same.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatusMatch {
    /// The name both have.
    pub status: String,
    /// The first board's status ID.
    pub board_status_id: String,
    /// The status ID of the board it was compared with.
    pub with_status_id: String,
}

/// The comparison of two boards' settings.
///
/// The fields are in the order an answer that is cut short should keep them.
#[derive(Debug, Clone, Serialize)]
pub struct BoardComparison {
    /// What was found.
    pub result: ComparisonResult,
    /// The first board.
    pub board: ComparedBoard,
    /// The board it was compared with.
    pub with: ComparedBoard,
    /// Settings that could not be read or judged.
    pub not_read: Vec<UnreadSetting>,
    /// Settings no comparison covers, or that this one does not.
    pub not_compared: Vec<String>,
    /// Settings compared in full.
    pub compared: Vec<&'static str>,
    /// How "the same" was decided.
    pub matching: Vec<&'static str>,
    /// Statuses taken to be the same by name and category, their IDs
    /// differing.
    pub matched_by_name: Vec<StatusMatch>,
    /// The settings that differ.
    pub differences: Vec<BoardDifference>,
}

/// What was read of one board.
struct BoardSettings {
    config: AgileBoardConfig,
    /// The quick filters, or why they could not all be read.
    quick_filters: std::result::Result<Vec<AgileQuickFilter>, String>,
}

const BOARD_TYPE: &str = "board type";
const COLUMNS: &str = "columns";
const STATUS_MAPPING: &str = "status mapping";
const COLUMN_LIMITS: &str = "column limits";
const SUB_QUERY: &str = "sub-query";
const ESTIMATION: &str = "estimation";
const RANK_FIELD: &str = "rank field";
const QUICK_FILTERS: &str = "quick filters";

/// The settings a comparison covers when everything can be read.
const SETTINGS: [&str; 8] = [
    BOARD_TYPE,
    COLUMNS,
    STATUS_MAPPING,
    COLUMN_LIMITS,
    SUB_QUERY,
    ESTIMATION,
    RANK_FIELD,
    QUICK_FILTERS,
];

/// The differences and gaps as they are found.
#[derive(Default)]
struct Findings {
    differences: Vec<BoardDifference>,
    not_read: Vec<UnreadSetting>,
    matched_by_name: Vec<StatusMatch>,
    /// The entries of [`SETTINGS`] that are not compared in full.
    gaps: Vec<&'static str>,
}

impl Findings {
    fn differ(
        &mut self,
        setting: impl Into<String>,
        board: impl Into<String>,
        with: impl Into<String>,
    ) {
        self.differences.push(BoardDifference {
            setting: setting.into(),
            board: board.into(),
            with: with.into(),
        });
    }

    /// Records that `what`, part of the `settings`, could not be compared.
    fn unread(
        &mut self,
        settings: &[&'static str],
        what: impl Into<String>,
        reason: impl Into<String>,
    ) {
        self.gaps.extend_from_slice(settings);
        self.not_read.push(UnreadSetting {
            setting: what.into(),
            reason: reason.into(),
        });
    }
}

/// A value of an option as a difference shows it.
fn shown(value: Option<impl ToString>) -> String {
    value.map_or_else(|| "(none)".to_string(), |v| v.to_string())
}

/// Items of the two boards paired by name, the n-th of a name with the n-th,
/// each with a label that tells a repeated name apart: the first board's in
/// its order, then those only the other has.
fn paired<'a, T>(
    board: &'a [T],
    with: &'a [T],
    name: fn(&T) -> &str,
) -> Vec<(String, Option<&'a T>, Option<&'a T>)> {
    let keys = |items: &'a [T]| -> Vec<((&'a str, usize), &'a T)> {
        items
            .iter()
            .enumerate()
            .map(|(at, item)| {
                let nth = items[..=at]
                    .iter()
                    .filter(|other| name(other) == name(item))
                    .count();
                ((name(item), nth), item)
            })
            .collect()
    };
    let (board, with) = (keys(board), keys(with));
    let repeated = |wanted: &str| {
        [&board, &with]
            .iter()
            .any(|side| side.iter().any(|((n, nth), _)| *n == wanted && *nth > 1))
    };
    let label = |(name, nth): (&str, usize)| {
        if repeated(name) {
            format!("{name:?} (#{nth})")
        } else {
            format!("{name:?}")
        }
    };
    let mut pairs: Vec<_> = board
        .iter()
        .map(|(key, item)| {
            let other = with.iter().find(|(k, _)| k == key).map(|(_, other)| *other);
            (label(*key), Some(*item), other)
        })
        .collect();
    pairs.extend(
        with.iter()
            .filter(|(key, _)| !board.iter().any(|(k, _)| k == key))
            .map(|(key, item)| (label(*key), None, Some(*item))),
    );
    pairs
}

/// Records the names and order of the `kind`, if they differ.
fn compare_names<T>(
    findings: &mut Findings,
    kind: &str,
    board: &[T],
    with: &[T],
    name: fn(&T) -> &str,
) {
    let names =
        |items: &[T]| -> Vec<String> { items.iter().map(|i| name(i).to_string()).collect() };
    let (board, with) = (names(board), names(with));
    if board != with {
        let list = |names: &[String]| {
            if names.is_empty() {
                return "(none)".to_string();
            }
            let quoted: Vec<String> = names.iter().map(|n| format!("{n:?}")).collect();
            quoted.join(", ")
        };
        findings.differ(
            format!("{kind} (names and order)"),
            list(&board),
            list(&with),
        );
    }
}

/// A column's statuses as a difference shows them.
fn statuses_shown(statuses: &[AgileBoardColumnStatus]) -> String {
    if statuses.is_empty() {
        return "(no statuses)".to_string();
    }
    let each: Vec<String> = statuses
        .iter()
        .map(|status| match (&status.name, &status.category) {
            (Some(name), Some(category)) => format!("{name} ({category}, {})", status.id),
            (Some(name), None) => format!("{name} ({})", status.id),
            _ => format!("status {}", status.id),
        })
        .collect();
    each.join(", ")
}

/// Whether the two boards use one saved filter, and so hold the same issues.
#[derive(Debug, Clone, Copy)]
enum Filters {
    One,
    Two,
    /// Jira did not report both.
    Unknown,
}

/// What, besides its own column, says whether two status IDs can be the same
/// status.
struct Mapping<'a> {
    filters: Filters,
    /// The IDs in any column of the first board.
    board: HashSet<&'a str>,
    /// The IDs in any column of the other.
    with: HashSet<&'a str>,
}

impl<'a> Mapping<'a> {
    fn new(board: &'a AgileBoardConfig, with: &'a AgileBoardConfig) -> Self {
        let ids = |config: &'a AgileBoardConfig| {
            config
                .columns
                .iter()
                .flat_map(|column| &column.statuses)
                .map(|status| status.id.as_str())
                .collect()
        };
        Self {
            filters: match (&board.filter_id, &with.filter_id) {
                (Some(a), Some(b)) if a == b => Filters::One,
                (Some(_), Some(_)) => Filters::Two,
                _ => Filters::Unknown,
            },
            board: ids(board),
            with: ids(with),
        }
    }
}

/// Compares the statuses of a column both boards have.
fn compare_statuses(
    findings: &mut Findings,
    mapping: &Mapping<'_>,
    column: &str,
    board: &[AgileBoardColumnStatus],
    with: &[AgileBoardColumnStatus],
) {
    let setting = format!("statuses of column {column}");
    let differ = |findings: &mut Findings| {
        findings.differ(setting.clone(), statuses_shown(board), statuses_shown(with));
    };
    if board.len() != with.len() {
        differ(findings);
        return;
    }
    // The places where the two IDs differ: only these need a judgement.
    let others: Vec<_> = board
        .iter()
        .zip(with)
        .filter(|(a, b)| a.id != b.id)
        .collect();
    if others.is_empty() {
        return;
    }
    let named =
        |status: &AgileBoardColumnStatus| status.name.is_some() && status.category.is_some();
    // What is known to differ comes before what is unknown, so that an unnamed
    // status never hides a difference beside it.
    let differs = matches!(mapping.filters, Filters::One)
        || others.iter().any(|(a, b)| {
            // The other board has this very status, and has it elsewhere.
            mapping.with.contains(a.id.as_str())
                || mapping.board.contains(b.id.as_str())
                || (named(a) && named(b) && (a.name != b.name || a.category != b.category))
        });
    if differs {
        differ(findings);
        return;
    }
    let unnamed: Vec<&str> = others
        .iter()
        .flat_map(|(a, b)| [*a, *b])
        .filter(|status| !named(status))
        .map(|status| status.id.as_str())
        .collect();
    let unknown = if !unnamed.is_empty() {
        Some(format!(
            "Jira's status list gave no name or category for status {}",
            unnamed.join(", ")
        ))
    } else if matches!(mapping.filters, Filters::Unknown) {
        Some("Jira did not report both boards' filters".to_string())
    } else {
        None
    };
    if let Some(why) = unknown {
        findings.unread(
            &[STATUS_MAPPING],
            setting,
            format!(
                "{why}, so whether these are the same is unknown: {} against {}",
                statuses_shown(board),
                statuses_shown(with)
            ),
        );
        return;
    }
    for (a, b) in others {
        let matched = StatusMatch {
            status: a.name.clone().unwrap_or_default(),
            board_status_id: a.id.clone(),
            with_status_id: b.id.clone(),
        };
        if !findings.matched_by_name.contains(&matched) {
            findings.matched_by_name.push(matched);
        }
    }
}

/// A column only one board has, as a difference shows it.
fn column_shown(column: &AgileBoardColumn) -> String {
    format!(
        "statuses: {}; minimum: {}; maximum: {}",
        statuses_shown(&column.statuses),
        shown(column.min),
        shown(column.max)
    )
}

/// Compares the columns, their statuses and their limits.
fn compare_columns(findings: &mut Findings, board: &AgileBoardConfig, with: &AgileBoardConfig) {
    let without: Vec<String> = [board, with]
        .iter()
        .filter(|config| config.columns.is_empty())
        .map(|config| config.id.to_string())
        .collect();
    if !without.is_empty() {
        findings.unread(
            &[COLUMNS, STATUS_MAPPING, COLUMN_LIMITS],
            "columns, status mapping and column limits",
            format!(
                "Jira returned no columns for board {}",
                without.join(" and ")
            ),
        );
        return;
    }
    match (&board.constraint_type, &with.constraint_type) {
        (Some(a), Some(b)) if a == b => {}
        (Some(a), Some(b)) => findings.differ("what column limits count", a, b),
        _ => findings.unread(
            &[COLUMN_LIMITS],
            "what column limits count",
            "Jira did not report it for both boards",
        ),
    }
    let name: fn(&AgileBoardColumn) -> &str = |column| &column.name;
    let mapping = Mapping::new(board, with);
    compare_names(findings, COLUMNS, &board.columns, &with.columns, name);
    for (label, a, b) in paired(&board.columns, &with.columns, name) {
        match (a, b) {
            (Some(a), Some(b)) => {
                compare_statuses(findings, &mapping, &label, &a.statuses, &b.statuses);
                for (limit, a, b) in [("minimum", a.min, b.min), ("maximum", a.max, b.max)] {
                    if a != b {
                        findings.differ(format!("{limit} of column {label}"), shown(a), shown(b));
                    }
                }
            }
            (a, b) => {
                let side = |column: Option<&AgileBoardColumn>| {
                    column.map_or_else(|| "no such column".to_string(), column_shown)
                };
                findings.differ(format!("column {label}"), side(a), side(b));
            }
        }
    }
}

/// An estimation as a difference shows it.
fn estimation_shown(estimation: Option<&AgileBoardEstimation>) -> String {
    let Some(estimation) = estimation else {
        return "none reported".to_string();
    };
    match (&estimation.field_id, &estimation.field_name) {
        (Some(id), Some(name)) => format!("{} {id} ({name})", estimation.estimation_type),
        (Some(id), None) => format!("{} {id}", estimation.estimation_type),
        _ => estimation.estimation_type.clone(),
    }
}

/// Compares how the boards estimate.
fn compare_estimation(findings: &mut Findings, board: &AgileBoardConfig, with: &AgileBoardConfig) {
    // Jira leaves the setting out for a kanban board, which does not estimate.
    // Any other board may estimate (a team-managed one may have sprints), so
    // there its absence says nothing.
    let missing: Vec<String> = [board, with]
        .iter()
        .filter(|config| {
            config.estimation.is_none() && config.board_type.as_deref() != Some("kanban")
        })
        .map(|config| config.id.to_string())
        .collect();
    if !missing.is_empty() {
        findings.unread(
            &[ESTIMATION],
            ESTIMATION,
            format!(
                "Jira reported none for board {}, which is not a kanban board",
                missing.join(" and ")
            ),
        );
        return;
    }
    let (a, b) = (board.estimation.as_ref(), with.estimation.as_ref());
    let same = match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) if a.estimation_type == b.estimation_type => {
            if a.estimation_type == "field" && (a.field_id.is_none() || b.field_id.is_none()) {
                findings.unread(&[ESTIMATION], ESTIMATION, "Jira did not name the field");
                return;
            }
            a.field_id == b.field_id
        }
        _ => false,
    };
    if !same {
        findings.differ(ESTIMATION, estimation_shown(a), estimation_shown(b));
    }
}

/// Compares the quick filters.
fn compare_quick_filters(findings: &mut Findings, board: &BoardSettings, with: &BoardSettings) {
    let (a, b) = match (&board.quick_filters, &with.quick_filters) {
        (Ok(a), Ok(b)) => (a, b),
        (a, b) => {
            for (settings, filters) in [(board, a), (with, b)] {
                if let Err(reason) = filters {
                    findings.unread(
                        &[QUICK_FILTERS],
                        format!("quick filters of board {}", settings.config.id),
                        reason,
                    );
                }
            }
            return;
        }
    };
    let name: fn(&AgileQuickFilter) -> &str = |filter| &filter.name;
    compare_names(findings, QUICK_FILTERS, a, b, name);
    for (label, a, b) in paired(a, b, name) {
        match (a, b) {
            (Some(a), Some(b)) => {
                // Jira takes no quick filter without JQL, so a blank one was
                // not reported.
                if a.jql.trim().is_empty() || b.jql.trim().is_empty() {
                    findings.unread(
                        &[QUICK_FILTERS],
                        format!("JQL of quick filter {label}"),
                        "Jira did not report it for both boards",
                    );
                } else if a.jql.trim() != b.jql.trim() {
                    findings.differ(format!("JQL of quick filter {label}"), &a.jql, &b.jql);
                }
                let description = |f: &AgileQuickFilter| {
                    f.description
                        .as_deref()
                        .unwrap_or_default()
                        .trim()
                        .to_string()
                };
                let (a, b) = (description(a), description(b));
                if a != b {
                    let or_none = |text: String| shown(Some(text).filter(|t| !t.is_empty()));
                    findings.differ(
                        format!("description of quick filter {label}"),
                        or_none(a),
                        or_none(b),
                    );
                }
            }
            (a, b) => {
                let side = |filter: Option<&AgileQuickFilter>| {
                    filter.map_or_else(
                        || "no such quick filter".to_string(),
                        |f| {
                            let jql = Some(f.jql.as_str()).filter(|q| !q.trim().is_empty());
                            format!("JQL: {}", jql.unwrap_or("not reported"))
                        },
                    )
                };
                findings.differ(format!("quick filter {label}"), side(a), side(b));
            }
        }
    }
}

/// What this comparison of the two boards leaves out.
fn not_compared(
    board: &AgileBoardConfig,
    with: &AgileBoardConfig,
    matched_by_name: &[StatusMatch],
) -> Vec<String> {
    let mut left_out = vec![format!(
        "not in Jira's public API: {}",
        NOT_EXPOSED.join("; ")
    )];
    let same_filter = board.filter_id.is_some() && board.filter_id == with.filter_id;
    if !same_filter {
        let filter = |config: &AgileBoardConfig| {
            config.filter_id.as_ref().map_or_else(
                || format!("board {} names no filter", config.id),
                |id| format!("board {} uses filter {id}", config.id),
            )
        };
        left_out.push(format!(
            "the saved filters' queries and shares ({}, {})",
            filter(board),
            filter(with)
        ));
    }
    left_out.extend(
        [
            "board properties, and a team-managed board's feature toggles",
            "which statuses of each board's projects are in no column",
            "the boards' names and locations",
        ]
        .map(String::from),
    );
    if !matched_by_name.is_empty() {
        left_out.push(
            "whether the statuses under `matched_by_name` stand for each other: only their \
             names and categories are equal, so if the issues of the boards can have both, \
             each is shown on one board and not on the other"
                .to_string(),
        );
    }
    left_out
}

/// Compares what was read of two boards.
fn compare(board: &BoardSettings, with: &BoardSettings) -> BoardComparison {
    let (a, b) = (&board.config, &with.config);
    let mut findings = Findings::default();

    match (&a.board_type, &b.board_type) {
        (Some(a), Some(b)) if a == b => {}
        (Some(a), Some(b)) => findings.differ(BOARD_TYPE, a, b),
        _ => findings.unread(
            &[BOARD_TYPE],
            BOARD_TYPE,
            "Jira did not report it for both boards",
        ),
    }
    compare_columns(&mut findings, a, b);
    let query = |config: &AgileBoardConfig| {
        config
            .sub_query
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(str::to_string)
    };
    if query(a) != query(b) {
        findings.differ(SUB_QUERY, shown(query(a)), shown(query(b)));
    }
    compare_estimation(&mut findings, a, b);
    match (a.rank_field_id, b.rank_field_id) {
        (Some(x), Some(y)) if x == y => {}
        (Some(x), Some(y)) => findings.differ(
            RANK_FIELD,
            format!("customfield_{x}"),
            format!("customfield_{y}"),
        ),
        _ => findings.unread(
            &[RANK_FIELD],
            RANK_FIELD,
            "Jira did not report it for both boards",
        ),
    }
    compare_quick_filters(&mut findings, board, with);

    let result = if !findings.differences.is_empty() {
        ComparisonResult::Different
    } else if !findings.not_read.is_empty() {
        ComparisonResult::Incomplete
    } else {
        ComparisonResult::NoDifferencesInComparedSettings
    };
    BoardComparison {
        result,
        board: a.into(),
        with: b.into(),
        not_read: findings.not_read,
        not_compared: not_compared(a, b, &findings.matched_by_name),
        compared: SETTINGS
            .into_iter()
            .filter(|setting| !findings.gaps.contains(setting))
            .collect(),
        matching: MATCHING.to_vec(),
        matched_by_name: findings.matched_by_name,
        differences: findings.differences,
    }
}

impl AtlassianClient {
    /// Compares the settings of board `board_id` with those of board
    /// `with_board_id`, by reading both. Writes nothing.
    ///
    /// # Errors
    ///
    /// Before any request when the two are one board; otherwise when either
    /// board's configuration cannot be read. Quick filters that cannot be
    /// read do not fail it: the comparison says so.
    pub async fn compare_boards(
        &self,
        board_id: u64,
        with_board_id: u64,
    ) -> Result<BoardComparison> {
        if board_id == with_board_id {
            bail!("Both are board {board_id}: give two different boards. Nothing was read");
        }
        let board = self.board_settings(board_id).await?;
        let with = self.board_settings(with_board_id).await?;
        Ok(compare(&board, &with))
    }

    /// Reads what a comparison needs of one board.
    async fn board_settings(&self, board_id: u64) -> Result<BoardSettings> {
        let config = self
            .get_board_configuration(board_id)
            .await
            .with_context(|| format!("Failed to read the configuration of board {board_id}"))?;
        // With no limit, every page is read.
        let quick_filters = match self.get_board_quick_filters(board_id, 0).await {
            Ok(list) => Ok(list.quick_filters),
            // Credentials Jira does not take are no property of the board.
            Err(err)
                if matches!(
                    err.downcast_ref::<AtlassianError>(),
                    Some(
                        AtlassianError::ApiRequestFailed { status: 401, .. }
                            | AtlassianError::CredentialsRejected { .. }
                            | AtlassianError::OAuthScopeMismatch(_)
                            | AtlassianError::OAuthLoginChanged
                            | AtlassianError::OAuthTokensNotSaved(_)
                    )
                ) =>
            {
                return Err(err)
            }
            Err(err) => Err(format!("{err:#}")),
        };
        Ok(BoardSettings {
            config,
            quick_filters,
        })
    }
}

#[cfg(test)]
#[path = "jira_board_compare_tests.rs"]
mod tests;
