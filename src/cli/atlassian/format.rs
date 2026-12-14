//! Atlassian-specific output-format helpers.
//!
//! The [`OutputFormat`] enum and the serializing formats (`write_output`, the
//! [`JsonlSerialize`] trait and the blanket `Vec<T>` impl) live in the shared
//! [`crate::cli::format`] module and are re-exported here. This module adds the
//! [`ContentFormat`] input/output enum (JFM vs ADF), the `JsonlSerialize` impls
//! for Atlassian collection wrapper types, and the one renderer of `table`,
//! `csv` and `plain`.
//!
//! A command writes its output with [`write_listing`] or [`print_listing`],
//! giving the data to serialize and a [`Listing`]: the [`Table`] its three
//! column formats show, and what `-o table` puts around it. So every command
//! that takes `-o table` takes `csv` and `plain`, with the same columns.
//!
//! The columns of `csv` and `plain` do not depend on the data that comes back,
//! so that a position or a header can be relied on (rust-works/jiraiya#562). A
//! column the data may leave empty is added all the same, and left out of
//! `table` alone ([`Column::when_filled`]). Some headers do follow the site or
//! the results, such as that of a `--fields` column.
//!
//! Most of what they show comes from other users of the site, so none of the
//! three passes a control character to a terminal
//! ([`crate::utils::terminal`]). `table` and `plain` also leave out the
//! bidirectional controls. `csv`, which is data for another program, keeps
//! them, and keeps tab, CR and LF inside a field. The serialized formats are
//! for the shared module to make safe on a terminal.

use std::io::Write;

use anyhow::{Context, Result};
use clap::ValueEnum;
use serde::Serialize;

use crate::cli::format::write_output;
pub use crate::cli::format::{
    write_items_jsonl, write_scalar_jsonl, Columnar, JsonlSerialize, OutputFormat,
};

use crate::atlassian::activity::ActivityReport;
use crate::atlassian::confluence_api::{
    ConfluenceLikes, ConfluencePermissionsCheck, ConfluenceProperty, ConfluencePropertyListPage,
    ContentViewsReport, StaleReport,
};
use crate::atlassian::confluence_task::{ConfluenceTask, TaskPage};
use crate::atlassian::confluence_template::{ConfluenceTemplate, ConfluenceTemplatePage};
use crate::atlassian::confluence_types::{
    BlogPostSummaryPage, ConfluenceAttachmentPage, ConfluenceContentItem, ConfluenceFolder,
    ConfluenceSpaceDetails, ConfluenceSpacePage, PageSummaryPage, SavedSpace,
};
use crate::atlassian::confluence_types::{
    ConfluenceAccess, ConfluenceGroupSearchResults, ConfluenceRestrictions,
    ConfluenceSearchResults, ConfluenceUserGetResults, ConfluenceUserSearchResults,
    ConfluenceWatcherList,
};
use crate::atlassian::jira_board::{
    AgileBoardSummary, AgileBoardVersionList, AgileQuickFilterList,
};
use crate::atlassian::jira_board_compare::BoardComparison;
use crate::atlassian::jira_field_scheme::JiraFieldSchemeDetail;
use crate::atlassian::jira_form::JiraForm;
use crate::atlassian::jira_label::JiraLabelList;
use crate::atlassian::jira_permissions::JiraPermissionsCheck;
use crate::atlassian::jira_picker::IssuePickerResult;
use crate::atlassian::jira_property::JiraEntityProperty;
use crate::atlassian::jira_release_notes::JiraVersionRelatedWorkList;
use crate::atlassian::jira_sprint::{SprintClosePlan, SprintCloseResult, SprintSwap};
use crate::atlassian::jira_sprint_report::SprintReport;
use crate::atlassian::jira_time_in_status::TimeInStatusReport;
use crate::atlassian::jira_timesheet::JiraTimesheet;
use crate::atlassian::jira_types::{
    AgileBoardConfig, AgileBoardList, AgileEpicList, AgileIssueResults, AgileSprint,
    AgileSprintList, CreateMeta, IssueEditMeta, JiraDevStatus, JiraDevStatusSummary,
    JiraIssueCount, JiraProjectDetails, JiraProjectList, JiraProjectVersionList, JiraSearchResult,
    JiraUserGetResults, JiraUserSearchResults, JiraVersionDetails, JiraVotes, JiraWatcherList,
    JiraWorklogList,
};
use crate::atlassian::jql_check::JqlCheck;
use crate::atlassian::search::CombinedSearchResults;
use crate::utils::terminal::{self, safe_writeln};

/// Output/input format for Atlassian content (read/write/create commands).
#[derive(Clone, Debug, Default, ValueEnum)]
pub enum ContentFormat {
    /// JFM markdown with YAML frontmatter.
    #[default]
    Jfm,
    /// Raw Atlassian Document Format JSON.
    Adf,
}

/// Content format of the Jira commands that also pass wiki markup through
/// ([ADR-0012](../../../docs/adrs/adr-0012.md)).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum JiraContentFormat {
    /// JFM markdown with YAML frontmatter.
    #[default]
    Jfm,
    /// Raw Atlassian Document Format JSON.
    Adf,
    /// Jira Server and Data Center wiki markup, sent and returned as it is.
    Wiki,
}

impl JiraContentFormat {
    /// The format whose bodies are converted to and from ADF; `None` for wiki
    /// markup, which is not converted.
    #[must_use]
    pub const fn converted(self) -> Option<ContentFormat> {
        match self {
            Self::Jfm => Some(ContentFormat::Jfm),
            Self::Adf => Some(ContentFormat::Adf),
            Self::Wiki => None,
        }
    }
}

/// Content format of the Confluence commands that also pass storage format
/// through ([ADR-0012](../../../docs/adrs/adr-0012.md)).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum ConfluenceWriteFormat {
    /// JFM markdown with YAML frontmatter.
    #[default]
    Jfm,
    /// Raw Atlassian Document Format JSON.
    Adf,
    /// Confluence storage format, sent as it is (Server and Data Center).
    Storage,
}

impl ConfluenceWriteFormat {
    /// The format whose bodies are converted to and from ADF; `None` for
    /// storage format, which is not converted.
    #[must_use]
    pub const fn converted(self) -> Option<ContentFormat> {
        match self {
            Self::Jfm => Some(ContentFormat::Jfm),
            Self::Adf => Some(ContentFormat::Adf),
            Self::Storage => None,
        }
    }
}

/// The body format a Confluence listing of comments may be asked for, beside
/// its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum StorageFormat {
    /// Confluence storage format, as it is (Server and Data Center).
    Storage,
}

/// The body format a Jira listing of comments may be asked for, beside its
/// own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum WikiFormat {
    /// Jira Server and Data Center wiki markup, as it is.
    Wiki,
}

/// One cell of a [`Table`]: the value `csv` and `plain` write, whole, and what
/// `table` shows when that differs.
#[derive(Clone, Debug, Default)]
pub struct Cell {
    value: String,
    shown: Option<String>,
}

impl Cell {
    /// A value every format shows as it is.
    pub fn new(value: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            shown: None,
        }
    }

    /// A value that may be absent: `table` shows `-`, and `csv` and `plain`
    /// leave the field empty.
    pub fn optional(value: Option<impl Into<String>>) -> Self {
        value.map_or_else(|| Self::default().shown_as("-"), Self::new)
    }

    /// A yes/no value of a column that `table` marks only where it is set.
    pub fn mark(set: bool) -> Self {
        if set {
            Self::new("yes")
        } else {
            Self::new("no").shown_as("-")
        }
    }

    /// Has `table` show `shown`, such as a shortened value, in place of the
    /// value.
    #[must_use]
    pub fn shown_as(mut self, shown: impl Into<String>) -> Self {
        self.shown = Some(shown.into());
        self
    }

    /// What `table` shows.
    fn shown(&self) -> &str {
        self.shown.as_deref().unwrap_or(&self.value)
    }
}

impl From<String> for Cell {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&String> for Cell {
    fn from(value: &String) -> Self {
        Self::new(value)
    }
}

impl From<&str> for Cell {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

/// One column of a [`Table`]. The alignment and width apply to `table` only.
#[derive(Clone, Debug, Default)]
pub struct Column {
    header: String,
    right: bool,
    min_width: usize,
    data_only: bool,
    when_filled: bool,
}

impl Column {
    /// A left-aligned column headed `header`.
    pub fn new(header: impl Into<String>) -> Self {
        Self {
            header: header.into(),
            ..Self::default()
        }
    }

    /// Aligns the column, and its header, to the right.
    #[must_use]
    pub fn right(mut self) -> Self {
        self.right = true;
        self
    }

    /// Keeps the column at least `width` characters wide.
    #[must_use]
    pub fn min_width(mut self, width: usize) -> Self {
        self.min_width = width;
        self
    }

    /// Leaves the column to `csv` and `plain`, for a value that `table` shows
    /// under its row instead (see [`Table::push_with_detail`]).
    #[must_use]
    pub fn data_only(mut self) -> Self {
        self.data_only = true;
        self
    }

    /// Has `table` leave the column out unless some row has a value in it.
    /// `csv` and `plain` always have it.
    #[must_use]
    pub fn when_filled(mut self) -> Self {
        self.when_filled = true;
        self
    }
}

impl From<&str> for Column {
    fn from(header: &str) -> Self {
        Self::new(header)
    }
}

/// The dashes `table` draws under the headers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Rule {
    /// Under each column, those of the last one only as long as its header, so
    /// a long free-text column does not draw a long line.
    #[default]
    Header,
    /// Across the whole width of every column.
    Full,
    /// None.
    Omitted,
}

/// One row of a [`Table`], and the lines `table` prints under it.
#[derive(Clone, Debug, Default)]
struct Row {
    cells: Vec<Cell>,
    detail: String,
}

/// Rows under named columns: what `table`, `csv` and `plain` show.
#[derive(Clone, Debug, Default)]
pub struct Table {
    columns: Vec<Column>,
    rows: Vec<Row>,
    headerless: bool,
    rule: Rule,
    indent: usize,
}

impl Table {
    /// An empty table with these columns.
    pub fn new<C: Into<Column>>(columns: impl IntoIterator<Item = C>) -> Self {
        Self {
            columns: columns.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    /// The two-column table of one record's fields.
    pub fn fields<N: Into<Cell>, V: Into<Cell>>(fields: impl IntoIterator<Item = (N, V)>) -> Self {
        let mut table = Self::new(["FIELD", "VALUE"]).full_rule();
        for (name, value) in fields {
            table.push(vec![name.into(), value.into()]);
        }
        table
    }

    /// Adds a row, which has one cell per column.
    pub fn push(&mut self, row: Vec<Cell>) {
        self.push_with_detail(row, String::new());
    }

    /// Adds a row under which `table` prints `detail`: whole lines, each ended
    /// by a newline. `csv` and `plain` leave it out, so a value they need has a
    /// column.
    pub fn push_with_detail(&mut self, cells: Vec<Cell>, detail: String) {
        debug_assert_eq!(cells.len(), self.columns.len(), "one cell per column");
        self.rows.push(Row { cells, detail });
    }

    /// The table with these rows added.
    #[must_use]
    pub fn rows(mut self, rows: impl IntoIterator<Item = Vec<Cell>>) -> Self {
        for row in rows {
            self.push(row);
        }
        self
    }

    /// Has `table` rule the whole width of the last column, too.
    #[must_use]
    pub fn full_rule(mut self) -> Self {
        self.rule = Rule::Full;
        self
    }

    /// Has `table` draw no rule under the headers.
    #[must_use]
    pub fn without_rule(mut self) -> Self {
        self.rule = Rule::Omitted;
        self
    }

    /// Has `table` show the rows alone, without headers or a rule.
    #[must_use]
    pub fn without_header(mut self) -> Self {
        self.headerless = true;
        self
    }

    /// Has `table` indent every line by `spaces`.
    #[must_use]
    pub fn indented(mut self, spaces: usize) -> Self {
        self.indent = spaces;
        self
    }

    /// The `table` form: the headers, the rule and the rows in columns two
    /// spaces apart, widths counted in characters. Each header and cell is
    /// put on one line ([`terminal::line()`]), and each row's detail keeps its
    /// lines ([`terminal::block`]).
    pub fn text(&self) -> String {
        let headers: Vec<String> = self
            .columns
            .iter()
            .map(|column| terminal::line(&column.header))
            .collect();
        let rows: Vec<Vec<String>> = self
            .rows
            .iter()
            .map(|row| {
                row.cells
                    .iter()
                    .map(|cell| terminal::line(cell.shown()))
                    .collect()
            })
            .collect();
        // Each column `table` shows, with its index and width.
        let shown: Vec<(usize, &Column, usize)> = self
            .columns
            .iter()
            .enumerate()
            .filter(|&(i, column)| {
                let filled = || self.rows.iter().any(|row| !row.cells[i].value.is_empty());
                !column.data_only && (!column.when_filled || filled())
            })
            .map(|(i, column)| {
                let header = (!self.headerless).then(|| headers[i].chars().count());
                let width = rows
                    .iter()
                    .map(|row| row[i].chars().count())
                    .chain(header)
                    .chain([column.min_width])
                    .max()
                    .unwrap_or(0);
                (i, column, width)
            })
            .collect();
        let write_line = |text: &mut String, cell: &dyn Fn(usize, usize) -> String| {
            let mut line = " ".repeat(self.indent);
            for (position, &(i, column, width)) in shown.iter().enumerate() {
                if position > 0 {
                    line.push_str("  ");
                }
                let cell = cell(i, width);
                // Padded by hand: a formatting width has a limit, which a
                // long value from the site can pass.
                let padding = " ".repeat(width.saturating_sub(cell.chars().count()));
                if column.right {
                    line.push_str(&padding);
                    line.push_str(&cell);
                } else {
                    line.push_str(&cell);
                    if position + 1 < shown.len() {
                        line.push_str(&padding);
                    }
                }
            }
            // The last column is not padded, and an empty one leaves no gap.
            text.push_str(line.trim_end());
            text.push('\n');
        };
        let mut text = String::new();
        if !self.headerless {
            write_line(&mut text, &|i, _| headers[i].clone());
        }
        if !self.headerless && self.rule != Rule::Omitted {
            let last = shown.last().map(|&(i, _, _)| i);
            write_line(&mut text, &|i, width| {
                let width = if Some(i) == last && self.rule == Rule::Header {
                    headers[i].chars().count()
                } else {
                    width
                };
                "-".repeat(width)
            });
        }
        for (row, cells) in self.rows.iter().zip(&rows) {
            write_line(&mut text, &|i, _| cells[i].clone());
            text.push_str(&terminal::block(&row.detail));
        }
        text
    }

    /// The `csv` form (RFC 4180): a header record, then one per row, each
    /// ended by CRLF.
    fn write_csv(&self, out: &mut dyn Write) -> Result<()> {
        let headers = self.columns.iter().enumerate().map(|(i, column)| {
            let field = csv_field(&column.header);
            // Excel takes a file that starts with `ID` for a SYLK file, unless
            // it is quoted.
            if i == 0 && field.starts_with("ID") {
                format!("\"{field}\"")
            } else {
                field
            }
        });
        write_record(out, headers, ",", "\r\n")?;
        for row in &self.rows {
            let fields = row.cells.iter().map(|c| csv_field(&c.value));
            write_record(out, fields, ",", "\r\n")?;
        }
        Ok(())
    }

    /// The `plain` form: one line per row, its values separated by tabs.
    fn write_plain(&self, out: &mut dyn Write) -> Result<()> {
        for row in &self.rows {
            let fields = row.cells.iter().map(|c| terminal::line(&c.value));
            write_record(out, fields, "\t", "\n")?;
        }
        Ok(())
    }
}

/// Writes one `csv` or `plain` record.
fn write_record(
    out: &mut dyn Write,
    fields: impl Iterator<Item = String>,
    separator: &str,
    end: &str,
) -> Result<()> {
    let line = fields.collect::<Vec<_>>().join(separator);
    write!(out, "{line}{end}").context("Failed to write the listing")
}

/// What a spreadsheet may take for the start of a formula: OWASP's list for
/// CSV injection, with the full-width forms.
const FORMULA_STARTS: [char; 11] = [
    '=', '+', '-', '@', '\t', '\r', '\n', '\u{ff1d}', '\u{ff0b}', '\u{ff0d}', '\u{ff20}',
];

/// Whether `value` is a negative number written out, such as `-1` or `-2.5`,
/// which a spreadsheet reads as that number and cannot take for anything else.
fn is_negative_number(value: &str) -> bool {
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    value
        .strip_prefix('-')
        .is_some_and(|number| match number.split_once('.') {
            Some((whole, fraction)) => digits(whole) && digits(fraction),
            None => digits(number),
        })
}

/// A value as a CSV field.
///
/// Most values come from other users of the site, so control characters other
/// than tab, CR and LF are removed, and a value that starts as a formula
/// gets a leading `'`, which has a spreadsheet read it as text. A negative
/// number is left as it is. A field that was prefixed, or holds a comma, a
/// quote or a line break, is quoted, with its quotes doubled.
fn csv_field(value: &str) -> String {
    let mut field: String = value
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let formula = field.starts_with(FORMULA_STARTS) && !is_negative_number(&field);
    if formula {
        field.insert(0, '\'');
    }
    if formula || field.contains([',', '"', '\r', '\n']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field
    }
}

/// What a command shows in the column formats: a [`Table`], and what `-o
/// table` puts around it.
#[derive(Clone, Debug, Default)]
pub struct Listing {
    table: Table,
    text: Option<String>,
    empty: Option<String>,
    notes: Vec<String>,
}

impl Listing {
    /// A listing whose `table` form is the table itself.
    pub fn new(table: Table) -> Self {
        Self {
            table,
            ..Self::default()
        }
    }

    /// Has `table` print `line` in place of a table without rows.
    #[must_use]
    pub fn empty_text(mut self, line: impl Into<String>) -> Self {
        self.empty = Some(line.into());
        self
    }

    /// Adds a footnote, such as how to fetch the next page: `table` prints it
    /// after the rows, and `csv` and `plain` on stderr, apart from the data.
    #[must_use]
    pub fn note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    /// Adds a footnote if there is one.
    #[must_use]
    pub fn maybe_note(self, note: Option<String>) -> Self {
        match note {
            Some(note) => self.note(note),
            None => self,
        }
    }

    /// Has `table` print `text`, for a view that is not one table. It says
    /// what the footnotes say itself.
    ///
    /// Its lines are kept, so a builder passes a value that belongs on one
    /// line through [`terminal::line()`].
    #[must_use]
    pub fn text(mut self, text: impl Into<String>) -> Self {
        self.text = Some(text.into());
        self
    }

    /// Writes the listing to `out`, and in `csv` and `plain` its footnotes to
    /// `err`.
    pub fn write(&self, format: Columnar, out: &mut dyn Write, err: &mut dyn Write) -> Result<()> {
        match format {
            Columnar::Table => return self.write_table(out),
            Columnar::Csv => self.table.write_csv(out)?,
            Columnar::Plain => self.table.write_plain(out)?,
        }
        for note in &self.notes {
            safe_writeln!(err, "{}", terminal::line(note)).context("Failed to write a note")?;
        }
        Ok(())
    }

    /// The `table` form. All of it, however it was made, passes through
    /// [`terminal::block`].
    fn write_table(&self, out: &mut dyn Write) -> Result<()> {
        let text = match (&self.text, &self.empty) {
            (Some(text), _) => text.clone(),
            (None, Some(empty)) if self.table.rows.is_empty() => format!("{empty}\n"),
            (None, _) => {
                let notes = self.notes.iter().map(|note| format!("\n{note}\n"));
                std::iter::once(self.table.text()).chain(notes).collect()
            }
        };
        out.write_all(terminal::block(&text).as_bytes())
            .context("Failed to write the listing")
    }

    /// What `format` writes to stdout, and to stderr.
    #[cfg(test)]
    #[allow(clippy::unwrap_used)]
    pub(crate) fn rendered(&self, format: Columnar) -> (String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        self.write(format, &mut out, &mut err).unwrap();
        (
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    /// What `-o table` writes.
    #[cfg(test)]
    pub(crate) fn table_view(&self) -> String {
        self.rendered(Columnar::Table).0
    }

    /// What `-o csv` writes to stdout.
    #[cfg(test)]
    pub(crate) fn csv_view(&self) -> String {
        self.rendered(Columnar::Csv).0
    }

    /// What `-o plain` writes to stdout.
    #[cfg(test)]
    pub(crate) fn plain_view(&self) -> String {
        self.rendered(Columnar::Plain).0
    }
}

/// Writes a command's output to `out` in `format`: `data` serialized, or the
/// `listing` of it as a table, CSV or tab-separated rows (whose footnotes go
/// to stderr). `out` is a command's standard output, so the serialized formats
/// are written for a terminal when that is one.
pub fn write_listing<T: Serialize + JsonlSerialize>(
    data: &T,
    format: &OutputFormat,
    out: &mut dyn Write,
    listing: impl FnOnce() -> Listing,
) -> Result<()> {
    write_output(data, format, terminal::shows_data(), out, |columns, out| {
        listing().write(columns, out, &mut std::io::stderr())
    })
}

/// [`write_listing`] to stdout.
pub fn print_listing<T: Serialize + JsonlSerialize>(
    data: &T,
    format: &OutputFormat,
    listing: impl FnOnce() -> Listing,
) -> Result<()> {
    write_listing(data, format, &mut std::io::stdout().lock(), listing)
}

impl JsonlSerialize for JiraFieldSchemeDetail {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for JqlCheck {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for ConfluenceFolder {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for ConfluenceContentItem {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for SavedSpace {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for AgileBoardList {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.boards.iter(), out)
    }
}

impl JsonlSerialize for AgileBoardSummary {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for AgileQuickFilterList {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.quick_filters.iter(), out)
    }
}

impl JsonlSerialize for AgileBoardVersionList {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.versions.iter(), out)
    }
}

impl JsonlSerialize for AgileSprintList {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.sprints.iter(), out)
    }
}

impl JsonlSerialize for AgileEpicList {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.epics.iter(), out)
    }
}

impl JsonlSerialize for AgileBoardConfig {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

// One line: split up, a difference could be read without what was left out.
impl JsonlSerialize for BoardComparison {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for AgileSprint {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

// The whole report on one line: a line per issue would lose whether the report
// is complete.
impl JsonlSerialize for SprintReport {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for SprintClosePlan {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for SprintCloseResult {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for SprintSwap {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for AgileIssueResults {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.issues.iter(), out)
    }
}

impl JsonlSerialize for JiraSearchResult {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.issues.iter(), out)
    }
}

impl JsonlSerialize for JiraIssueCount {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for JiraProjectList {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.projects.iter(), out)
    }
}

impl JsonlSerialize for JiraProjectDetails {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for CreateMeta {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.fields.iter(), out)
    }
}

impl JsonlSerialize for IssueEditMeta {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.fields.iter(), out)
    }
}

impl JsonlSerialize for JiraProjectVersionList {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.versions.iter(), out)
    }
}

impl JsonlSerialize for JiraVersionDetails {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for JiraLabelList {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.labels.iter(), out)
    }
}

impl JsonlSerialize for IssuePickerResult {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        #[derive(Serialize)]
        struct PickerRow<'a> {
            section_id: &'a str,
            section: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            id: Option<&'a str>,
            key: &'a str,
            summary: &'a str,
        }
        let rows: Vec<PickerRow<'_>> = self
            .sections
            .iter()
            .flat_map(|section| {
                section.issues.iter().map(move |issue| PickerRow {
                    section_id: &section.id,
                    section: &section.label,
                    id: issue.id.as_deref(),
                    key: &issue.key,
                    summary: &issue.summary,
                })
            })
            .collect();
        write_items_jsonl(rows.iter(), out)
    }
}

impl JsonlSerialize for JiraVersionRelatedWorkList {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.items.iter(), out)
    }
}

impl JsonlSerialize for JiraWatcherList {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.watchers.iter(), out)
    }
}

/// One line: the count and `has_voted` belong with the voters, so the votes
/// are not split into one line per voter.
impl JsonlSerialize for JiraVotes {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for JiraWorklogList {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.worklogs.iter(), out)
    }
}

impl JsonlSerialize for JiraTimesheet {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.entries.iter(), out)
    }
}

impl JsonlSerialize for ConfluenceSearchResults {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.results.iter(), out)
    }
}

impl JsonlSerialize for CombinedSearchResults {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.results.iter(), out)
    }
}

/// One line: the window bounds, user, total time spent and per-source
/// summaries belong with the three activity sections.
impl JsonlSerialize for ActivityReport {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for ContentViewsReport {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.results.iter(), out)
    }
}

impl JsonlSerialize for StaleReport {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.results.iter(), out)
    }
}

impl JsonlSerialize for ConfluenceUserSearchResults {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.users.iter(), out)
    }
}

impl JsonlSerialize for ConfluenceGroupSearchResults {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.groups.iter(), out)
    }
}

impl JsonlSerialize for ConfluenceAccess {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for ConfluenceRestrictions {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for ConfluenceWatcherList {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.watchers.iter(), out)
    }
}

impl JsonlSerialize for ConfluenceAttachmentPage {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.results.iter(), out)
    }
}

impl JsonlSerialize for ConfluenceSpacePage {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.results.iter(), out)
    }
}

impl JsonlSerialize for ConfluenceTemplate {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for ConfluenceTemplatePage {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.results.iter(), out)
    }
}

impl JsonlSerialize for ConfluenceSpaceDetails {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for PageSummaryPage {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.results.iter(), out)
    }
}

impl JsonlSerialize for TaskPage {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.results.iter(), out)
    }
}

impl JsonlSerialize for ConfluenceTask {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for BlogPostSummaryPage {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.results.iter(), out)
    }
}

impl JsonlSerialize for JiraUserSearchResults {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.users.iter(), out)
    }
}

impl JsonlSerialize for JiraUserGetResults {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.users.iter(), out)
    }
}

impl JsonlSerialize for JiraForm {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for JiraEntityProperty {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for ConfluenceProperty {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for ConfluencePropertyListPage {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.results.iter(), out)
    }
}

impl JsonlSerialize for ConfluenceUserGetResults {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.users.iter(), out)
    }
}

impl JsonlSerialize for JiraDevStatus {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for JiraDevStatusSummary {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for JiraPermissionsCheck {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for ConfluencePermissionsCheck {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

/// One line: the count belongs with the likers, matching `JiraVotes`.
impl JsonlSerialize for ConfluenceLikes {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for TimeInStatusReport {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.issues.iter(), out)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    // ── Table: the `table` form ────────────────────────────────────

    fn cells(values: &[&str]) -> Vec<Cell> {
        values.iter().map(|v| Cell::new(*v)).collect()
    }

    #[test]
    fn table_pads_all_but_the_last_column_by_characters() {
        let table = Table::new(["ID", "NAME", "NOTE"])
            .full_rule()
            .rows([cells(&["1", "Täsk", "x"]), cells(&["100", "B", "longer"])]);
        assert_eq!(
            table.text(),
            "ID   NAME  NOTE\n\
             ---  ----  ------\n\
             1    Täsk  x\n\
             100  B     longer\n"
        );
    }

    #[test]
    fn table_rules_the_last_column_only_as_wide_as_its_header() {
        let table = Table::new(["ID", "NOTE"]).rows([cells(&["1", "a longer note"])]);
        assert_eq!(table.text(), "ID  NOTE\n--  ----\n1   a longer note\n");
    }

    #[test]
    fn table_with_no_rows_is_the_header() {
        assert_eq!(Table::new(["A", "BB"]).full_rule().text(), "A  BB\n-  --\n");
    }

    #[test]
    fn table_aligns_indents_and_widens_columns() {
        let columns = [
            Column::new("N").right(),
            Column::new("KEY").min_width(5),
            Column::new("SIZE").right().min_width(6),
        ];
        let table = Table::new(columns)
            .indented(2)
            .without_rule()
            .rows([cells(&["100", "a", "42"])]);
        assert_eq!(table.text(), "    N  KEY      SIZE\n  100  a          42\n");
    }

    #[test]
    fn table_without_a_header_is_as_wide_as_its_rows() {
        let table = Table::new(["IDENTIFIER", "NAME"])
            .without_header()
            .indented(2)
            .rows([cells(&["1", "One"]), cells(&["22", "Two"])]);
        assert_eq!(table.text(), "  1   One\n  22  Two\n");
    }

    #[test]
    fn table_lays_out_values_longer_than_a_formatting_width_can_be() {
        let long = "x".repeat(70_000);
        let table = Table::new(["A", "B"]).rows([cells(&[&long, &long]), cells(&["1", "2"])]);
        let text = table.text();
        let last = text.lines().last().unwrap();
        assert_eq!(last, format!("1{}  2", " ".repeat(69_999)));
        // The last column is not padded.
        assert_eq!(text.lines().next().unwrap().len(), 70_000 + 2 + 1);
    }

    #[test]
    fn table_leaves_no_gap_after_empty_trailing_cells() {
        let table = Table::new(["ID", "A", "B"]).rows([cells(&["1", "", ""])]);
        assert_eq!(table.text(), "ID  A  B\n--  -  -\n1\n");
    }

    #[test]
    fn table_prints_a_detail_under_its_row_in_place_of_a_data_only_column() {
        let mut table = Table::new([
            Column::new("ID"),
            Column::new("TITLE"),
            Column::new("EXCERPT").data_only(),
        ]);
        table.push_with_detail(
            cells(&["1", "One", "a long excerpt"]),
            "    a long…\n".to_string(),
        );
        table.push(cells(&["2", "Two", ""]));
        assert_eq!(
            table.text(),
            "ID  TITLE\n--  -----\n1   One\n    a long…\n2   Two\n"
        );
        assert_eq!(
            Listing::new(table).csv_view(),
            "\"ID\",TITLE,EXCERPT\r\n1,One,a long excerpt\r\n2,Two,\r\n"
        );
    }

    #[test]
    fn a_column_shown_when_filled_is_always_in_csv_and_plain() {
        let table = |note: Cell| {
            let columns = [
                Column::new("ID"),
                Column::new("NOTE").when_filled(),
                Column::new("NAME"),
            ];
            Listing::new(Table::new(columns).rows([
                vec![
                    Cell::new("1"),
                    Cell::optional(None::<String>),
                    Cell::new("a"),
                ],
                vec![Cell::new("2"), note, Cell::new("b")],
            ]))
        };
        let unused = table(Cell::optional(None::<String>));
        assert_eq!(unused.table_view(), "ID  NAME\n--  ----\n1   a\n2   b\n");
        assert_eq!(unused.csv_view(), "\"ID\",NOTE,NAME\r\n1,,a\r\n2,,b\r\n");
        assert_eq!(unused.plain_view(), "1\t\ta\n2\t\tb\n");
        let used = table(Cell::new("x"));
        assert_eq!(
            used.table_view(),
            "ID  NOTE  NAME\n--  ----  ----\n1   -     a\n2   x     b\n"
        );
        assert_eq!(used.csv_view(), "\"ID\",NOTE,NAME\r\n1,,a\r\n2,x,b\r\n");
    }

    #[test]
    fn cells_show_placeholders_in_the_table_only() {
        let table = Table::new(["A", "B", "C", "D", "E"]).rows([vec![
            Cell::optional(None::<String>),
            Cell::mark(false),
            Cell::mark(true),
            Cell::new("whole value").shown_as("whole…"),
            Cell::optional(Some("set")),
        ]]);
        let listing = Listing::new(table);
        assert!(listing.table_view().ends_with("\n-  -  yes  whole…  set\n"));
        assert_eq!(
            listing.csv_view(),
            "A,B,C,D,E\r\n,no,yes,whole value,set\r\n"
        );
        assert_eq!(listing.plain_view(), "\tno\tyes\twhole value\tset\n");
    }

    #[test]
    fn table_of_fields_has_a_row_per_field() {
        let table = Table::fields([("Key", "PROJ"), ("Name", "A project")]);
        assert_eq!(
            table.text(),
            "FIELD  VALUE\n-----  ---------\nKey    PROJ\nName   A project\n"
        );
    }

    // ── CSV ────────────────────────────────────────────────────────

    #[test]
    fn csv_quotes_commas_quotes_and_line_breaks_only() {
        for (value, field) in [
            ("plain text", "plain text"),
            (" spaced ", " spaced "),
            ("a;b\tc", "a;b\tc"),
            ("a,b", "\"a,b\""),
            ("say \"hi\"", "\"say \"\"hi\"\"\""),
            ("\"", "\"\"\"\""),
            ("one\ntwo", "\"one\ntwo\""),
            ("one\r\ntwo", "\"one\r\ntwo\""),
            ("one\rtwo", "\"one\rtwo\""),
            ("Zoë 日本", "Zoë 日本"),
            ("", ""),
        ] {
            assert_eq!(csv_field(value), field, "{value:?}");
        }
    }

    #[test]
    fn csv_keeps_a_spreadsheet_from_reading_a_formula() {
        for (value, field) in [
            ("=1+1", "\"'=1+1\""),
            ("+1", "\"'+1\""),
            ("-1+1", "\"'-1+1\""),
            ("-A1", "\"'-A1\""),
            ("-", "\"'-\""),
            ("-1.", "\"'-1.\""),
            ("-.5", "\"'-.5\""),
            ("-1.2.3", "\"'-1.2.3\""),
            ("-1e9", "\"'-1e9\""),
            ("- 1", "\"'- 1\""),
            ("-\u{ff11}", "\"'-\u{ff11}\""),
            ("@SUM(A1)", "\"'@SUM(A1)\""),
            ("\t=1", "\"'\t=1\""),
            ("\r=1", "\"'\r=1\""),
            ("\n=1", "\"'\n=1\""),
            ("\u{ff1d}1", "\"'\u{ff1d}1\""),
            ("\u{ff0b}1", "\"'\u{ff0b}1\""),
            ("\u{ff0d}1", "\"'\u{ff0d}1\""),
            ("\u{ff20}x", "\"'\u{ff20}x\""),
            (
                "=HYPERLINK(\"https://example.com\",\"x\")",
                "\"'=HYPERLINK(\"\"https://example.com\"\",\"\"x\"\")\"",
            ),
            // A removed control character does not hide a formula.
            ("\u{1b}=1", "\"'=1\""),
            ("\0@x", "\"'@x\""),
            // Only the start of a field makes a formula.
            ("a=1", "a=1"),
            (" =1", " =1"),
            ("'=1", "'=1"),
        ] {
            assert_eq!(csv_field(value), field, "{value:?}");
        }
    }

    #[test]
    fn csv_leaves_a_negative_number_as_it_is() {
        for value in ["-1", "-0", "-42", "-2.5", "-1000000.000001"] {
            assert_eq!(csv_field(value), value);
        }
    }

    #[test]
    fn csv_removes_control_characters_other_than_tab_and_line_breaks() {
        assert_eq!(
            csv_field("a\u{1b}[31mb\u{7}c\u{7f}d\u{9b}e\0f"),
            "a[31mbcdef"
        );
    }

    #[test]
    fn csv_writes_a_header_then_rows_in_column_order_ended_by_crlf() {
        let table = Table::new(["KEY", "=HEAD", "A,B"])
            .rows([cells(&["1", "2", "3"]), cells(&["4", "5", "6"])]);
        assert_eq!(
            Listing::new(table).csv_view(),
            "KEY,\"'=HEAD\",\"A,B\"\r\n1,2,3\r\n4,5,6\r\n"
        );
    }

    #[test]
    fn csv_quotes_a_first_header_that_excel_would_take_for_sylk() {
        for (headers, record) in [
            (["ID", "ID"], "\"ID\",ID\r\n"),
            (["IDENTIFIER", "A"], "\"IDENTIFIER\",A\r\n"),
            (["ISSUE", "ID"], "ISSUE,ID\r\n"),
            (["id", "A"], "id,A\r\n"),
        ] {
            assert_eq!(Listing::new(Table::new(headers)).csv_view(), record);
        }
        // Only the header starts the file.
        let table = Table::new(["N"]).rows([cells(&["ID"])]);
        assert_eq!(Listing::new(table).csv_view(), "N\r\nID\r\n");
    }

    // ── plain ──────────────────────────────────────────────────────

    #[test]
    fn plain_keeps_a_value_on_one_row_in_one_field() {
        for (value, field) in [
            ("a\tb", "a b"),
            ("a\nb", "a b"),
            ("a\rb", "a b"),
            ("a\r\nb", "a b"),
            ("a\n\nb", "a  b"),
            ("a\u{2028}b\u{2029}c", "a b c"),
            ("a,\"b\"", "a,\"b\""),
            ("=1+1", "=1+1"),
        ] {
            let table = Table::new(["TEXT"]).rows([cells(&[value])]);
            let plain = Listing::new(table).plain_view();
            assert_eq!(plain, format!("{field}\n"), "{value:?}");
        }
    }

    #[test]
    fn plain_removes_terminal_escapes_and_other_control_characters() {
        let value =
            "\u{1b}]0;title\u{7}a\u{1b}[2Jb\u{8}c\u{b}d\u{c}e\u{85}f\u{9b}g\u{7f}\0\u{202e}";
        let table = Table::new(["TEXT"]).rows([cells(&[value])]);
        assert_eq!(Listing::new(table).plain_view(), "]0;titlea[2Jbcdefg\n");
    }

    #[test]
    fn plain_writes_tab_separated_rows_without_a_header_or_truncation() {
        let long = "x".repeat(500);
        let table = Table::new(["KEY", "TEXT"]).rows([
            vec!["1".into(), Cell::new(&long).shown_as("x...")],
            cells(&["2", "two\tparts"]),
        ]);
        assert_eq!(
            Listing::new(table).plain_view(),
            format!("1\t{long}\n2\ttwo parts\n")
        );
    }

    // ── Text from the site ─────────────────────────────────────────

    /// A value as another user of the site could write it: an escape sequence
    /// that clears the screen, a second line, and characters of every kind a
    /// terminal acts on.
    const HOSTILE: &str = "a\u{1b}[2J\r\nb\tc\u{7}\u{7f}\u{9b}\u{202e}\u{2066}d";

    /// Whether `text` holds nothing a terminal acts on, besides the tabs and
    /// line ends a listing writes itself.
    fn is_safe(text: &str) -> bool {
        !text
            .replace("\r\n", "\n")
            .chars()
            .any(terminal::is_removed_from_block)
    }

    #[test]
    fn a_table_keeps_each_cell_and_header_on_its_row() {
        let table = Table::new([Column::new(HOSTILE), Column::new("N").right()])
            .full_rule()
            .rows([vec![Cell::new(HOSTILE), "1".into()]])
            .rows([vec![Cell::new("x").shown_as(HOSTILE), "2".into()]]);
        let line = "a[2J b cd";
        let rule = "-".repeat(line.len());
        // The widths are those of what is shown.
        assert_eq!(
            table.text(),
            format!("{line}  N\n{rule}  -\n{line}  1\n{line}  2\n")
        );
    }

    #[test]
    fn no_part_of_a_listing_sends_a_control_character() {
        let rows = || {
            let mut table = Table::new([HOSTILE]);
            table.push_with_detail(vec![Cell::new(HOSTILE)], format!("  {HOSTILE}\n"));
            table
        };
        let listings = [
            Listing::new(rows()).note(HOSTILE),
            Listing::new(rows()).text(format!("{HOSTILE}\n")),
            Listing::new(Table::new([HOSTILE])).empty_text(HOSTILE),
        ];
        for listing in &listings {
            for format in [Columnar::Table, Columnar::Plain] {
                let (out, err) = listing.rendered(format);
                assert!(is_safe(&out), "{format:?}: {out:?}");
                assert!(is_safe(&err), "{format:?}: {err:?}");
            }
            let (out, err) = listing.rendered(Columnar::Csv);
            assert!(is_safe(&err), "{err:?}");
            assert!(
                !out.chars()
                    .any(|c| c.is_control() && !matches!(c, '\t' | '\r' | '\n')),
                "{out:?}"
            );
        }
        // A block view keeps its lines.
        assert_eq!(listings[1].table_view(), "a[2J\nb\tcd\n");
    }

    #[test]
    fn csv_keeps_the_bidirectional_controls() {
        // It is data for another program (rust-works/jiraiya#561).
        assert_eq!(csv_field("a\u{202e}b"), "a\u{202e}b");
    }

    #[test]
    fn serialized_formats_keep_the_data_as_it_is() {
        let data = vec![HOSTILE.to_string()];
        let written = |format: OutputFormat| {
            let mut out = Vec::new();
            write_listing(&data, &format, &mut out, Listing::default).unwrap();
            String::from_utf8(out).unwrap()
        };
        let read: Vec<String> = serde_json::from_str(&written(OutputFormat::Json)).unwrap();
        assert_eq!(read, data);
        let line = written(OutputFormat::Jsonl);
        let read: String = serde_json::from_str(&line).unwrap();
        assert_eq!(read, HOSTILE);
        // YAML escapes the control characters itself.
        let yaml = written(OutputFormat::Yaml);
        let read: Vec<String> = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(read, data);
        assert!(!yaml.contains(['\u{1b}', '\u{7f}', '\u{9b}']), "{yaml:?}");
    }

    // ── Listing ────────────────────────────────────────────────────

    fn noted() -> Listing {
        Listing::new(Table::new(["ID"]).rows([cells(&["1"])]))
            .empty_text("Nothing found.")
            .note("Next page: --cursor abc")
            .maybe_note(None)
            .maybe_note(Some("1 of 2 \u{1b}[31mshown\nso far".to_string()))
    }

    #[test]
    fn footnotes_follow_the_table_but_go_to_stderr_with_the_data_formats() {
        let (out, err) = noted().rendered(Columnar::Table);
        assert_eq!(
            out,
            "ID\n--\n1\n\nNext page: --cursor abc\n\n1 of 2 [31mshown\nso far\n"
        );
        assert_eq!(err, "");
        for (format, data) in [(Columnar::Csv, "\"ID\"\r\n1\r\n"), (Columnar::Plain, "1\n")] {
            let (out, err) = noted().rendered(format);
            assert_eq!(out, data);
            // One line each, without the control characters.
            assert_eq!(err, "Next page: --cursor abc\n1 of 2 [31mshown so far\n");
        }
    }

    #[test]
    fn empty_listing_says_so_in_the_table_only() {
        let listing = Listing::new(Table::new(["ID"]))
            .empty_text("Nothing found.")
            .note("a note");
        assert_eq!(listing.table_view(), "Nothing found.\n");
        assert_eq!(listing.csv_view(), "\"ID\"\r\n");
        assert_eq!(listing.plain_view(), "");
        // Without such a line, the headers show.
        assert_eq!(Listing::new(Table::new(["ID"])).table_view(), "ID\n--\n");
    }

    #[test]
    fn text_replaces_the_table_in_the_table_form_only() {
        let listing = Listing::new(Table::new(["ID"]).rows([cells(&["1"])]))
            .empty_text("unused")
            .note("a note")
            .text("A block view.\n");
        assert_eq!(listing.table_view(), "A block view.\n");
        assert_eq!(listing.plain_view(), "1\n");
    }

    #[test]
    fn listing_propagates_every_write_failure() {
        for format in [Columnar::Table, Columnar::Csv, Columnar::Plain] {
            assert_every_write_failure_propagates(|out| {
                noted().write(format, out, &mut Vec::new())
            });
        }
        for format in [Columnar::Csv, Columnar::Plain] {
            assert_every_write_failure_propagates(|err| {
                noted().write(format, &mut Vec::new(), err)
            });
        }
    }

    // ── write_listing / print_listing ──────────────────────────────

    #[test]
    fn write_listing_builds_the_listing_only_for_the_column_formats() {
        let data = vec![1_i32, 2];
        let listing = || {
            let rows = data.iter().map(|n| vec![Cell::new(n.to_string())]);
            Listing::new(Table::new(["N"]).rows(rows))
        };
        for (format, expected) in [
            (OutputFormat::Table, "N\n-\n1\n2\n"),
            (OutputFormat::Csv, "N\r\n1\r\n2\r\n"),
            (OutputFormat::Plain, "1\n2\n"),
        ] {
            let mut out = Vec::new();
            write_listing(&data, &format, &mut out, listing).unwrap();
            assert_eq!(String::from_utf8(out).unwrap(), expected, "{format:?}");
        }
        // A serialized format writes the data alone.
        let mut out = Vec::new();
        write_listing(&data, &OutputFormat::Jsonl, &mut out, Listing::default).unwrap();
        assert_eq!(out, b"1\n2\n");
    }

    #[test]
    fn print_listing_writes_to_stdout() {
        let data = vec![1_i32];
        for format in [OutputFormat::Plain, OutputFormat::Json] {
            print_listing(&data, &format, || Listing::new(Table::new(["N"]))).unwrap();
        }
    }
    use crate::atlassian::confluence_types::{ConfluenceSearchResult, ConfluenceUserSearchResult};
    use crate::atlassian::jira_types::{
        AgileBoard, AgileSprint, JiraComment, JiraDevStatusCount, JiraIssue, JiraProject,
        JiraProjectVersion, JiraUser, JiraWorklog,
    };
    use crate::test_support::failing_io::assert_every_write_failure_propagates;

    // ── ContentFormat ──────────────────────────────────────────────

    #[test]
    fn default_is_jfm() {
        let format = ContentFormat::default();
        assert!(matches!(format, ContentFormat::Jfm));
    }

    #[test]
    fn jfm_variant() {
        let format = ContentFormat::Jfm;
        assert!(matches!(format, ContentFormat::Jfm));
    }

    #[test]
    fn adf_variant() {
        let format = ContentFormat::Adf;
        assert!(matches!(format, ContentFormat::Adf));
    }

    #[test]
    fn debug_format() {
        assert_eq!(format!("{:?}", ContentFormat::Jfm), "Jfm");
        assert_eq!(format!("{:?}", ContentFormat::Adf), "Adf");
    }

    #[test]
    fn clone() {
        let format = ContentFormat::Adf;
        let cloned = format;
        assert!(matches!(cloned, ContentFormat::Adf));
    }

    // ── sample data helpers ────────────────────────────────────────

    fn sample_board(id: u64, name: &str) -> AgileBoard {
        AgileBoard {
            id,
            name: name.to_string(),
            board_type: "scrum".to_string(),
            project_key: None,
            project_id: None,
        }
    }

    fn sample_sprint(id: u64, name: &str) -> AgileSprint {
        AgileSprint {
            id,
            name: name.to_string(),
            state: "active".to_string(),
            goal: None,
            start_date: None,
            end_date: None,
            complete_date: None,
            origin_board_id: None,
        }
    }

    fn sample_issue(key: &str) -> JiraIssue {
        JiraIssue {
            parent: None,
            key: key.to_string(),
            summary: "s".to_string(),
            description_adf: None,
            status: None,
            issue_type: None,
            assignee: None,
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: None,
            labels: vec![],
            custom_fields: vec![],
        }
    }

    fn sample_project(key: &str) -> JiraProject {
        JiraProject {
            key: key.to_string(),
            id: "1".to_string(),
            name: "Project".to_string(),
            project_type: None,
            lead: None,
        }
    }

    fn sample_project_version(id: &str, name: &str) -> JiraProjectVersion {
        JiraProjectVersion {
            id: id.to_string(),
            name: name.to_string(),
            description: None,
            project_key: "PROJ".to_string(),
            released: false,
            archived: false,
            release_date: None,
            start_date: None,
        }
    }

    fn sample_user(name: &str) -> JiraUser {
        JiraUser {
            account_id: name.to_string(),
            name: None,
            key: None,
            display_name: name.to_string(),
            email_address: None,
        }
    }

    fn sample_worklog(id: &str) -> JiraWorklog {
        JiraWorklog {
            id: id.to_string(),
            author: "alice".to_string(),
            author_account_id: None,
            time_spent: "1h".to_string(),
            time_spent_seconds: 3600,
            started: "2025-01-01T00:00:00Z".to_string(),
            comment: None,
            comment_unrendered: None,
            visibility: None,
        }
    }

    fn sample_confluence_result(id: &str) -> ConfluenceSearchResult {
        ConfluenceSearchResult {
            id: id.to_string(),
            title: "Title".to_string(),
            space_key: "ENG".to_string(),
            content_type: "page".to_string(),
            ..ConfluenceSearchResult::default()
        }
    }

    fn sample_confluence_user(id: &str) -> ConfluenceUserSearchResult {
        ConfluenceUserSearchResult {
            account_id: Some(id.to_string()),
            display_name: "Name".to_string(),
            email: None,
        }
    }

    fn sample_comment(id: &str, _body: &str) -> JiraComment {
        JiraComment {
            id: id.to_string(),
            author: "alice".to_string(),
            author_account_id: None,
            created: "2025-01-01T00:00:00Z".to_string(),
            body_adf: None,
            updated: None,
            visibility: None,
            jsd_public: None,
        }
    }

    // ── wrapper type JsonlSerialize impls ──────────────────────────

    fn jsonl_string<T: JsonlSerialize>(value: &T) -> String {
        let mut buf = Vec::new();
        value.write_jsonl(&mut buf).unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn vec_of_refs_jsonl() {
        let comment = sample_comment("c1", "hello");
        let comments = vec![&comment];
        let mut buf = Vec::new();
        comments.write_jsonl(&mut buf).unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert!(out.starts_with('{'));
        assert!(out.ends_with('\n'));
        assert_eq!(out.lines().count(), 1);
    }

    #[test]
    fn agile_board_list_jsonl() {
        let list = AgileBoardList {
            boards: vec![sample_board(1, "B1"), sample_board(2, "B2")],
            total: 2,
            has_more: false,
        };
        let out = jsonl_string(&list);
        assert_eq!(out.lines().count(), 2);
        assert!(out.contains("\"id\":1"));
        assert!(out.contains("\"id\":2"));
    }

    #[test]
    fn agile_board_list_jsonl_empty() {
        let list = AgileBoardList {
            boards: vec![],
            total: 0,
            has_more: false,
        };
        assert_eq!(jsonl_string(&list), "");
    }

    #[test]
    fn agile_sprint_list_jsonl() {
        let list = AgileSprintList {
            sprints: vec![sample_sprint(1, "Sprint 1")],
            total: 1,
            has_more: false,
        };
        let out = jsonl_string(&list);
        assert_eq!(out.lines().count(), 1);
        assert!(out.contains("\"id\":1"));
    }

    #[test]
    fn agile_board_config_jsonl_single_line() {
        let config = AgileBoardConfig {
            id: 3,
            name: "Team board".into(),
            board_type: Some("scrum".into()),
            location: None,
            filter_id: Some("10002".into()),
            sub_query: None,
            columns: vec![],
            constraint_type: None,
            estimation: None,
            rank_field_id: Some(10019),
        };
        let out = jsonl_string(&config);
        assert_eq!(out.lines().count(), 1);
        let json: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(json["id"], 3);
        assert_eq!(json["rank_field_id"], 10019);
    }

    #[test]
    fn agile_sprint_jsonl_single_line() {
        let out = jsonl_string(&sample_sprint(37, "Sprint 37"));
        assert_eq!(out.lines().count(), 1);
        let json: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(json["id"], 37);
        assert_eq!(json["name"], "Sprint 37");
    }

    #[test]
    fn jira_search_result_jsonl() {
        let result = JiraSearchResult {
            issues: vec![sample_issue("A-1"), sample_issue("A-2")],
            total: 2,
            has_more: false,
        };
        let out = jsonl_string(&result);
        assert_eq!(out.lines().count(), 2);
        assert!(out.contains("\"key\":\"A-1\""));
        assert!(out.contains("\"key\":\"A-2\""));
    }

    #[test]
    fn jira_project_list_jsonl() {
        let list = JiraProjectList {
            projects: vec![sample_project("P")],
            total: 1,
            has_more: false,
        };
        let out = jsonl_string(&list);
        assert_eq!(out.lines().count(), 1);
        assert!(out.contains("\"key\":\"P\""));
    }

    #[test]
    fn jira_project_version_list_jsonl() {
        let list = JiraProjectVersionList {
            versions: vec![
                sample_project_version("10", "1.0.0"),
                sample_project_version("11", "1.1.0"),
            ],
            total: 2,
        };
        let out = jsonl_string(&list);
        assert_eq!(out.lines().count(), 2);
        assert!(out.contains("\"id\":\"10\""));
        assert!(out.contains("\"id\":\"11\""));
    }

    #[test]
    fn jira_watcher_list_jsonl() {
        let list = JiraWatcherList {
            watchers: vec![sample_user("alice"), sample_user("bob")],
            watch_count: 2,
        };
        let out = jsonl_string(&list);
        assert_eq!(out.lines().count(), 2);
    }

    #[test]
    fn jira_votes_jsonl_is_one_line() {
        let votes = JiraVotes {
            votes: 3,
            has_voted: true,
            voters: vec![sample_user("alice"), sample_user("bob")],
        };
        let out = jsonl_string(&votes);
        assert_eq!(out.lines().count(), 1);
        assert!(out.contains("\"votes\":3"), "{out}");
        assert!(out.contains("\"has_voted\":true"), "{out}");
    }

    #[test]
    fn jira_worklog_list_jsonl() {
        let list = JiraWorklogList {
            worklogs: vec![sample_worklog("w1")],
            total: 1,
        };
        let out = jsonl_string(&list);
        assert_eq!(out.lines().count(), 1);
        assert!(out.contains("\"id\":\"w1\""));
    }

    #[test]
    fn jira_timesheet_jsonl() {
        use crate::atlassian::jira_timesheet::TimesheetEntry;

        let sheet = JiraTimesheet {
            from: "2026-04-01".into(),
            to: "2026-04-07".into(),
            time_zone: "UTC".into(),
            user: None,
            jql: "worklogDate >= \"2026-03-31\"".into(),
            total_seconds: 3600,
            total_time_spent: "1h".into(),
            entry_count: 1,
            issue_count: 1,
            issues_scanned: 1,
            has_more: false,
            by_issue: vec![],
            by_date: vec![],
            by_author: vec![],
            entries: vec![TimesheetEntry {
                date: "2026-04-02".into(),
                started: "2026-04-02T09:00:00.000+0000".into(),
                issue_key: "PROJ-1".into(),
                issue_summary: "Fix login".into(),
                worklog_id: "100".into(),
                author: "Alice".into(),
                author_account_id: Some("acct-1".into()),
                time_spent: "1h".into(),
                time_spent_seconds: 3600,
                comment: None,
                comment_unrendered: None,
                visibility: None,
            }],
        };
        let out = jsonl_string(&sheet);
        assert_eq!(out.lines().count(), 1);
        assert!(out.contains("\"worklog_id\":\"100\""));
        assert!(out.contains("\"issue_key\":\"PROJ-1\""));
    }

    #[test]
    fn confluence_search_results_jsonl() {
        let list = ConfluenceSearchResults {
            results: vec![sample_confluence_result("r1")],
            total: 1,
            has_more: false,
            total_size: Some(1),
        };
        let out = jsonl_string(&list);
        assert_eq!(out.lines().count(), 1);
        assert!(out.contains("\"id\":\"r1\""));
        assert!(out.contains("\"type\":\"page\""));
    }

    #[test]
    fn confluence_user_search_results_jsonl() {
        let list = ConfluenceUserSearchResults {
            users: vec![sample_confluence_user("u1")],
            total: 1,
        };
        let out = jsonl_string(&list);
        assert_eq!(out.lines().count(), 1);
        assert!(out.contains("\"accountId\":\"u1\"") || out.contains("\"account_id\":\"u1\""));
    }

    #[test]
    fn confluence_attachment_page_jsonl() {
        use crate::atlassian::confluence_types::{ConfluenceAttachment, ConfluenceAttachmentPage};
        let page = ConfluenceAttachmentPage {
            results: vec![
                ConfluenceAttachment {
                    id: "a1".to_string(),
                    title: "one.png".to_string(),
                    media_type: Some("image/png".to_string()),
                    file_size: Some(100),
                    download_url: None,
                    version: None,
                    page_id: None,
                    file_id: None,
                },
                ConfluenceAttachment {
                    id: "a2".to_string(),
                    title: "two.pdf".to_string(),
                    media_type: None,
                    file_size: None,
                    download_url: None,
                    version: None,
                    page_id: None,
                    file_id: None,
                },
            ],
            next_cursor: Some("NEXT".to_string()),
        };
        let out = jsonl_string(&page);
        assert_eq!(out.lines().count(), 2);
        assert!(out.contains("\"id\":\"a1\""));
        assert!(out.contains("\"id\":\"a2\""));
    }

    #[test]
    fn confluence_attachment_page_jsonl_empty() {
        use crate::atlassian::confluence_types::ConfluenceAttachmentPage;
        let page = ConfluenceAttachmentPage {
            results: vec![],
            next_cursor: None,
        };
        assert_eq!(jsonl_string(&page), "");
    }

    #[test]
    fn confluence_space_page_jsonl() {
        use crate::atlassian::confluence_types::{ConfluenceSpace, ConfluenceSpacePage};
        let page = ConfluenceSpacePage {
            results: vec![
                ConfluenceSpace {
                    id: "100".to_string(),
                    key: "ENG".to_string(),
                    name: "Engineering".to_string(),
                    type_: "global".to_string(),
                    status: "current".to_string(),
                    homepage_id: Some("200".to_string()),
                },
                ConfluenceSpace {
                    id: "101".to_string(),
                    key: "OPS".to_string(),
                    name: "Operations".to_string(),
                    type_: "global".to_string(),
                    status: "archived".to_string(),
                    homepage_id: None,
                },
            ],
            next_cursor: Some("NEXT".to_string()),
        };
        let out = jsonl_string(&page);
        assert_eq!(out.lines().count(), 2);
        assert!(out.contains("\"id\":\"100\""));
        assert!(out.contains("\"key\":\"ENG\""));
        assert!(out.contains("\"homepageId\":\"200\""));
    }

    #[test]
    fn blog_post_summary_page_jsonl_one_line_per_post() {
        use crate::atlassian::confluence_types::BlogPostSummary;
        let post = |id: &str| BlogPostSummary {
            id: id.to_string(),
            title: format!("Post {id}"),
            status: "current".to_string(),
            space_id: Some("98765".to_string()),
            space_key: None,
            author_id: None,
            created_at: None,
        };
        let page = BlogPostSummaryPage {
            results: vec![post("1"), post("2")],
            next_cursor: Some("NEXT".to_string()),
        };
        let out = jsonl_string(&page);
        assert_eq!(out.lines().count(), 2);
        assert!(out.lines().next().unwrap().contains("\"id\":\"1\""));
        assert!(!out.contains("NEXT"));
    }

    #[test]
    fn confluence_space_page_jsonl_empty() {
        use crate::atlassian::confluence_types::ConfluenceSpacePage;
        let page = ConfluenceSpacePage {
            results: vec![],
            next_cursor: None,
        };
        assert_eq!(jsonl_string(&page), "");
    }

    #[test]
    fn confluence_template_page_jsonl() {
        use crate::atlassian::confluence_template::{ConfluenceTemplate, ConfluenceTemplatePage};
        let template = |id: &str| ConfluenceTemplate {
            id: id.to_string(),
            name: "T".to_string(),
            description: String::new(),
            template_type: "page".to_string(),
            space_key: None,
            labels: vec![],
        };
        let page = ConfluenceTemplatePage {
            results: vec![template("1"), template("2")],
            next_cursor: Some("2".to_string()),
        };
        let out = jsonl_string(&page);
        assert_eq!(out.lines().count(), 2);
        assert!(out.starts_with("{\"id\":\"1\""), "{out}");
        let single = jsonl_string(&template("9"));
        assert_eq!(single.lines().count(), 1);
        assert!(single.starts_with("{\"id\":\"9\""), "{single}");
    }

    #[test]
    fn jira_user_search_results_jsonl() {
        use crate::atlassian::jira_types::{JiraUserSearchResult, JiraUserSearchResults};
        let list = JiraUserSearchResults {
            users: vec![
                JiraUserSearchResult {
                    account_id: "u1".to_string(),
                    name: None,
                    key: None,
                    display_name: Some("Alice".to_string()),
                    email_address: Some("alice@example.com".to_string()),
                    active: true,
                    account_type: Some("atlassian".to_string()),
                },
                JiraUserSearchResult {
                    account_id: "u2".to_string(),
                    name: None,
                    key: None,
                    display_name: None,
                    email_address: None,
                    active: false,
                    account_type: None,
                },
            ],
            count: 2,
        };
        let out = jsonl_string(&list);
        assert_eq!(out.lines().count(), 2);
        assert!(out.contains("\"account_id\":\"u1\""));
        assert!(out.contains("\"account_id\":\"u2\""));
    }

    #[test]
    fn jira_user_get_results_jsonl() {
        use crate::atlassian::jira_types::{JiraUserGetResults, JiraUserRecord};
        let list = JiraUserGetResults {
            users: vec![
                JiraUserRecord {
                    account_id: "u1".to_string(),
                    name: None,
                    key: None,
                    display_name: Some("Alice".to_string()),
                    email_address: Some("alice@example.com".to_string()),
                    active: Some(true),
                    account_type: Some("atlassian".to_string()),
                    error: None,
                },
                JiraUserRecord {
                    account_id: "bad".to_string(),
                    name: None,
                    key: None,
                    display_name: None,
                    email_address: None,
                    active: None,
                    account_type: None,
                    error: Some("HTTP 404".to_string()),
                },
            ],
        };
        let out = jsonl_string(&list);
        assert_eq!(out.lines().count(), 2);
        assert!(out.contains("\"account_id\":\"u1\""));
        assert!(out.contains("\"error\":\"HTTP 404\""));
    }

    #[test]
    fn confluence_user_get_results_jsonl() {
        use crate::atlassian::confluence_types::{ConfluenceUserGetResults, ConfluenceUserRecord};
        let list = ConfluenceUserGetResults {
            users: vec![ConfluenceUserRecord {
                account_id: "abc".to_string(),
                name: None,
                key: None,
                display_name: Some("Alice".to_string()),
                email: Some("a@x.com".to_string()),
                account_type: Some("atlassian".to_string()),
                active: None,
                error: None,
            }],
        };
        let out = jsonl_string(&list);
        assert_eq!(out.lines().count(), 1);
        assert!(out.contains("\"account_id\":\"abc\""));
    }

    #[test]
    fn jira_dev_status_jsonl_single_line() {
        let status = JiraDevStatus {
            pull_requests: vec![],
            branches: vec![],
            repositories: vec![],
        };
        let out = jsonl_string(&status);
        assert_eq!(out.lines().count(), 1);
    }

    #[test]
    fn jira_dev_status_summary_jsonl_single_line() {
        let summary = JiraDevStatusSummary {
            pullrequest: JiraDevStatusCount {
                count: 0,
                providers: vec![],
            },
            branch: JiraDevStatusCount {
                count: 0,
                providers: vec![],
            },
            repository: JiraDevStatusCount {
                count: 0,
                providers: vec![],
            },
        };
        let out = jsonl_string(&summary);
        assert_eq!(out.lines().count(), 1);
    }

    // ── write_listing over wrapper types ───────────────────────────

    /// What `write_listing` serializes `data` as.
    fn serialized<T: Serialize + JsonlSerialize>(data: &T, format: &OutputFormat) -> String {
        let mut buf = Vec::new();
        write_listing(data, format, &mut buf, Listing::default).unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn write_listing_jsonl_wrapper() {
        let list = AgileBoardList {
            boards: vec![sample_board(1, "b1"), sample_board(2, "b2")],
            total: 2,
            has_more: false,
        };
        let out = serialized(&list, &OutputFormat::Jsonl);
        assert_eq!(out.lines().count(), 2);
        assert!(out.contains("\"id\":1"));
        assert!(out.contains("\"id\":2"));
    }

    #[test]
    fn write_listing_json_wrapper_includes_total_field() {
        let list = AgileBoardList {
            boards: vec![sample_board(1, "b1")],
            total: 42,
            has_more: false,
        };
        assert!(serialized(&list, &OutputFormat::Json).contains("\"total\": 42"));
    }

    #[test]
    fn write_listing_yaml_wrapper_includes_total_field() {
        let list = AgileBoardList {
            boards: vec![],
            total: 0,
            has_more: false,
        };
        assert!(serialized(&list, &OutputFormat::Yaml).contains("total: 0"));
    }
}
