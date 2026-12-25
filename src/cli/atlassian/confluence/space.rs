//! CLI commands for Confluence space operations.

use std::io::{self, BufRead, Write};

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

use crate::atlassian::confluence_api::{
    ConfluenceApi, NewSpace, SpaceUpdateInput, SpaceUpdatePlan, SPACE_DELETE_CONSEQUENCES,
};
use crate::atlassian::confluence_types::{
    ConfluenceSpaceDetails, ConfluenceSpaceOperation, ConfluenceSpacePage, PageSummaryPage,
    SavedSpace,
};
use crate::cli::atlassian::confluence::copy::WaitPolicy;
use crate::cli::atlassian::format::{
    print_listing, write_listing, Cell, Column, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_writeln};

/// Lists, reads, creates, updates and deletes Confluence spaces, and lists their pages.
#[derive(Parser)]
pub struct SpaceCommand {
    /// The space subcommand to execute.
    #[command(subcommand)]
    pub command: SpaceSubcommands,
}

/// Space subcommands.
#[derive(Subcommand)]
pub enum SpaceSubcommands {
    /// Lists Confluence spaces (mirrors the `confluence_space_list` MCP tool).
    List(ListCommand),
    /// Shows one Confluence space with its description, labels and the
    /// operations you may perform there (mirrors the `confluence_space_get`
    /// MCP tool).
    Get(GetCommand),
    /// Enumerates pages within a Confluence space (mirrors the `confluence_space_pages` MCP tool).
    Pages(PagesCommand),
    /// Creates a Confluence space (mirrors the `confluence_space_create` MCP tool).
    ///
    /// Keys use 1-255 ASCII letters and digits (e.g. `ENG`), and names allow at
    /// most 200 characters. `--private` creates a space visible only to you;
    /// without it Confluence applies the site's default space permissions.
    ///
    /// Confluence Cloud only.
    Create(CreateCommand),
    /// Updates a Confluence space's name, description or homepage (mirrors the `confluence_space_update` MCP tool).
    ///
    /// Reads the space first so any field you omit keeps its current value, and
    /// checks that a new `--homepage` is a published page in that space. Pass
    /// `--description ""` to clear an existing description. No request is sent
    /// when the space already holds the requested values, unless
    /// `--allow-unchanged` is given.
    ///
    /// Confluence Cloud only.
    Update(UpdateCommand),
    /// Permanently deletes a Confluence space (mirrors the `confluence_space_delete` MCP tool).
    ///
    /// Confluence deletes a space permanently without sending it to the trash:
    /// every page, blog post, folder, comment and attachment in it is lost and
    /// cannot be restored. The command reads the space first, asks for
    /// confirmation unless `--force` is given, rechecks the space after `y`,
    /// and waits for the Confluence long-running deletion task unless
    /// `--no-wait` is given. An all-digit `<SPACE>` is looked up as a space ID
    /// first (falling back to a key only if no space has that ID), so run
    /// `--dry-run` first before passing `--force` with an all-digit key.
    ///
    /// Confluence Cloud only.
    Delete(DeleteCommand),
}

impl SpaceCommand {
    /// Executes the space command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            SpaceSubcommands::List(cmd) => cmd.execute().await,
            SpaceSubcommands::Get(cmd) => cmd.execute().await,
            SpaceSubcommands::Pages(cmd) => cmd.execute().await,
            SpaceSubcommands::Create(cmd) => cmd.execute().await,
            SpaceSubcommands::Update(cmd) => cmd.execute().await,
            SpaceSubcommands::Delete(cmd) => cmd.execute().await,
        }
    }
}

/// Lists Confluence spaces.
#[derive(Parser)]
pub struct ListCommand {
    /// Filter to specific space keys. Combined with `--type`/`--status` as AND.
    /// Also takes a URL in the space.
    // Split by `execute`, not by clap, so that the parser sees where a comma
    // stands in a URL.
    #[arg(long, value_parser = pasted_url::space_keys)]
    pub keys: Vec<String>,

    /// Filter by space type. Common values: `global`, `personal`,
    /// `collaboration`, `knowledge_base`, `onboarding`. Passed through to
    /// Confluence verbatim — Atlassian adds template-derived types over time,
    /// so any string the server accepts is accepted here.
    #[arg(long)]
    pub r#type: Option<String>,

    /// Filter by space status. Common values: `current`, `archived`. Passed
    /// through to Confluence verbatim.
    #[arg(long)]
    pub status: Option<String>,

    /// Pagination cursor (returned as `next_cursor` from a previous call).
    #[arg(long)]
    pub cursor: Option<String>,

    /// Maximum number of spaces to return per page (1-250), 0 for every space.
    #[arg(long, default_value_t = 25)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Executes the list command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let keys_refs = split_keys(&self.keys);
        run_list(
            &api,
            &keys_refs,
            self.r#type.as_deref(),
            self.status.as_deref(),
            self.cursor.as_deref(),
            self.limit,
            &self.output,
        )
        .await
    }
}

/// The keys of the `--keys` arguments given, each of which may list several
/// with commas.
fn split_keys(args: &[String]) -> Vec<&str> {
    args.iter().flat_map(|arg| arg.split(',')).collect()
}

/// Fetches and displays a page of spaces.
async fn run_list(
    api: &ConfluenceApi,
    keys: &[&str],
    type_: Option<&str>,
    status: Option<&str>,
    cursor: Option<&str>,
    limit: u32,
    output: &OutputFormat,
) -> Result<()> {
    let page = api.list_spaces(keys, type_, status, cursor, limit).await?;
    display_spaces(&page, output)
}

/// Formats and displays spaces in the requested output format.
fn display_spaces(page: &ConfluenceSpacePage, output: &OutputFormat) -> Result<()> {
    print_listing(page, output, || spaces_listing(page))
}

/// A page of spaces as a listing.
fn spaces_listing(page: &ConfluenceSpacePage) -> Listing {
    let columns = [
        Column::new("ID"),
        Column::new("KEY"),
        Column::new("NAME"),
        Column::new("TYPE"),
        Column::new("STATUS"),
        Column::new("HOMEPAGE"),
    ];
    let rows = page.results.iter().map(|s| {
        vec![
            Cell::new(&s.id),
            Cell::new(&s.key),
            Cell::new(&s.name),
            Cell::new(&s.type_),
            Cell::new(&s.status),
            Cell::optional(s.homepage_id.as_deref()),
        ]
    });
    let next = page.next_cursor.as_ref();
    Listing::new(Table::new(columns).rows(rows))
        .empty_text("No spaces found.")
        .maybe_note(next.map(|cursor| format!("Next page: --cursor {cursor}")))
}

/// Shows one Confluence space in detail.
#[derive(Parser)]
pub struct GetCommand {
    /// Space key (e.g. `ENG`) or space ID (all digits). Also takes a URL in the space.
    #[arg(value_parser = pasted_url::space_key)]
    pub space: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl GetCommand {
    /// Executes the get command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut out = std::io::stdout();
        run_get(&api, &self.space, &self.output, &mut out).await
    }
}

/// Fetches one space and writes it in the requested output format.
async fn run_get(
    api: &ConfluenceApi,
    space: &str,
    output: &OutputFormat,
    out: &mut (dyn std::io::Write + Send),
) -> Result<()> {
    let details = api.get_space(space).await?;
    write_listing(&details, output, out, || space_listing(&details))
}

/// A space: [`space_text`] in `table`, and in `csv` and `plain` a row per
/// field, and one per target of the permitted operations.
fn space_listing(d: &ConfluenceSpaceDetails) -> Listing {
    let labels: Vec<&str> = d.labels.iter().map(|l| l.name.as_str()).collect();
    let mut table =
        Table::fields(space_fields(d).map(|(name, value)| (name, Cell::optional(value))));
    let labels = (!labels.is_empty()).then(|| labels.join(", "));
    table.push(vec!["Labels".into(), Cell::optional(labels)]);
    table.push(vec![
        "Description".into(),
        Cell::optional(d.description.as_deref()),
    ]);
    for (target, operations) in d.operations.iter().flat_map(|o| group_operations(o)) {
        table.push(vec![
            format!("Permitted operations on {target}").into(),
            operations.join(", ").into(),
        ]);
    }
    Listing::new(table).text(space_text(d))
}

/// The single-valued fields of a space, in the order shown.
fn space_fields(d: &ConfluenceSpaceDetails) -> [(&'static str, Option<&str>); 8] {
    let s = &d.space;
    [
        ("ID", Some(s.id.as_str())),
        ("Key", Some(s.key.as_str())),
        ("Name", Some(s.name.as_str())),
        ("Type", Some(s.type_.as_str())),
        ("Status", Some(s.status.as_str())),
        ("Homepage", s.homepage_id.as_deref()),
        ("Created", d.created_at.as_deref()),
        ("Author", d.author_id.as_deref()),
    ]
}

/// A space as labelled lines, with its operations grouped by what they act on.
fn space_text(d: &ConfluenceSpaceDetails) -> String {
    let labels: Vec<&str> = d.labels.iter().map(|l| l.name.as_str()).collect();
    let mut text = String::new();
    for (name, value) in space_fields(d) {
        let value = terminal::line(value.unwrap_or("-"));
        text.push_str(&format!("{:<13}{value}\n", format!("{name}:")));
    }
    let labels = if labels.is_empty() {
        "-".to_string()
    } else {
        terminal::line(&labels.join(", "))
    };
    text.push_str(&format!("{:<13}{labels}\n", "Labels:"));
    // A description of several lines keeps them under its first.
    // Sanitised first, since that makes a lone CR a line break too.
    let description = terminal::block(d.description.as_deref().unwrap_or("-"));
    let description = description
        .lines()
        .collect::<Vec<_>>()
        .join(&format!("\n{:13}", ""));
    text.push_str(&format!("{:<13}{description}\n", "Description:"));
    // Server and Data Center report no operations: say nothing rather than
    // seem to permit none.
    let Some(operations) = &d.operations else {
        return text;
    };
    text.push_str("Permitted operations:\n");
    let groups = group_operations(operations);
    if groups.is_empty() {
        text.push_str("  -\n");
    }
    let width = groups.iter().map(|(t, _)| t.len()).max().unwrap_or(0);
    for (target, operations) in groups {
        text.push_str(&format!("  {target:<width$}  {}\n", operations.join(", ")));
    }
    text
}

/// Groups operations by target type, keeping the order Confluence gave both
/// the targets and the operations in.
fn group_operations(operations: &[ConfluenceSpaceOperation]) -> Vec<(&str, Vec<&str>)> {
    let mut groups: Vec<(&str, Vec<&str>)> = Vec::new();
    for op in operations {
        let target = op.target_type.as_str();
        match groups.iter_mut().find(|(t, _)| *t == target) {
            Some((_, ops)) => ops.push(&op.operation),
            None => groups.push((target, vec![&op.operation])),
        }
    }
    groups
}

/// Enumerates pages within a Confluence space.
#[derive(Parser)]
pub struct PagesCommand {
    /// Space key whose pages to enumerate (e.g. `ENG`). Also takes a URL in the space.
    #[arg(value_parser = pasted_url::space_key)]
    pub key: String,

    /// Filter by page status: `current`, `archived`, `trashed` or `deleted`.
    /// Passed through to the Confluence Cloud API, which cannot list drafts.
    /// Confluence Server/Data Center list only current pages, and refuse any
    /// other status.
    #[arg(long)]
    pub status: Option<String>,

    /// Sort order. Common values: `id`, `-id`, `title`, `-title`,
    /// `created-date`, `-created-date`, `modified-date`, `-modified-date`.
    /// Passed through to the Confluence Cloud API verbatim. Confluence
    /// Server/Data Center cannot sort, and refuse it.
    // `allow_hyphen_values` keeps clap from misreading descending values like
    // `-created-date` as a short flag.
    #[arg(long, allow_hyphen_values = true)]
    pub sort: Option<String>,

    /// Pagination cursor (returned as `next_cursor` from a previous call).
    #[arg(long)]
    pub cursor: Option<String>,

    /// Maximum number of pages to return per response (1-250), 0 for every
    /// page.
    #[arg(long, default_value_t = 25)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl PagesCommand {
    /// Executes the pages command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        run_pages(
            &api,
            &self.key,
            self.status.as_deref(),
            self.sort.as_deref(),
            self.cursor.as_deref(),
            self.limit,
            &self.output,
        )
        .await
    }
}

/// Lists the pages of the space with key `key` and displays one page of
/// summary records.
async fn run_pages(
    api: &ConfluenceApi,
    key: &str,
    status: Option<&str>,
    sort: Option<&str>,
    cursor: Option<&str>,
    limit: u32,
    output: &OutputFormat,
) -> Result<()> {
    let page = api
        .list_space_pages_by_key(key, status, sort, cursor, limit)
        .await?;
    display_pages(&page, output)
}

/// Formats and displays page summaries in the requested output format.
fn display_pages(page: &PageSummaryPage, output: &OutputFormat) -> Result<()> {
    print_listing(page, output, || pages_listing(page))
}

/// A page of page summaries as a listing.
fn pages_listing(page: &PageSummaryPage) -> Listing {
    let columns = [
        Column::new("ID"),
        Column::new("STATUS"),
        Column::new("PARENT"),
        Column::new("AUTHOR"),
        Column::new("CREATED").min_width(7),
        Column::new("TITLE"),
    ];
    let rows = page.results.iter().map(|p| {
        vec![
            Cell::new(&p.id),
            Cell::new(&p.status),
            Cell::optional(p.parent_id.as_deref()),
            Cell::optional(p.author_id.as_deref()),
            Cell::optional(p.created_at.as_deref()),
            Cell::new(&p.title),
        ]
    });
    let next = page.next_cursor.as_ref();
    Listing::new(Table::new(columns).rows(rows))
        .empty_text("No pages found.")
        .maybe_note(next.map(|cursor| format!("Next page: --cursor {cursor}")))
}

/// Creates a Confluence space.
#[derive(Parser)]
pub struct CreateCommand {
    /// Key for the new space: 1-255 ASCII letters and digits (e.g. `ENG`).
    #[arg(long)]
    pub key: String,

    /// Display name for the new space (at most 200 characters).
    #[arg(long)]
    pub name: String,

    /// Plain-text description for the new space.
    #[arg(long)]
    pub description: Option<String>,

    /// Creates a private space visible only to you.
    #[arg(long)]
    pub private: bool,

    /// Validates the key and name, checks that no visible space uses the key,
    /// and prints the request without creating the space.
    #[arg(long)]
    pub dry_run: bool,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl CreateCommand {
    /// Executes the create command.
    pub async fn execute(self) -> Result<()> {
        NewSpace::validate_input(&self.key, &self.name)?;
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut out = io::stdout();
        self.run_with_io(&api, &mut out).await
    }

    /// Validates and creates the space, or prints the dry-run preview.
    pub(crate) async fn run_with_io(
        &self,
        api: &ConfluenceApi,
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let new = api
            .check_new_space(
                &self.key,
                &self.name,
                self.description.as_deref(),
                self.private,
            )
            .await?;
        if self.dry_run {
            return write_create_dry_run(&new, writer);
        }
        let saved = api.create_space(&new).await?;
        write_listing(&saved, &self.output, writer, || saved_space_listing(&saved))
    }
}

/// Writes what a space create would send.
fn write_create_dry_run(new: &NewSpace, writer: &mut (dyn Write + Send)) -> Result<()> {
    let visibility = if new.private {
        "private (creator only)"
    } else {
        "site default permissions"
    };
    let description = terminal::line(new.description.as_deref().unwrap_or("-"));
    let body = terminal::json(&serde_json::to_string_pretty(&new.body())?);
    let lines = [
        "Dry run — would create space:".to_string(),
        format!("  Key:          {}", terminal::line(&new.key)),
        format!("  Name:         {}", terminal::line(&new.name)),
        format!("  Visibility:   {visibility}"),
        format!("  Description:  {description}"),
        String::new(),
        format!("POST {}", NewSpace::PATH),
        body,
    ];
    safe_writeln!(writer, "{}", lines.join("\n"))?;
    Ok(())
}

/// Updates a Confluence space's name, description or homepage.
#[derive(Parser)]
pub struct UpdateCommand {
    /// Space key (e.g. `ENG`) or space ID (all digits). Also takes a URL in the space.
    #[arg(value_parser = pasted_url::space_key)]
    pub space: String,

    /// New display name for the space (at most 200 characters).
    #[arg(long)]
    pub name: Option<String>,

    /// New plain-text description for the space; pass `""` to clear it.
    #[arg(long)]
    pub description: Option<String>,

    /// ID of a published page in the space to set as its homepage. Also takes its URL.
    #[arg(long, value_name = "PAGE_ID", value_parser = pasted_url::page_id)]
    pub homepage: Option<String>,

    /// Sends the update even when the space already has the requested name,
    /// description and homepage.
    #[arg(long)]
    pub allow_unchanged: bool,

    /// Reads the space, validates any new homepage, and prints the request
    /// without updating the space.
    #[arg(long)]
    pub dry_run: bool,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl UpdateCommand {
    /// Builds the [`SpaceUpdateInput`] from the command's flags.
    fn input(&self) -> SpaceUpdateInput {
        SpaceUpdateInput {
            name: self.name.clone(),
            description: self.description.clone(),
            homepage_id: self.homepage.clone(),
        }
    }

    /// Executes the update command.
    pub async fn execute(self) -> Result<()> {
        let input = self.input();
        input.validate()?;
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut out = io::stdout();
        self.run_with_io(&api, &mut out).await
    }

    /// Plans and sends the space update, or prints the dry-run preview.
    pub(crate) async fn run_with_io(
        &self,
        api: &ConfluenceApi,
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let input = self.input();
        input.validate()?;
        let plan = api
            .plan_space_update(&self.space, &input, self.allow_unchanged)
            .await?;
        if self.dry_run {
            return write_update_dry_run(&plan, writer);
        }
        if plan.unchanged {
            safe_writeln!(writer, "{}", terminal::line(&plan.unchanged_message()))?;
            return Ok(());
        }
        let saved = api.send_space_update(&plan).await?;
        write_listing(&saved, &self.output, writer, || saved_space_listing(&saved))
    }
}

/// Writes what a space update would send.
fn write_update_dry_run(plan: &SpaceUpdatePlan, writer: &mut (dyn Write + Send)) -> Result<()> {
    if plan.unchanged {
        safe_writeln!(
            writer,
            "{}",
            terminal::line(&plan.dry_run_unchanged_message())
        )?;
        return Ok(());
    }
    let body = terminal::json(&serde_json::to_string_pretty(&plan.body())?);
    let homepage = terminal::line(plan.merged.space.homepage_id.as_deref().unwrap_or("-"));
    let description = terminal::line(plan.merged.description.as_deref().unwrap_or("-"));
    let lines = [
        format!(
            "Dry run — would update space {} (ID {}):",
            terminal::line(&plan.current.space.key),
            terminal::line(&plan.current.space.id)
        ),
        format!(
            "  Name:         {}",
            terminal::line(&plan.merged.space.name)
        ),
        format!("  Homepage:     {homepage}"),
        format!("  Description:  {description}"),
        String::new(),
        format!("PUT {}", plan.path()?),
        body,
    ];
    safe_writeln!(writer, "{}", lines.join("\n"))?;
    Ok(())
}

/// Formats a [`SavedSpace`] across `table`, `csv` and `plain`.
fn saved_space_listing(s: &SavedSpace) -> Listing {
    let fields = saved_space_fields(s);
    let mut table = Table::fields(fields.map(|(name, value)| (name, Cell::optional(value))));
    table.push(vec![
        "Description".into(),
        Cell::optional(s.description.as_deref()),
    ]);
    table.push(vec!["URL".into(), Cell::optional(s.url.as_deref())]);
    Listing::new(table).text(saved_space_text(s))
}

/// Single-valued fields of a [`SavedSpace`].
fn saved_space_fields(s: &SavedSpace) -> [(&'static str, Option<&str>); 6] {
    let space = &s.space;
    [
        ("ID", Some(space.id.as_str())),
        ("Key", Some(space.key.as_str())),
        ("Name", Some(space.name.as_str())),
        ("Type", Some(space.type_.as_str())),
        ("Status", Some(space.status.as_str())),
        ("Homepage", space.homepage_id.as_deref()),
    ]
}

/// Labelled-line view of a [`SavedSpace`] for `-o table`.
fn saved_space_text(s: &SavedSpace) -> String {
    let mut text = String::new();
    for (name, value) in saved_space_fields(s) {
        let value = terminal::line(value.unwrap_or("-"));
        text.push_str(&format!("{:<13}{value}\n", format!("{name}:")));
    }
    let description = terminal::block(s.description.as_deref().unwrap_or("-"));
    let description = description
        .lines()
        .collect::<Vec<_>>()
        .join(&format!("\n{:13}", ""));
    text.push_str(&format!("{:<13}{description}\n", "Description:"));
    let url = terminal::line(s.url.as_deref().unwrap_or("-"));
    text.push_str(&format!("{:<13}{url}\n", "URL:"));
    text
}

/// Permanently deletes a Confluence space.
#[derive(Parser)]
pub struct DeleteCommand {
    /// Space key (e.g. `ENG`) or space ID (all digits). Also takes a URL in the space.
    #[arg(value_parser = pasted_url::space_key)]
    pub space: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Reads the space and prints what would be deleted without deleting it.
    #[arg(long)]
    pub dry_run: bool,

    /// Prints the task ID instead of waiting for the deletion task to finish;
    /// check it with `jiraiya confluence long-task status`.
    #[arg(long)]
    pub no_wait: bool,
}

impl DeleteCommand {
    /// Executes the delete command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = crate::cli::confirm::stdin_reader();
        let mut writer = io::stdout();
        self.run_with_io(&api, WaitPolicy::default(), &mut reader, &mut writer)
            .await
    }

    /// Plans, confirms, rechecks and executes the space delete, waiting for the
    /// Confluence long-running task unless `--no-wait` is set.
    pub(crate) async fn run_with_io(
        &self,
        api: &ConfluenceApi,
        wait: WaitPolicy,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let mut plan = api.plan_space_delete(&self.space).await.map_err(|e| {
            if self.dry_run {
                e.context(format!("Deleting space {} would be refused", self.space))
            } else {
                e
            }
        })?;
        let named = terminal::line(&plan.named());
        let prompt = format!("Delete {named} permanently? {SPACE_DELETE_CONSEQUENCES} [y/N] ");
        let dry_run_message = format!(
            "Would delete {named} permanently. {SPACE_DELETE_CONSEQUENCES}\n\nDELETE {}",
            plan.path()?
        );
        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &prompt,
                dry_run_message: &dry_run_message,
                force: self.force,
                dry_run: self.dry_run,
            },
            reader,
            writer,
        )?;
        if outcome != GuardOutcome::Proceed {
            return Ok(());
        }
        if !self.force {
            match api.plan_space_delete(&plan.space.space.id).await {
                Ok(again) => {
                    plan.recheck(Ok(again.clone()))?;
                    plan = again;
                }
                Err(err) => plan.recheck(Err(err))?,
            }
        }
        let task_id = api.send_space_delete(&plan).await?;
        let named = terminal::line(&plan.named());
        if self.no_wait {
            safe_writeln!(
                writer,
                "Started deleting {named} permanently as Confluence task {task_id}. Check it with \
                 `jiraiya confluence long-task status {task_id}`."
            )?;
            return Ok(());
        }
        safe_writeln!(
            writer,
            "Started deleting {named} permanently as Confluence task {task_id}."
        )?;
        let task = api
            .wait_for_long_task(&task_id, wait.interval, wait.timeout)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "{e:#}. The space deletion may still be running: check it with `jiraiya \
                     confluence long-task status {task_id}`."
                )
            })?;
        if let Some(why) = api.check_space_deleted(&plan, &task, wait.interval).await {
            bail!(why);
        }
        safe_writeln!(writer, "Deleted {named} permanently.")?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::await_holding_lock)]
mod tests {
    use super::*;
    use crate::atlassian::confluence_types::ConfluenceSpace;

    fn sample_space(id: &str, key: &str, archived: bool) -> ConfluenceSpace {
        ConfluenceSpace {
            id: id.to_string(),
            key: key.to_string(),
            name: format!("{key} space"),
            type_: "global".to_string(),
            status: if archived { "archived" } else { "current" }.to_string(),
            homepage_id: Some(format!("{id}-home")),
        }
    }

    fn sample_page(items: Vec<ConfluenceSpace>, cursor: Option<&str>) -> ConfluenceSpacePage {
        ConfluenceSpacePage {
            results: items,
            next_cursor: cursor.map(str::to_string),
        }
    }

    // ── SpaceCommand variants ────────────────────────────────────────

    #[test]
    fn space_subcommands_list_variant() {
        let cmd = SpaceCommand {
            command: SpaceSubcommands::List(ListCommand {
                keys: vec![],
                r#type: None,
                status: None,
                cursor: None,
                limit: 25,
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(cmd.command, SpaceSubcommands::List(_)));
    }

    // ── display_spaces ──────────────────────────────────────────────

    #[test]
    fn display_spaces_table() {
        let page = sample_page(vec![sample_space("1", "ENG", false)], None);
        assert!(display_spaces(&page, &OutputFormat::Table).is_ok());
    }

    #[test]
    fn display_spaces_json() {
        let page = sample_page(vec![sample_space("1", "ENG", false)], None);
        assert!(display_spaces(&page, &OutputFormat::Json).is_ok());
    }

    #[test]
    fn display_spaces_yaml() {
        let page = sample_page(vec![sample_space("1", "ENG", false)], None);
        assert!(display_spaces(&page, &OutputFormat::Yaml).is_ok());
    }

    #[test]
    fn display_spaces_yamls() {
        let page = sample_page(vec![sample_space("1", "ENG", false)], None);
        assert!(display_spaces(&page, &OutputFormat::Yamls).is_ok());
    }

    #[test]
    fn display_spaces_jsonl() {
        let page = sample_page(vec![sample_space("1", "ENG", false)], None);
        assert!(display_spaces(&page, &OutputFormat::Jsonl).is_ok());
    }

    #[test]
    fn display_spaces_empty_table() {
        let page = sample_page(vec![], None);
        assert!(display_spaces(&page, &OutputFormat::Table).is_ok());
    }

    #[test]
    fn spaces_listing_orders_its_columns_and_notes_the_cursor() {
        let page = sample_page(vec![sample_space("1", "ENG", false)], Some("NEXT"));
        let listing = spaces_listing(&page);
        assert_eq!(
            listing.csv_view(),
            "\"ID\",KEY,NAME,TYPE,STATUS,HOMEPAGE\r\n1,ENG,ENG space,global,current,1-home\r\n"
        );
        assert!(listing
            .table_view()
            .ends_with("\nNext page: --cursor NEXT\n"));
    }

    #[test]
    fn spaces_listing_archived_and_missing_homepage() {
        let mut space = sample_space("2", "OPS", true);
        space.homepage_id = None;
        let page = sample_page(vec![space], None);
        assert_eq!(
            spaces_listing(&page).plain_view(),
            "2\tOPS\tOPS space\tglobal\tarchived\t\n"
        );
    }

    // ── run_list (wiremock) ─────────────────────────────────────────

    #[tokio::test]
    async fn run_list_table_output() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {
                            "id": "1", "key": "ENG", "name": "Engineering",
                            "type": "global", "status": "current", "homepageId": "h-1"
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        assert!(
            run_list(&api, &[], None, None, None, 25, &OutputFormat::Table)
                .await
                .is_ok()
        );
    }

    /// Exercises the `?` Err path on `create_client()` in
    /// `ListCommand::execute` by clearing all credential env vars before
    /// calling.
    #[tokio::test]
    async fn list_command_execute_propagates_create_client_error() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();

        let cmd = ListCommand {
            keys: vec![],
            r#type: None,
            status: None,
            cursor: None,
            limit: 25,
            output: OutputFormat::Yaml,
        };
        assert!(cmd.execute().await.is_err());
    }

    #[tokio::test]
    async fn run_list_propagates_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("boom"))
            .expect(1)
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let err = run_list(&api, &[], None, None, None, 25, &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500"));
    }

    // ── *Command::execute (env-mutex serialised) ─────────────────────

    fn set_atlassian_env(uri: &str) {
        std::env::set_var(crate::atlassian::auth::ATLASSIAN_INSTANCE_URL, uri);
        std::env::set_var(crate::atlassian::auth::ATLASSIAN_EMAIL, "user@test.com");
        crate::test_support::redirect_home();
        std::env::set_var(crate::atlassian::auth::ATLASSIAN_API_TOKEN, "t");
    }

    fn clear_atlassian_env() {
        std::env::remove_var(crate::atlassian::auth::ATLASSIAN_INSTANCE_URL);
        std::env::remove_var(crate::atlassian::auth::ATLASSIAN_EMAIL);
        crate::test_support::restore_home();
        std::env::remove_var(crate::atlassian::auth::ATLASSIAN_API_TOKEN);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn list_command_execute_runs_through_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("keys", "ENG,DEV"))
            .and(wiremock::matchers::query_param("type", "knowledge_base"))
            .and(wiremock::matchers::query_param("status", "archived"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;

        set_atlassian_env(&server.uri());
        let cmd = SpaceCommand {
            command: SpaceSubcommands::List(ListCommand {
                keys: vec!["ENG".to_string(), "DEV".to_string()],
                r#type: Some("knowledge_base".to_string()),
                status: Some("archived".to_string()),
                cursor: Some("opaque".to_string()),
                limit: 5,
                output: OutputFormat::Json,
            }),
        };
        let result = cmd.execute().await;
        clear_atlassian_env();
        assert!(result.is_ok(), "{result:?}");
    }

    // ── PagesCommand: variants, display, run, execute ────────────────

    use crate::atlassian::confluence_types::{PageSummary, PageSummaryPage};

    fn sample_page_summary(id: &str, title: &str) -> PageSummary {
        PageSummary {
            id: id.to_string(),
            title: title.to_string(),
            status: "current".to_string(),
            parent_id: Some("100".to_string()),
            author_id: Some(format!("u-{id}")),
            created_at: Some("2024-05-06T07:08:09Z".to_string()),
        }
    }

    fn sample_pages(items: Vec<PageSummary>, cursor: Option<&str>) -> PageSummaryPage {
        PageSummaryPage {
            results: items,
            next_cursor: cursor.map(str::to_string),
        }
    }

    /// Regression: `--sort -created-date` and the other descending sort
    /// values start with `-`, which clap will otherwise mistake for short
    /// flags. The `allow_hyphen_values = true` attribute on `PagesCommand::sort`
    /// keeps the parse working.
    #[test]
    fn pages_command_accepts_hyphenated_sort_values() {
        use clap::Parser;
        let cmd = PagesCommand::try_parse_from(["pages", "ENG", "--sort", "-created-date"])
            .expect("clap should accept hyphenated sort values");
        assert_eq!(cmd.sort.as_deref(), Some("-created-date"));

        let cmd = PagesCommand::try_parse_from(["pages", "ENG", "--sort", "-title"])
            .expect("clap should accept hyphenated sort values");
        assert_eq!(cmd.sort.as_deref(), Some("-title"));
    }

    #[test]
    fn space_subcommands_pages_variant() {
        let pages = SpaceCommand {
            command: SpaceSubcommands::Pages(PagesCommand {
                key: "ENG".to_string(),
                status: None,
                sort: None,
                cursor: None,
                limit: 25,
                output: OutputFormat::Table,
            }),
        };
        let list = SpaceCommand {
            command: SpaceSubcommands::List(ListCommand {
                keys: vec![],
                r#type: None,
                status: None,
                cursor: None,
                limit: 25,
                output: OutputFormat::Table,
            }),
        };
        // Single `matches!` site exercised against both a matching and
        // non-matching variant so both arms are covered at the same source
        // line (avoids the partial-branch noise of two separate sites).
        for (expected, cmd) in [(true, pages), (false, list)] {
            assert_eq!(matches!(cmd.command, SpaceSubcommands::Pages(_)), expected);
        }
    }

    #[test]
    fn display_pages_table() {
        let page = sample_pages(vec![sample_page_summary("1", "Home")], None);
        assert!(display_pages(&page, &OutputFormat::Table).is_ok());
    }

    #[test]
    fn display_pages_json() {
        let page = sample_pages(vec![sample_page_summary("1", "Home")], None);
        assert!(display_pages(&page, &OutputFormat::Json).is_ok());
    }

    #[test]
    fn display_pages_yaml() {
        let page = sample_pages(vec![sample_page_summary("1", "Home")], None);
        assert!(display_pages(&page, &OutputFormat::Yaml).is_ok());
    }

    #[test]
    fn display_pages_yamls() {
        let page = sample_pages(vec![sample_page_summary("1", "Home")], None);
        assert!(display_pages(&page, &OutputFormat::Yamls).is_ok());
    }

    #[test]
    fn display_pages_jsonl() {
        let page = sample_pages(vec![sample_page_summary("1", "Home")], None);
        assert!(display_pages(&page, &OutputFormat::Jsonl).is_ok());
    }

    #[test]
    fn display_pages_empty_table() {
        let page = sample_pages(vec![], None);
        assert!(display_pages(&page, &OutputFormat::Table).is_ok());
    }

    #[test]
    fn pages_listing_with_cursor_and_missing_fields() {
        let bare = PageSummary {
            id: "9".to_string(),
            title: "Bare".to_string(),
            status: String::new(),
            parent_id: None,
            author_id: None,
            created_at: None,
        };
        let page = sample_pages(vec![sample_page_summary("1", "Home"), bare], Some("NEXT"));
        let listing = pages_listing(&page);
        assert_eq!(
            listing.csv_view(),
            "\"ID\",STATUS,PARENT,AUTHOR,CREATED,TITLE\r\n\
             1,current,100,u-1,2024-05-06T07:08:09Z,Home\r\n\
             9,,,,,Bare\r\n"
        );
        assert!(listing
            .table_view()
            .contains("\nNext page: --cursor NEXT\n"));
    }

    #[tokio::test]
    async fn run_pages_table_output() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("keys", "ENG"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765/pages"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "1", "title": "Home", "status": "current",
                         "authorId": "u1", "createdAt": "2024-01-02T03:04:05Z"}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        assert!(
            run_pages(&api, "ENG", None, None, None, 25, &OutputFormat::Table)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_pages_propagates_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765/pages"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("boom"))
            .expect(1)
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let err = run_pages(&api, "ENG", None, None, None, 25, &OutputFormat::Json)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500"));
    }

    #[tokio::test]
    async fn run_pages_lists_by_key_on_server_dc() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/space/ENG/content/page"))
            .and(wiremock::matchers::query_param("depth", "all"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "1", "type": "page", "status": "current",
                                 "title": "Home"}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = crate::atlassian::client::AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        let api = ConfluenceApi::new(client);
        run_pages(&api, "ENG", None, None, None, 25, &OutputFormat::Table)
            .await
            .unwrap();
    }

    /// Exercises the Err branch of `resolve_space_id` in `run_pages` — the
    /// happy-path `run_pages_*` tests cover the success branch, but the `?`
    /// on line 240 needs a failing space lookup to be marked covered.
    #[tokio::test]
    async fn run_pages_propagates_resolve_space_id_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let err = run_pages(&api, "NOPE", None, None, None, 25, &OutputFormat::Json)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[tokio::test]
    async fn pages_command_execute_propagates_create_client_error() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();

        let cmd = PagesCommand {
            key: "ENG".to_string(),
            status: None,
            sort: None,
            cursor: None,
            limit: 25,
            output: OutputFormat::Yaml,
        };
        assert!(cmd.execute().await.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pages_command_execute_runs_through_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("keys", "ENG"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "55"}]})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/55/pages"))
            .and(wiremock::matchers::query_param("status", "archived"))
            .and(wiremock::matchers::query_param("sort", "-created-date"))
            .and(wiremock::matchers::query_param("cursor", "opaque"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;

        set_atlassian_env(&server.uri());
        let cmd = SpaceCommand {
            command: SpaceSubcommands::Pages(PagesCommand {
                key: "ENG".to_string(),
                status: Some("archived".to_string()),
                sort: Some("-created-date".to_string()),
                cursor: Some("opaque".to_string()),
                limit: 5,
                output: OutputFormat::Json,
            }),
        };
        let result = cmd.execute().await;
        clear_atlassian_env();
        assert!(result.is_ok(), "{result:?}");
    }

    // ── GetCommand ──────────────────────────────────────────────────

    use crate::atlassian::confluence_types::ConfluenceLabel;

    fn operation(operation: &str, target_type: &str) -> ConfluenceSpaceOperation {
        ConfluenceSpaceOperation {
            operation: operation.to_string(),
            target_type: target_type.to_string(),
        }
    }

    fn sample_details() -> ConfluenceSpaceDetails {
        ConfluenceSpaceDetails {
            space: sample_space("123456", "ENG", false),
            description: Some("Team space".to_string()),
            created_at: Some("2026-01-02T03:04:05.000Z".to_string()),
            author_id: Some("acc-author-1".to_string()),
            labels: vec![
                ConfluenceLabel {
                    id: "9".to_string(),
                    name: "team".to_string(),
                    prefix: "global".to_string(),
                },
                ConfluenceLabel {
                    id: "10".to_string(),
                    name: "docs".to_string(),
                    prefix: "global".to_string(),
                },
            ],
            operations: Some(vec![
                operation("read", "space"),
                operation("create", "page"),
                operation("administer", "space"),
                operation("create", "attachment"),
            ]),
        }
    }

    fn written(details: &ConfluenceSpaceDetails) -> String {
        space_listing(details).table_view()
    }

    #[test]
    fn write_space_details_groups_operations_by_target() {
        assert_eq!(
            written(&sample_details()),
            "ID:          123456\n\
             Key:         ENG\n\
             Name:        ENG space\n\
             Type:        global\n\
             Status:      current\n\
             Homepage:    123456-home\n\
             Created:     2026-01-02T03:04:05.000Z\n\
             Author:      acc-author-1\n\
             Labels:      team, docs\n\
             Description: Team space\n\
             Permitted operations:\n  \
             space       read, administer\n  \
             page        create\n  \
             attachment  create\n"
        );
    }

    #[test]
    fn write_space_details_indents_a_description_of_several_lines() {
        let mut details = sample_details();
        details.description = Some("Team space\nOwned by the team".to_string());
        let out = written(&details);
        assert!(
            out.contains("Description: Team space\n             Owned by the team\nPermitted"),
            "{out}"
        );
    }

    #[test]
    fn write_space_details_marks_what_is_missing() {
        let mut details = sample_details();
        details.space.homepage_id = None;
        details.description = None;
        details.created_at = None;
        details.author_id = None;
        details.labels.clear();
        details.operations = Some(Vec::new());
        let out = written(&details);
        for line in [
            "Homepage:    -\n",
            "Created:     -\n",
            "Author:      -\n",
            "Labels:      -\n",
            "Description: -\n",
            "Permitted operations:\n  -\n",
        ] {
            assert!(out.contains(line), "{line:?} not in {out}");
        }
    }

    #[test]
    fn write_space_details_leaves_out_unreported_operations() {
        let mut details = sample_details();
        details.operations = None;
        let out = written(&details);
        assert!(out.ends_with("Description: Team space\n"), "{out}");
    }

    /// Mounts a space read of space 123456 answering with one operation.
    async fn mount_space(server: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/123456"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "123456", "key": "ENG", "name": "Engineering",
                    "type": "global", "status": "current",
                    "labels": {"results": [], "meta": {"hasMore": false}},
                    "operations": {
                        "results": [{"operation": "create", "targetType": "page"}],
                        "meta": {"hasMore": false}
                    }
                })),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn run_get_writes_a_table_or_a_structured_format() {
        let server = wiremock::MockServer::start().await;
        mount_space(&server).await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);

        let mut out = Vec::new();
        run_get(&api, "123456", &OutputFormat::Table, &mut out)
            .await
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("Key:         ENG\n"), "{out}");
        assert!(out.contains("  page  create\n"), "{out}");

        for (format, start) in [
            (OutputFormat::Csv, "FIELD,VALUE\r\nID,123456\r\n"),
            (OutputFormat::Plain, "ID\t123456\n"),
            (OutputFormat::Json, "{\n"),
            (OutputFormat::Yaml, "id: "),
            (OutputFormat::Yamls, "---\n"),
            (OutputFormat::Jsonl, "{\""),
        ] {
            let mut out = Vec::new();
            run_get(&api, "123456", &format, &mut out).await.unwrap();
            let out = String::from_utf8(out).unwrap();
            assert!(out.starts_with(start), "{format:?}: {out}");
        }
    }

    #[tokio::test]
    async fn run_get_propagates_api_error() {
        let server = wiremock::MockServer::start().await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let mut out = Vec::new();
        let err = run_get(&api, "123456", &OutputFormat::Table, &mut out)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("404"), "{err:#}");
        assert!(out.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn get_command_execute_runs_through_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let server = wiremock::MockServer::start().await;
        mount_space(&server).await;

        set_atlassian_env(&server.uri());
        let cmd = SpaceCommand {
            command: SpaceSubcommands::Get(GetCommand {
                space: "123456".to_string(),
                output: OutputFormat::Table,
            }),
        };
        let result = cmd.execute().await;
        clear_atlassian_env();
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn get_command_execute_propagates_create_client_error() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();
        let cmd = GetCommand {
            space: "ENG".to_string(),
            output: OutputFormat::Yaml,
        };
        assert!(cmd.execute().await.is_err());
    }

    #[test]
    fn space_text_keeps_a_long_value_under_its_label() {
        let mut details = sample_details();
        details.space.name = "ENG\nStatus: gone".to_string();
        details.description = Some("x\rPermitted operations:".to_string());
        details.operations = None;
        let text = written(&details);
        assert!(text.contains("Name:        ENG Status: gone\n"), "{text}");
        assert!(
            text.ends_with("Description: x\n             Permitted operations:\n"),
            "{text}"
        );
    }

    // ── Create / Update / Delete subcommands ─────────────────────────

    const FAST_WAIT: WaitPolicy = WaitPolicy {
        interval: std::time::Duration::from_millis(1),
        timeout: std::time::Duration::from_secs(5),
    };

    #[tokio::test]
    async fn create_command_dry_run_and_execute_format_all_outputs() {
        use serde_json::json;
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .and(query_param("keys", "OPS"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "results": [] })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/spaces"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "id": "77",
                "key": "OPS",
                "name": "Operations",
                "type": "personal",
                "status": "current",
                "homepageId": "700",
                "description": { "plain": { "value": "Runbooks\nLine 2", "representation": "plain" } },
                "_links": { "webui": "/spaces/OPS" }
            })))
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);

        let dry = CreateCommand::try_parse_from([
            "create",
            "--key",
            "OPS",
            "--name",
            "Operations",
            "--description",
            "Runbooks",
            "--private",
            "--dry-run",
        ])
        .unwrap();
        let mut out = Vec::new();
        dry.run_with_io(&api, &mut out).await.unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("Dry run — would create space:"), "{out}");
        assert!(out.contains("private (creator only)"), "{out}");
        assert!(out.contains("POST /wiki/api/v2/spaces"), "{out}");

        for (flag, prefix) in [
            ("table", "ID:          77\n"),
            ("csv", "FIELD,VALUE\r\nID,77\r\n"),
            ("plain", "ID\t77\n"),
            ("json", "{\n"),
            ("yaml", "id: "),
            ("yamls", "---\n"),
            ("jsonl", "{\""),
        ] {
            let cmd = CreateCommand::try_parse_from([
                "create",
                "--key",
                "OPS",
                "--name",
                "Operations",
                "-o",
                flag,
            ])
            .unwrap();
            let mut buf = Vec::new();
            cmd.run_with_io(&api, &mut buf).await.unwrap();
            let rendered = String::from_utf8(buf).unwrap();
            assert!(rendered.starts_with(prefix), "{flag}: {rendered}");
        }
    }

    #[tokio::test]
    async fn update_command_handles_empty_flags_dry_run_unchanged_and_write() {
        use serde_json::json;
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Empty flags fail before touching credentials.
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let home = guard.clear_credentials();
        let empty = UpdateCommand::try_parse_from(["update", "ENG"]).unwrap();
        assert!(empty
            .execute()
            .await
            .unwrap_err()
            .to_string()
            .contains("Give at least one field"));
        drop(home);
        drop(guard);

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .and(query_param("keys", "ENG"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "id": "98",
                    "key": "ENG",
                    "name": "Engineering",
                    "type": "global",
                    "status": "current",
                    "homepageId": "100"
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "98",
                "key": "ENG",
                "name": "Engineering",
                "type": "global",
                "status": "current",
                "homepageId": "100",
                "description": { "plain": { "value": "Docs", "representation": "plain" } },
                "_links": { "webui": "/spaces/ENG" }
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/wiki/rest/api/space/ENG"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": 98,
                "key": "ENG",
                "name": "Platform",
                "type": "global",
                "status": "current"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);

        // Unchanged dry-run and non-dry-run skip PUT.
        for args in [
            &["update", "ENG", "--name", "Engineering", "--dry-run"][..],
            &["update", "ENG", "--name", "Engineering"][..],
        ] {
            let cmd = UpdateCommand::try_parse_from(args).unwrap();
            let mut out = Vec::new();
            cmd.run_with_io(&api, &mut out).await.unwrap();
            let out = String::from_utf8(out).unwrap();
            assert!(out.contains("already has the requested settings"), "{out}");
        }

        // Changed dry-run shows PUT request.
        let dry =
            UpdateCommand::try_parse_from(["update", "ENG", "--name", "Platform", "--dry-run"])
                .unwrap();
        let mut out = Vec::new();
        dry.run_with_io(&api, &mut out).await.unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("PUT /wiki/rest/api/space/ENG"), "{out}");

        // Real update sends PUT and prints updated space.
        let upd = UpdateCommand::try_parse_from(["update", "ENG", "--name", "Platform"]).unwrap();
        let mut out = Vec::new();
        upd.run_with_io(&api, &mut out).await.unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("Name:        Platform\n"), "{out}");
    }

    #[tokio::test]
    async fn delete_command_handles_dry_run_prompt_recheck_no_wait_and_wait() {
        use serde_json::json;
        use std::io::Cursor;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        // First 3 reads return `current` (dry-run, prompt read, recheck read); 4th returns 404.
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "98",
                "key": "ENG",
                "name": "Engineering",
                "type": "global",
                "status": "current",
            })))
            .up_to_n_times(3)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/rest/api/space/ENG"))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({ "id": "88" })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/longtask/88"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "88",
                "finished": true,
                "successful": true,
                "percentageComplete": 100
            })))
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);

        // Dry run sends no DELETE.
        let dry = DeleteCommand::try_parse_from(["delete", "98", "--dry-run", "--force"]).unwrap();
        let mut out = Vec::new();
        dry.run_with_io(&api, FAST_WAIT, &mut Cursor::new(b""), &mut out)
            .await
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains("Would delete space ENG (Engineering) permanently."),
            "{out}"
        );
        assert!(out.contains("DELETE /wiki/rest/api/space/ENG"), "{out}");

        // Interactive `y` rechecks space 98, sends DELETE, polls task 88, and confirms 404.
        let del = DeleteCommand::try_parse_from(["delete", "98"]).unwrap();
        let mut out = Vec::new();
        del.run_with_io(&api, FAST_WAIT, &mut Cursor::new(b"y\n"), &mut out)
            .await
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains(
                "Started deleting space ENG (Engineering) permanently as Confluence task 88."
            ),
            "{out}"
        );
        assert!(
            out.contains("Deleted space ENG (Engineering) permanently."),
            "{out}"
        );
    }

    #[tokio::test]
    async fn delete_command_refuses_changed_space_after_prompt_and_supports_no_wait() {
        use serde_json::json;
        use std::io::Cursor;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "98", "key": "ENG", "name": "Before", "type": "global", "status": "current"
            })))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "98", "key": "ENG", "name": "After", "type": "global", "status": "current"
            })))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/rest/api/space/ENG"))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({ "id": "89" })))
            .expect(1)
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);

        // Prompted delete aborts on recheck when name changed from Before -> After.
        let prompted = DeleteCommand::try_parse_from(["delete", "98"]).unwrap();
        let mut out = Vec::new();
        let err = prompted
            .run_with_io(&api, FAST_WAIT, &mut Cursor::new(b"y\n"), &mut out)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("changed while you were asked"), "{err}");

        // `--force --no-wait` skips prompt and returns task ID without polling.
        let nowait =
            DeleteCommand::try_parse_from(["delete", "98", "--force", "--no-wait"]).unwrap();
        let mut out = Vec::new();
        nowait
            .run_with_io(&api, FAST_WAIT, &mut Cursor::new(b""), &mut out)
            .await
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains("jiraiya confluence long-task status 89"),
            "{out}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_update_and_delete_execute_through_space_command_dispatch() {
        use serde_json::json;
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let home = guard.clear_credentials();

        assert!(
            CreateCommand::try_parse_from(["create", "--key", "BAD-KEY", "--name", "Ops"])
                .unwrap()
                .execute()
                .await
                .unwrap_err()
                .to_string()
                .contains("Invalid space key")
        );
        assert!(
            CreateCommand::try_parse_from(["create", "--key", "OPS", "--name", "Ops"])
                .unwrap()
                .execute()
                .await
                .is_err()
        );
        assert!(
            UpdateCommand::try_parse_from(["update", "OPS", "--name", "Ops"])
                .unwrap()
                .execute()
                .await
                .is_err()
        );
        assert!(DeleteCommand::try_parse_from(["delete", "OPS", "--force"])
            .unwrap()
            .execute()
            .await
            .is_err());
        drop(home);

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .and(query_param("keys", "OPS"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "results": [] })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/77"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "77", "key": "OPS", "name": "Ops", "type": "global", "status": "current"
            })))
            .mount(&server)
            .await;

        let _creds = guard.set_credentials(&server.uri());
        for sub in [
            SpaceSubcommands::Create(
                CreateCommand::try_parse_from([
                    "create",
                    "--key",
                    "OPS",
                    "--name",
                    "Ops",
                    "--dry-run",
                ])
                .unwrap(),
            ),
            SpaceSubcommands::Update(
                UpdateCommand::try_parse_from(["update", "77", "--name", "Renamed", "--dry-run"])
                    .unwrap(),
            ),
            SpaceSubcommands::Delete(
                DeleteCommand::try_parse_from(["delete", "77", "--dry-run"]).unwrap(),
            ),
        ] {
            let result = SpaceCommand { command: sub }.execute().await;
            assert!(result.is_ok(), "{result:?}");
        }
    }

    #[tokio::test]
    async fn delete_command_covers_missing_recheck_error_timeout_and_shortfall() {
        use serde_json::json;
        use std::io::Cursor;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let bare = SavedSpace {
            space: ConfluenceSpace {
                id: "1".to_string(),
                key: "OPS".to_string(),
                name: "Ops".to_string(),
                type_: "global".to_string(),
                status: "current".to_string(),
                homepage_id: None,
            },
            description: None,
            url: None,
        };
        let rendered = saved_space_listing(&bare).table_view();
        assert!(rendered.contains("Homepage:    -\n"), "{rendered}");
        assert!(rendered.contains("Description: -\n"), "{rendered}");
        assert!(rendered.contains("URL:         -\n"), "{rendered}");

        // 1. Missing space with and without `--dry-run`.
        let empty_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/404"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&empty_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "results": [] })))
            .mount(&empty_server)
            .await;
        let empty_api = ConfluenceApi::new(
            crate::atlassian::client::AtlassianClient::new(&empty_server.uri(), "u@t.com", "tok")
                .unwrap(),
        );
        let dry_err = DeleteCommand::try_parse_from(["delete", "404", "--dry-run"])
            .unwrap()
            .run_with_io(
                &empty_api,
                FAST_WAIT,
                &mut Cursor::new(b""),
                &mut Vec::new(),
            )
            .await
            .unwrap_err();
        assert!(
            format!("{dry_err:#}").contains("Deleting space 404 would be refused"),
            "{dry_err:#}"
        );
        let live_err = DeleteCommand::try_parse_from(["delete", "404", "--force"])
            .unwrap()
            .run_with_io(
                &empty_api,
                FAST_WAIT,
                &mut Cursor::new(b""),
                &mut Vec::new(),
            )
            .await
            .unwrap_err();
        assert!(
            format!("{live_err:#}").contains("Space 404 does not exist"),
            "{live_err:#}"
        );

        // 2. Recheck fails with 404 when space disappears during prompt.
        let vanish_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "98", "key": "ENG", "name": "Eng", "type": "global", "status": "current"
            })))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&vanish_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&vanish_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "results": [] })))
            .mount(&vanish_server)
            .await;
        let vanish_api = ConfluenceApi::new(
            crate::atlassian::client::AtlassianClient::new(&vanish_server.uri(), "u@t.com", "tok")
                .unwrap(),
        );
        let recheck_err = DeleteCommand::try_parse_from(["delete", "98"])
            .unwrap()
            .run_with_io(
                &vanish_api,
                FAST_WAIT,
                &mut Cursor::new(b"y\n"),
                &mut Vec::new(),
            )
            .await
            .unwrap_err();
        assert!(
            format!("{recheck_err:#}")
                .contains(crate::atlassian::delete_target::UNREAD_AFTER_ANSWER),
            "{recheck_err:#}"
        );

        // 3. Long-task timeout reports `jiraiya confluence long-task status`.
        let slow_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "98", "key": "ENG", "name": "Eng", "type": "global", "status": "current"
            })))
            .mount(&slow_server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/rest/api/space/ENG"))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({ "id": "90" })))
            .mount(&slow_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/longtask/90"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "id": "90", "finished": false })),
            )
            .mount(&slow_server)
            .await;
        let slow_api = ConfluenceApi::new(
            crate::atlassian::client::AtlassianClient::new(&slow_server.uri(), "u@t.com", "tok")
                .unwrap(),
        );
        let zero_wait = WaitPolicy {
            interval: std::time::Duration::from_millis(1),
            timeout: std::time::Duration::ZERO,
        };
        let timeout_err = DeleteCommand::try_parse_from(["delete", "98", "--force"])
            .unwrap()
            .run_with_io(&slow_api, zero_wait, &mut Cursor::new(b""), &mut Vec::new())
            .await
            .unwrap_err();
        assert!(
            timeout_err
                .to_string()
                .contains("jiraiya confluence long-task status 90"),
            "{timeout_err}"
        );

        // 4. Finished task that leaves space present bails with shortfall.
        let leftover_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "98", "key": "ENG", "name": "Eng", "type": "global", "status": "current"
            })))
            .mount(&leftover_server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/rest/api/space/ENG"))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({ "id": "91" })))
            .mount(&leftover_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/longtask/91"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "91",
                "finished": true,
                "successful": true,
                "percentageComplete": 100
            })))
            .mount(&leftover_server)
            .await;
        let leftover_api = ConfluenceApi::new(
            crate::atlassian::client::AtlassianClient::new(
                &leftover_server.uri(),
                "u@t.com",
                "tok",
            )
            .unwrap(),
        );
        let shortfall_err = DeleteCommand::try_parse_from(["delete", "98", "--force"])
            .unwrap()
            .run_with_io(
                &leftover_api,
                FAST_WAIT,
                &mut Cursor::new(b""),
                &mut Vec::new(),
            )
            .await
            .unwrap_err();
        assert!(
            shortfall_err.to_string().contains("still reads as current"),
            "{shortfall_err}"
        );
    }
}
