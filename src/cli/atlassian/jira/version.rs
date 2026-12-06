//! CLI commands for JIRA project versions (release versions).

use std::io::Write;

use anyhow::{Context, Result};
use clap::{ArgGroup, Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_release_notes::{
    JiraVersionRelatedWorkList, JiraVersionReleaseNotes, ReleaseNotesFormat, ReleaseNotesGroupBy,
    ReleaseNotesOptions,
};
use crate::atlassian::jira_types::{
    JiraProjectVersionList, JiraVersionDateChange, JiraVersionDetails, JiraVersionEdit,
};
use crate::atlassian::request_url::path_segment;
use crate::cli::atlassian::format::{
    print_listing, write_listing, Cell, Column, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::{create_client, output_text};
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_eprintln, safe_println, safe_writeln, Document};

/// Manages JIRA project versions (release versions).
#[derive(Parser)]
pub struct VersionCommand {
    /// The version subcommand to execute.
    #[command(subcommand)]
    pub command: VersionSubcommands,
}

/// Version subcommands.
#[derive(Subcommand)]
pub enum VersionSubcommands {
    /// Lists versions for a project (mirrors the `jira_version_list` MCP tool).
    List(ListCommand),
    /// Shows a version and how many issues it holds (mirrors the
    /// `jira_version_get` MCP tool).
    Show(ShowCommand),
    /// Lists related work linked to a version (mirrors the
    /// `jira_version_related_work` MCP tool).
    ///
    /// Jira Cloud only.
    RelatedWork(RelatedWorkCommand),
    /// Generates JFM release notes from a version's issues and related work
    /// (mirrors the `jira_version_release_notes` MCP tool).
    ///
    /// Queries issues whose `fixVersion` matches the version (`ORDER BY key
    /// ASC`) and groups them by issue type by default (`--group-by` also takes
    /// `status`, `priority` or `none`). Default JFM output has no frontmatter
    /// and can be piped directly into `jiraiya confluence create --space SPACE
    /// --title "Release NAME"`.
    ///
    /// Jira Cloud only.
    ReleaseNotes(ReleaseNotesCommand),
    /// Creates a new project version (mirrors the `jira_version_create` MCP tool).
    Create(CreateCommand),
    /// Changes a version's name, description or dates, or removes a date
    /// (mirrors the `jira_version_edit` MCP tool).
    Edit(EditCommand),
    /// Marks a version as released (mirrors the `jira_version_release` MCP tool).
    ///
    /// Counts the version's unresolved issues first: `--move-unfixed-issues-to`
    /// moves them to another version, `--require-resolved` refuses the release
    /// while any remain, and without either the command warns on stderr.
    Release(ReleaseCommand),
    /// Marks a released version as unreleased (mirrors the
    /// `jira_version_unrelease` MCP tool).
    Unrelease(UnreleaseCommand),
    /// Archives a version (mirrors the `jira_version_archive` MCP tool).
    Archive(ArchiveCommand),
    /// Restores an archived version (mirrors the `jira_version_unarchive` MCP
    /// tool).
    Unarchive(UnarchiveCommand),
    /// Renames a version (mirrors the `jira_version_rename` MCP tool).
    Rename(RenameCommand),
    /// Merges a version into another version (mirrors the `jira_version_merge`
    /// MCP tool).
    ///
    /// Jira merges by permanently deleting the source version and replacing it in
    /// `fixVersion` with `--into`; `affectedVersion` references are cleared. To
    /// also reassign `affectedVersion` or custom fields, use `version delete`.
    Merge(MergeCommand),
    /// Deletes a version (mirrors the `jira_version_delete` MCP tool).
    Delete(DeleteCommand),
}

impl VersionCommand {
    /// Executes the version command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            VersionSubcommands::List(cmd) => cmd.execute().await,
            VersionSubcommands::Show(cmd) => cmd.execute().await,
            VersionSubcommands::RelatedWork(cmd) => cmd.execute().await,
            VersionSubcommands::ReleaseNotes(cmd) => cmd.execute().await,
            VersionSubcommands::Create(cmd) => cmd.execute().await,
            VersionSubcommands::Edit(cmd) => cmd.execute().await,
            VersionSubcommands::Release(cmd) => cmd.execute().await,
            VersionSubcommands::Unrelease(cmd) => cmd.execute().await,
            VersionSubcommands::Archive(cmd) => cmd.execute().await,
            VersionSubcommands::Unarchive(cmd) => cmd.execute().await,
            VersionSubcommands::Rename(cmd) => cmd.execute().await,
            VersionSubcommands::Merge(cmd) => cmd.execute().await,
            VersionSubcommands::Delete(cmd) => cmd.execute().await,
        }
    }

    /// Dispatches against an injected client result (issue #950 DI seam). Lets
    /// tests drive the full `VersionCommand` -> subcommand dispatch path against
    /// a mock without mutating process-global env.
    #[cfg(test)]
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        match self.command {
            VersionSubcommands::List(cmd) => cmd.execute_with(client).await,
            VersionSubcommands::Show(cmd) => cmd.execute_with(client).await,
            VersionSubcommands::RelatedWork(cmd) => cmd.execute_with(client).await,
            VersionSubcommands::ReleaseNotes(cmd) => cmd.execute_with(client).await,
            VersionSubcommands::Create(cmd) => cmd.execute_with(client).await,
            VersionSubcommands::Edit(cmd) => cmd.execute_with(client).await,
            VersionSubcommands::Release(cmd) => cmd.execute_with(client).await,
            VersionSubcommands::Unrelease(cmd) => cmd.execute_with(client).await,
            VersionSubcommands::Archive(cmd) => cmd.execute_with(client).await,
            VersionSubcommands::Unarchive(cmd) => cmd.execute_with(client).await,
            VersionSubcommands::Rename(cmd) => cmd.execute_with(client).await,
            VersionSubcommands::Merge(cmd) => cmd.execute_with(client).await,
            VersionSubcommands::Delete(cmd) => cmd.execute_with(client).await,
        }
    }
}

/// Lists versions for a JIRA project.
#[derive(Parser)]
pub struct ListCommand {
    /// Project key (e.g., "PROJ").
    /// Also takes the project's URL.
    #[arg(long, value_parser = pasted_url::project_key)]
    pub project: String,

    /// Show only released versions.
    #[arg(long, conflicts_with = "unreleased")]
    pub released: bool,

    /// Show only unreleased versions.
    #[arg(long, conflicts_with = "released")]
    pub unreleased: bool,

    /// Show only archived versions.
    #[arg(long, conflicts_with = "unarchived")]
    pub archived: bool,

    /// Show only non-archived versions.
    #[arg(long, conflicts_with = "archived")]
    pub unarchived: bool,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Fetches and displays versions.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam). `execute`
    /// supplies the env-resolved client; tests supply one built from explicit
    /// credentials (or an `Err` to exercise the propagation path) without
    /// touching process-global env.
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        run_list_versions(
            &client,
            &self.project,
            tri_state(self.released, self.unreleased),
            tri_state(self.archived, self.unarchived),
            &self.output,
        )
        .await
    }
}

/// Shows one version with its issue counts: fixed in, affected, held in
/// version custom fields, and unresolved.
#[derive(Parser)]
pub struct ShowCommand {
    /// Version ID (from `version list`).
    pub version_id: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ShowCommand {
    /// Fetches and displays the version.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam).
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        run_show_version(
            &client,
            &self.version_id,
            &self.output,
            &mut std::io::stdout(),
        )
        .await
    }
}

/// Lists related work items linked to a JIRA Cloud project version.
#[derive(Parser)]
pub struct RelatedWorkCommand {
    /// Version ID (from `version list`).
    pub version_id: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl RelatedWorkCommand {
    /// Fetches and displays the version's related work.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam).
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        run_related_work(
            &client,
            &self.version_id,
            &self.output,
            &mut std::io::stdout(),
        )
        .await
    }
}

/// Generates JFM release notes from a JIRA Cloud project version.
#[derive(Parser)]
pub struct ReleaseNotesCommand {
    /// Version ID (from `version list`).
    pub version_id: String,

    /// How to group issues into sections.
    #[arg(long, value_enum, default_value_t = ReleaseNotesGroupBy::Type)]
    pub group_by: ReleaseNotesGroupBy,

    /// Include only issues with a resolution set (`resolution IS NOT EMPTY`).
    #[arg(long)]
    pub resolved_only: bool,

    /// Omit the version's related work links (skips the `/relatedwork` request).
    #[arg(long)]
    pub no_related_work: bool,

    /// Maximum number of issues to include (`0` for all).
    #[arg(long, default_value_t = 0)]
    pub limit: u32,

    /// Output format.
    #[arg(long, value_enum, default_value_t = ReleaseNotesFormat::Jfm)]
    pub format: ReleaseNotesFormat,

    /// Output file (writes to stdout if omitted).
    #[arg(long = "out-file", value_name = "PATH")]
    pub out_file: Option<String>,
}

impl ReleaseNotesCommand {
    /// Fetches the version, issues and related work and outputs release notes.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam).
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        run_release_notes(
            &client,
            &self.version_id,
            ReleaseNotesOptions {
                group_by: self.group_by,
                resolved_only: self.resolved_only,
                include_related_work: !self.no_related_work,
                limit: self.limit,
            },
            self.format,
            self.out_file.as_deref(),
        )
        .await
    }
}

/// Creates a new version on a JIRA project.
#[derive(Parser)]
pub struct CreateCommand {
    /// Project key (e.g., "PROJ").
    /// Also takes the project's URL.
    #[arg(long, value_parser = pasted_url::project_key)]
    pub project: String,

    /// Version name (e.g., "1.0.0").
    #[arg(long)]
    pub name: String,

    /// Version description.
    #[arg(long)]
    pub description: Option<String>,

    /// Release date (ISO 8601, "YYYY-MM-DD").
    #[arg(long)]
    pub release_date: Option<String>,

    /// Start date (ISO 8601, "YYYY-MM-DD").
    #[arg(long)]
    pub start_date: Option<String>,

    /// Mark the version as released.
    #[arg(long)]
    pub released: bool,

    /// Mark the version as archived.
    #[arg(long)]
    pub archived: bool,
}

impl CreateCommand {
    /// Creates the version.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam). See
    /// [`ListCommand::execute_with`].
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        run_create_version(
            &client,
            &self.project,
            &self.name,
            self.description.as_deref(),
            self.release_date.as_deref(),
            self.start_date.as_deref(),
            self.released,
            self.archived,
        )
        .await
    }
}

/// Changes a version's name, description, start date or release date, or
/// removes a date, leaving the rest as they are.
#[derive(Parser)]
#[command(group(
    ArgGroup::new("changes")
        .required(true)
        .multiple(true)
        .args([
            "name",
            "description",
            "start_date",
            "release_date",
            "clear_start_date",
            "clear_release_date",
        ])
))]
pub struct EditCommand {
    /// Version ID (from `version list`).
    pub version_id: String,

    /// New version name.
    #[arg(long)]
    pub name: Option<String>,

    /// New description.
    #[arg(long)]
    pub description: Option<String>,

    /// New start date (ISO 8601, "YYYY-MM-DD").
    #[arg(long)]
    pub start_date: Option<String>,

    /// New release date (ISO 8601, "YYYY-MM-DD").
    #[arg(long)]
    pub release_date: Option<String>,

    /// Removes the start date.
    #[arg(long, conflicts_with = "start_date")]
    pub clear_start_date: bool,

    /// Removes the release date.
    #[arg(long, conflicts_with = "release_date")]
    pub clear_release_date: bool,
}

impl EditCommand {
    /// Edits the version.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam).
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        client
            .edit_project_version(&self.version_id, &self.edit()?)
            .await?;
        safe_println!("Updated version {}.", self.version_id);
        Ok(())
    }

    /// The changes the flags ask for.
    fn edit(&self) -> Result<JiraVersionEdit<'_>> {
        Ok(JiraVersionEdit {
            name: self.name.as_deref(),
            description: self.description.as_deref(),
            start_date: date_change(
                self.start_date.as_deref(),
                self.clear_start_date,
                "start-date",
            )?,
            release_date: date_change(
                self.release_date.as_deref(),
                self.clear_release_date,
                "release-date",
            )?,
            ..JiraVersionEdit::default()
        })
    }
}

/// What `--<flag>` and `--clear-<flag>` ask to do with a date. Clap refuses
/// the two together; this holds for a command built without it.
fn date_change<'a>(
    date: Option<&'a str>,
    clear: bool,
    flag: &str,
) -> Result<JiraVersionDateChange<'a>> {
    JiraVersionDateChange::from_request(date, clear)
        .with_context(|| format!("Pass --{flag} or --clear-{flag}, not both"))
}

/// Marks a project version as released.
#[derive(Parser)]
pub struct ReleaseCommand {
    /// Version ID (from `version list`).
    pub version_id: String,

    /// Release date (ISO 8601, "YYYY-MM-DD"). Without it the version keeps the
    /// release date it has, if any.
    #[arg(long)]
    pub release_date: Option<String>,

    /// Refuse to release, changing nothing, while any of the version's issues
    /// are unresolved (or when they cannot be counted).
    #[arg(long)]
    pub require_resolved: bool,

    /// Move the version's unresolved issues to this version ID when releasing.
    #[arg(long, value_name = "VERSION_ID", conflicts_with = "require_resolved")]
    pub move_unfixed_issues_to: Option<String>,

    /// Shows the release and the request it would send without releasing the
    /// version. Reads the version (and any target version) and its unresolved
    /// count first.
    #[arg(long)]
    pub dry_run: bool,
}

impl ReleaseCommand {
    /// Releases the version.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam).
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        run_release_version(
            &client,
            &self.version_id,
            self.release_date.as_deref(),
            self.require_resolved,
            self.move_unfixed_issues_to.as_deref(),
            self.dry_run,
            &mut std::io::stdout(),
            &mut std::io::stderr(),
        )
        .await
    }
}

/// Marks a released project version as unreleased.
#[derive(Parser)]
pub struct UnreleaseCommand {
    /// Version ID (from `version list`).
    pub version_id: String,
}

impl UnreleaseCommand {
    /// Unreleases the version.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam).
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        client
            .update_project_version(&self.version_id, None, None, Some(false), None, None, None)
            .await?;
        safe_println!("Unreleased version {}.", self.version_id);
        Ok(())
    }
}

/// Archives a project version.
#[derive(Parser)]
pub struct ArchiveCommand {
    /// Version ID (from `version list`).
    pub version_id: String,
}

impl ArchiveCommand {
    /// Archives the version.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam).
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        client
            .update_project_version(&self.version_id, None, None, None, None, Some(true), None)
            .await?;
        safe_println!("Archived version {}.", self.version_id);
        Ok(())
    }
}

/// Restores an archived project version.
#[derive(Parser)]
pub struct UnarchiveCommand {
    /// Version ID (from `version list`).
    pub version_id: String,
}

impl UnarchiveCommand {
    /// Unarchives the version.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam).
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        client
            .update_project_version(&self.version_id, None, None, None, None, Some(false), None)
            .await?;
        safe_println!("Unarchived version {}.", self.version_id);
        Ok(())
    }
}

/// Renames (and optionally re-describes) a project version.
#[derive(Parser)]
pub struct RenameCommand {
    /// Version ID (from `version list`).
    pub version_id: String,

    /// New version name.
    pub name: String,

    /// New description (optional).
    #[arg(long)]
    pub description: Option<String>,
}

impl RenameCommand {
    /// Renames the version.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam).
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        client
            .update_project_version(
                &self.version_id,
                Some(&self.name),
                self.description.as_deref(),
                None,
                None,
                None,
                None,
            )
            .await?;
        safe_println!("Renamed version {} to {}.", self.version_id, self.name);
        Ok(())
    }
}

/// Merges a project version into another version.
#[derive(Parser)]
pub struct MergeCommand {
    /// Version ID to merge and delete (from `version list`).
    pub version_id: String,

    /// Destination version ID to merge into and keep; occurrences of
    /// `VERSION_ID` in `fixVersion` are replaced with this version ID.
    #[arg(long = "into", value_name = "VERSION_ID")]
    pub move_issues_to: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be merged without merging it. Reads both versions
    /// to name them.
    #[arg(long)]
    pub dry_run: bool,
}

impl MergeCommand {
    /// Merges the version.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam), with the
    /// default stdin/stdout for the confirmation prompt.
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        let mut reader = std::io::BufReader::new(std::io::stdin());
        let mut writer = std::io::stdout();
        self.execute_with_io(&client, &mut reader, &mut writer)
            .await
    }

    /// Inner form taking explicit client and IO handles, for unit tests.
    async fn execute_with_io(
        self,
        client: &AtlassianClient,
        reader: &mut (dyn std::io::BufRead + Send),
        writer: &mut (dyn std::io::Write + Send),
    ) -> Result<()> {
        let (source_id, target_num) =
            client.check_version_merge(&self.version_id, &self.move_issues_to)?;
        let target_id = target_num.to_string();
        if !self.force || self.dry_run {
            let source = client.version_merge_target(source_id).await?;
            let into = client.version_merge_target(&target_id).await?;
            let prompt =
                format!("Merge {source} into {into}, deleting version {source_id}? [y/N] ");
            let dry_run_message =
                format!("Would merge {source} into {into}, deleting version {source_id}.");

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

            match outcome {
                GuardOutcome::Cancelled | GuardOutcome::DryRun => return Ok(()),
                GuardOutcome::Proceed => {}
            }
            // Nothing is merged if either version changed while the question waited.
            source.recheck_merge(client.version_merge_target(source_id).await)?;
            into.recheck_merge(client.version_merge_target(&target_id).await)?;
        }

        client.merge_project_version(source_id, &target_id).await?;
        let summary = format!("Merged version {source_id} into version {target_id}.");
        safe_writeln!(writer, "{summary}")?;

        Ok(())
    }
}

/// Deletes a project version.
#[derive(Parser)]
pub struct DeleteCommand {
    /// Version ID (from `version list`).
    pub version_id: String,

    /// Reassign the `fixVersion` of affected issues to this version id before
    /// deleting (otherwise the references are simply dropped).
    #[arg(long)]
    pub move_fix_issues_to: Option<String>,

    /// Reassign the `affectedVersion` of affected issues to this version id
    /// before deleting.
    #[arg(long)]
    pub move_affected_issues_to: Option<String>,

    /// Reassign a version-picker custom field that holds the version, as
    /// `FIELD=VERSION` (`customfield_10010=10001`). Repeat for more fields.
    /// Jira Cloud only.
    #[arg(long = "move-custom-field", value_name = "FIELD=VERSION", value_parser = parse_field_move)]
    pub move_custom_fields: Vec<(String, String)>,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be deleted without deleting it. Reads the version
    /// to name it.
    #[arg(long)]
    pub dry_run: bool,
}

impl DeleteCommand {
    /// Deletes the version.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam), with the
    /// default stdin/stdout for the confirmation prompt.
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        let mut reader = std::io::BufReader::new(std::io::stdin());
        let mut writer = std::io::stdout();
        self.execute_with_io(&client, &mut reader, &mut writer)
            .await
    }

    /// Inner form taking explicit client and IO handles, for unit tests.
    async fn execute_with_io(
        self,
        client: &AtlassianClient,
        reader: &mut (dyn std::io::BufRead + Send),
        writer: &mut (dyn std::io::Write + Send),
    ) -> Result<()> {
        path_segment("version ID", &self.version_id)?;
        // Refuse what the delete would refuse before asking, or on a dry run.
        client.check_version_delete(
            self.move_fix_issues_to.as_deref(),
            self.move_affected_issues_to.as_deref(),
            &self.move_custom_fields,
        )?;
        if !self.force || self.dry_run {
            // Read the version first, so the prompt and the dry run name it
            // and a missing ID fails here (rust-works/jiraiya#490).
            let target = client.version_delete_target(&self.version_id).await?;
            let prompt = format!("Delete {target}? [y/N] ");
            let dry_run_message = format!("Would delete {target}.");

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

            match outcome {
                GuardOutcome::Cancelled | GuardOutcome::DryRun => return Ok(()),
                GuardOutcome::Proceed => {}
            }
            // Nothing is deleted if it changed while the question waited
            // (rust-works/jiraiya#728).
            target.recheck(client.version_delete_target(&self.version_id).await)?;
        }

        client
            .delete_project_version(
                &self.version_id,
                self.move_fix_issues_to.as_deref(),
                self.move_affected_issues_to.as_deref(),
                &self.move_custom_fields,
            )
            .await?;
        safe_writeln!(writer, "Deleted version {}.", self.version_id)?;

        Ok(())
    }
}

/// Parses a `--move-custom-field` value, `FIELD=VERSION`, into its two
/// trimmed halves. The client checks that both are IDs.
fn parse_field_move(value: &str) -> std::result::Result<(String, String), String> {
    match value.split_once('=') {
        Some((field, version)) if !field.trim().is_empty() && !version.trim().is_empty() => {
            Ok((field.trim().to_string(), version.trim().to_string()))
        }
        _ => Err(format!(
            "expected FIELD=VERSION, such as customfield_10010=10001; got {value:?}"
        )),
    }
}

/// Folds a pair of mutually-exclusive boolean flags into a tri-state filter:
/// `Some(true)` for the positive flag, `Some(false)` for the negative,
/// `None` when neither was passed.
fn tri_state(yes: bool, no: bool) -> Option<bool> {
    match (yes, no) {
        (true, _) => Some(true),
        (_, true) => Some(false),
        _ => None,
    }
}

async fn run_list_versions(
    client: &AtlassianClient,
    project: &str,
    released: Option<bool>,
    archived: Option<bool>,
    output: &OutputFormat,
) -> Result<()> {
    let result = client
        .get_project_versions(project, released, archived)
        .await?;
    print_listing(&result, output, || versions_listing(&result))
}

/// Fetches one version with its issue counts and writes it to `out`.
async fn run_show_version(
    client: &AtlassianClient,
    version_id: &str,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let details = client.get_project_version_details(version_id).await?;
    write_listing(&details, output, out, || version_listing(&details))
}

/// Fetches a version's related work items and writes them to `out`.
async fn run_related_work(
    client: &AtlassianClient,
    version_id: &str,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let list = client.get_version_related_work(version_id).await?;
    write_listing(&list, output, out, || related_work_listing(&list))
}

/// Generates release notes for a version and writes them to `out_file` or stdout.
async fn run_release_notes(
    client: &AtlassianClient,
    version_id: &str,
    options: ReleaseNotesOptions,
    format: ReleaseNotesFormat,
    out_file: Option<&str>,
) -> Result<()> {
    let notes = client
        .get_version_release_notes(version_id, options)
        .await?;
    let (rendered, document) = format_release_notes(&notes, format)?;
    output_text(&rendered, document, out_file)?;
    if let Some(path) = out_file {
        safe_eprintln!("Saved to: {path}");
    }
    Ok(())
}

/// Renders [`JiraVersionReleaseNotes`] according to `format`.
fn format_release_notes(
    notes: &JiraVersionReleaseNotes,
    format: ReleaseNotesFormat,
) -> Result<(String, Document)> {
    match format {
        ReleaseNotesFormat::Jfm => Ok((notes.markdown.clone(), Document::Text)),
        ReleaseNotesFormat::Yaml => {
            let yaml = serde_norway::to_string(notes)
                .context("Failed to serialize release notes as YAML")?;
            Ok((yaml, Document::Text))
        }
        ReleaseNotesFormat::Json => {
            let mut json = serde_json::to_string_pretty(notes)
                .context("Failed to serialize release notes as JSON")?;
            json.push('\n');
            Ok((json, Document::Json))
        }
    }
}

/// Releases a version (or previews the release with `dry_run`), writing the
/// confirmation or preview to `out` and any warning about unresolved issues to
/// `err`.
#[allow(clippy::too_many_arguments)]
async fn run_release_version(
    client: &AtlassianClient,
    version_id: &str,
    release_date: Option<&str>,
    require_resolved: bool,
    move_unfixed_issues_to: Option<&str>,
    dry_run: bool,
    out: &mut (dyn Write + Send),
    err: &mut (dyn Write + Send),
) -> Result<()> {
    if dry_run {
        let preview = client
            .preview_release_project_version(
                version_id,
                release_date,
                require_resolved,
                move_unfixed_issues_to,
            )
            .await?;
        let clause = preview.release.move_clause(false).unwrap_or_default();
        let body =
            serde_json::to_string_pretty(&preview.body).context("Failed to render the request")?;
        let body = terminal::json(&body);
        let summary = format!(
            "Would release {}{clause}.\n\nPUT {}\n{body}",
            preview.version, preview.path
        );
        safe_writeln!(out, "{summary}")?;
        if let Some(warning) = preview.release.warning {
            safe_writeln!(err, "Warning: {warning}")?;
        }
        return Ok(());
    }
    let outcome = client
        .release_project_version(
            version_id,
            release_date,
            require_resolved,
            move_unfixed_issues_to,
        )
        .await?;
    let clause = outcome.move_clause(true).unwrap_or_default();
    safe_writeln!(out, "Released version {version_id}{clause}.")?;
    if let Some(warning) = outcome.warning {
        safe_writeln!(err, "Warning: {warning}")?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_create_version(
    client: &AtlassianClient,
    project: &str,
    name: &str,
    description: Option<&str>,
    release_date: Option<&str>,
    start_date: Option<&str>,
    released: bool,
    archived: bool,
) -> Result<()> {
    let version = client
        .create_project_version(
            project,
            name,
            description,
            release_date,
            start_date,
            released,
            archived,
        )
        .await?;
    let name = terminal::line(&version.name);
    safe_println!("Created version {name} (id: {}).", version.id);
    Ok(())
}

/// One version and its issue counts: labelled lines in `table`, and a row per
/// field in `csv` and `plain`.
fn version_listing(details: &JiraVersionDetails) -> Listing {
    let counts = &details.issue_counts;
    let description = details.description.as_deref().filter(|d| !d.is_empty());
    let start = details.start_date.as_deref();
    let release = details.release_date.as_deref();

    let name = terminal::line(&details.name);
    let mut lines = vec![format!("Version {}: {name}", details.id)];
    if let Some(description) = description {
        let description = terminal::indented(description, 13);
        lines.push(format!("Description: {description}"));
    }
    lines.push(format!("Released:    {}", yes_no(details.released)));
    lines.push(format!("Archived:    {}", yes_no(details.archived)));
    if let Some(overdue) = details.overdue {
        lines.push(format!("Overdue:     {}", yes_no(overdue)));
    }
    lines.push(format!("Start:       {}", format_date(start)));
    lines.push(format!("Release:     {}", format_date(release)));
    lines.push(format!(
        "Issues:      {} ({} unresolved)",
        counts.issues, counts.unresolved
    ));
    lines.push(format!("Fixed in:    {}", counts.fixed));
    lines.push(format!("Affected:    {}", counts.affected));
    lines.push(format!("In custom fields: {}", counts.in_custom_fields));
    lines.extend(counts.custom_fields.iter().map(|field| {
        format!(
            "  {} ({}): {}",
            terminal::line(&field.field_name),
            field.field_id,
            field.issues
        )
    }));

    let mut fields = vec![
        ("ID", Cell::new(&details.id)),
        ("Name", Cell::new(&details.name)),
    ];
    fields.extend(description.map(|d| ("Description", Cell::new(d))));
    fields.push(("Released", Cell::new(yes_no(details.released))));
    fields.push(("Archived", Cell::new(yes_no(details.archived))));
    fields.extend(
        details
            .overdue
            .map(|overdue| ("Overdue", Cell::new(yes_no(overdue)))),
    );
    fields.push(("Start", date_cell(start)));
    fields.push(("Release", date_cell(release)));
    for (name, count) in [
        ("Issues", counts.issues),
        ("Unresolved", counts.unresolved),
        ("Fixed in", counts.fixed),
        ("Affected", counts.affected),
        ("In custom fields", counts.in_custom_fields),
    ] {
        fields.push((name, Cell::new(count.to_string())));
    }
    let mut table = Table::fields(fields);
    for field in &counts.custom_fields {
        let name = format!("{} ({})", field.field_name, field.field_id);
        table.push(vec![name.into(), field.issues.to_string().into()]);
    }
    Listing::new(table).text(format!("{}\n", lines.join("\n")))
}

/// The versions as a listing.
fn versions_listing(result: &JiraProjectVersionList) -> Listing {
    let columns = [
        Column::new("ID"),
        Column::new("NAME"),
        Column::new("RELEASED"),
        Column::new("ARCHIVED"),
        Column::new("RELEASE").min_width(10),
        Column::new("DESCRIPTION"),
    ];
    let rows = result.versions.iter().map(|v| {
        vec![
            Cell::new(&v.id),
            Cell::new(&v.name),
            Cell::new(yes_no(v.released)),
            Cell::new(yes_no(v.archived)),
            date_cell(v.release_date.as_deref()),
            Cell::optional(v.description.as_deref()),
        ]
    });
    Listing::new(Table::new(columns).rows(rows)).empty_text("No versions found.")
}

/// A version's related work items as a listing.
fn related_work_listing(list: &JiraVersionRelatedWorkList) -> Listing {
    let columns = [
        Column::new("ID"),
        Column::new("CATEGORY"),
        Column::new("TITLE"),
        Column::new("URL"),
        Column::new("ISSUE ID").when_filled(),
    ];
    let rows = list.items.iter().map(|item| {
        let issue_id = item.issue_id.map(|id| id.to_string());
        vec![
            Cell::optional(item.related_work_id.as_deref()),
            Cell::new(&item.category),
            Cell::optional(item.title.as_deref()),
            Cell::optional(item.url.as_deref()),
            Cell::optional(issue_id.as_deref()),
        ]
    });
    Listing::new(Table::new(columns).rows(rows)).empty_text("No related work found.")
}

/// A date: whole in `csv` and `plain`, its first ten characters in `table`.
fn date_cell(date: Option<&str>) -> Cell {
    match date {
        Some(whole) => Cell::new(whole).shown_as(format_date(date)),
        None => Cell::optional(date),
    }
}

fn yes_no(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}

fn format_date(date: Option<&str>) -> &str {
    match date {
        Some(d) if d.len() >= 10 => &d[..10],
        Some(d) => d,
        None => "-",
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_types::JiraProjectVersion;

    fn sample_version(
        id: &str,
        name: &str,
        released: bool,
        archived: bool,
        release_date: Option<&str>,
    ) -> JiraProjectVersion {
        JiraProjectVersion {
            id: id.to_string(),
            name: name.to_string(),
            description: None,
            project_key: "PROJ".to_string(),
            released,
            archived,
            release_date: release_date.map(String::from),
            start_date: None,
        }
    }

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    // ── tri_state ──────────────────────────────────────────────────

    #[test]
    fn tri_state_neither() {
        assert_eq!(tri_state(false, false), None);
    }

    #[test]
    fn tri_state_yes() {
        assert_eq!(tri_state(true, false), Some(true));
    }

    #[test]
    fn tri_state_no() {
        assert_eq!(tri_state(false, true), Some(false));
    }

    #[test]
    fn tri_state_yes_wins_when_both_set() {
        // Clap normally rejects this via conflicts_with; defensive default.
        assert_eq!(tri_state(true, true), Some(true));
    }

    // ── format helpers ─────────────────────────────────────────────

    #[test]
    fn yes_no_true() {
        assert_eq!(yes_no(true), "yes");
    }

    #[test]
    fn yes_no_false() {
        assert_eq!(yes_no(false), "no");
    }

    #[test]
    fn format_date_full_iso() {
        assert_eq!(format_date(Some("2026-04-01T00:00:00.000Z")), "2026-04-01");
    }

    #[test]
    fn format_date_just_date() {
        assert_eq!(format_date(Some("2026-04-01")), "2026-04-01");
    }

    #[test]
    fn format_date_short() {
        assert_eq!(format_date(Some("2026")), "2026");
    }

    #[test]
    fn format_date_none() {
        assert_eq!(format_date(None), "-");
    }

    // ── print_versions ─────────────────────────────────────────────

    #[test]
    fn versions_listing_without_versions() {
        let result = JiraProjectVersionList {
            versions: vec![],
            total: 0,
        };
        assert_eq!(
            versions_listing(&result).table_view(),
            "No versions found.\n"
        );
    }

    #[test]
    fn versions_listing_orders_its_columns() {
        let mut dated = sample_version(
            "10000",
            "1.0.0",
            true,
            false,
            Some("2026-04-01T00:00:00.000Z"),
        );
        dated.description = Some("First, final".to_string());
        let result = JiraProjectVersionList {
            versions: vec![dated, sample_version("10001", "1.1.0", false, false, None)],
            total: 2,
        };
        let listing = versions_listing(&result);
        assert_eq!(
            listing.csv_view(),
            "\"ID\",NAME,RELEASED,ARCHIVED,RELEASE,DESCRIPTION\r\n\
             10000,1.0.0,yes,no,2026-04-01T00:00:00.000Z,\"First, final\"\r\n\
             10001,1.1.0,no,no,,\r\n"
        );
        let table = listing.table_view();
        assert!(table.contains("  2026-04-01  First, final\n"), "{table}");
        assert!(table.ends_with("  -           -\n"), "{table}");
    }

    // ── dispatch ───────────────────────────────────────────────────

    #[test]
    fn version_command_list_variant() {
        let cmd = VersionCommand {
            command: VersionSubcommands::List(ListCommand {
                project: "PROJ".to_string(),
                released: false,
                unreleased: false,
                archived: false,
                unarchived: false,
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(cmd.command, VersionSubcommands::List(_)));
    }

    #[test]
    fn version_command_create_variant() {
        let cmd = VersionCommand {
            command: VersionSubcommands::Create(CreateCommand {
                project: "PROJ".to_string(),
                name: "1.0.0".to_string(),
                description: None,
                release_date: None,
                start_date: None,
                released: false,
                archived: false,
            }),
        };
        assert!(matches!(cmd.command, VersionSubcommands::Create(_)));
    }

    #[test]
    fn version_command_release_variant() {
        let cmd = VersionCommand {
            command: VersionSubcommands::Release(ReleaseCommand {
                version_id: "100".to_string(),
                release_date: None,
                require_resolved: false,
                move_unfixed_issues_to: None,
                dry_run: false,
            }),
        };
        assert!(matches!(cmd.command, VersionSubcommands::Release(_)));
    }

    #[test]
    fn version_command_archive_variant() {
        let cmd = VersionCommand {
            command: VersionSubcommands::Archive(ArchiveCommand {
                version_id: "100".to_string(),
            }),
        };
        assert!(matches!(cmd.command, VersionSubcommands::Archive(_)));
    }

    #[test]
    fn version_command_rename_variant() {
        let cmd = VersionCommand {
            command: VersionSubcommands::Rename(RenameCommand {
                version_id: "100".to_string(),
                name: "2.0".to_string(),
                description: None,
            }),
        };
        assert!(matches!(cmd.command, VersionSubcommands::Rename(_)));
    }

    #[test]
    fn version_command_delete_variant() {
        let cmd = VersionCommand {
            command: VersionSubcommands::Delete(DeleteCommand {
                version_id: "100".to_string(),
                move_fix_issues_to: None,
                move_affected_issues_to: None,
                move_custom_fields: Vec::new(),
                force: false,
                dry_run: false,
            }),
        };
        assert!(matches!(cmd.command, VersionSubcommands::Delete(_)));
    }

    // ── run_* version functions ────────────────────────────────────

    #[tokio::test]
    async fn run_list_versions_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/project/PROJ/versions",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"id": "1", "name": "1.0", "released": true, "archived": false}
                ])),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(
            run_list_versions(&client, "PROJ", None, None, &OutputFormat::Table)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_list_versions_yaml_output_returns_early() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/project/PROJ/versions",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"id": "1", "name": "1.0", "released": true, "archived": false}
                ])),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        // Yaml output path branches before print_versions, exercising the
        // `if output_as { return Ok(()); }` early return.
        assert!(
            run_list_versions(&client, "PROJ", None, None, &OutputFormat::Yaml)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_list_versions_with_filter() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/project/PROJ/versions",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"id": "1", "name": "1.0", "released": true, "archived": false},
                    {"id": "2", "name": "2.0", "released": false, "archived": false},
                ])),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(
            run_list_versions(&client, "PROJ", Some(true), None, &OutputFormat::Table)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_list_versions_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/project/NONE/versions",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_list_versions(&client, "NONE", None, None, &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn run_create_version_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/version"))
            .respond_with(wiremock::ResponseTemplate::new(201).set_body_json(
                serde_json::json!({"id": "100", "name": "1.0.0", "released": false, "archived": false}),
            ))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(
            run_create_version(&client, "PROJ", "1.0.0", None, None, None, false, false)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_create_version_forbidden() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/version"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_create_version(&client, "PROJ", "1.0", None, None, None, false, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    #[tokio::test]
    async fn run_create_version_invalid_date() {
        let server = wiremock::MockServer::start().await;
        // No mock — request must short-circuit before HTTP.
        let client = mock_client(&server.uri());
        let err = run_create_version(
            &client,
            "PROJ",
            "1.0",
            None,
            Some("not-a-date"),
            None,
            false,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("YYYY-MM-DD"));
    }

    // ── execute() integration via injected client (issue #950) ─────
    //
    // The happy-path tests drive each `*Command::execute_with()` end-to-end
    // against a wiremock server by injecting a client built from explicit
    // [`AtlassianCredentials`] pointed at the mock. They do NOT touch the
    // process-global `ATLASSIAN_*` env vars and therefore need no mutex and
    // run fully in parallel — the dependency-injection fix for the flaky
    // env-race documented in issue #950.
    //
    // The error-path tests below still exercise the production `execute()` ->
    // `create_client()` wrappers (which read the environment), so they clear
    // credentials behind the one canonical [`EnvGuard`]/`AUTH_ENV_MUTEX`. That
    // mutation is fully serialised and deterministic (it only ever produces
    // `CredentialsNotFound`), so it is not subject to the original race.

    use crate::atlassian::auth::test_util::EnvGuard;
    use crate::atlassian::auth::AtlassianCredentials;
    use crate::cli::atlassian::helpers::create_client_from;

    /// Credentials pointed at a mock server. Uses dummy email/token; the mock
    /// does not authenticate, it only matches method + path.
    fn mock_credentials(instance_url: &str) -> AtlassianCredentials {
        AtlassianCredentials {
            instance_url: instance_url.to_string(),
            auth: crate::atlassian::auth::AtlassianAuth::Basic {
                email: "test@example.com".to_string(),
                api_token: "test-token".into(),
            },
        }
    }

    #[tokio::test]
    async fn version_command_execute_list_dispatches_through_create_client() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/project/PROJ/versions",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"id": "1", "name": "1.0", "released": false, "archived": false}
                ])),
            )
            .mount(&server)
            .await;

        let cmd = VersionCommand {
            command: VersionSubcommands::List(ListCommand {
                project: "PROJ".to_string(),
                released: false,
                unreleased: false,
                archived: false,
                unarchived: false,
                output: OutputFormat::Yaml,
            }),
        };
        let client = create_client_from(mock_credentials(&server.uri()));
        assert!(cmd.execute_with(client).await.is_ok());
    }

    /// Drives the production `VersionCommand::execute` -> `ListCommand::execute`
    /// -> `create_client()` -> `execute_with(Err)` chain with credentials
    /// cleared, so the `?` propagation path runs end-to-end (covers the
    /// env-reading wrappers the injection tests bypass).
    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn version_command_execute_list_propagates_create_client_error() {
        let guard = EnvGuard::take();
        let _home = guard.clear_credentials();

        let cmd = VersionCommand {
            command: VersionSubcommands::List(ListCommand {
                project: "PROJ".to_string(),
                released: false,
                unreleased: false,
                archived: false,
                unarchived: false,
                output: OutputFormat::Yaml,
            }),
        };
        assert!(cmd.execute().await.is_err());
    }

    /// Same as above for the `Create` arm: covers `VersionCommand::execute`
    /// (Create), `CreateCommand::execute`, and `create_client()`.
    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn version_command_execute_create_propagates_create_client_error() {
        let guard = EnvGuard::take();
        let _home = guard.clear_credentials();

        let cmd = VersionCommand {
            command: VersionSubcommands::Create(CreateCommand {
                project: "PROJ".to_string(),
                name: "1.0.0".to_string(),
                description: None,
                release_date: None,
                start_date: None,
                released: false,
                archived: false,
            }),
        };
        assert!(cmd.execute().await.is_err());
    }

    #[tokio::test]
    async fn version_command_execute_create_dispatches_through_create_client() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/version"))
            .respond_with(wiremock::ResponseTemplate::new(201).set_body_json(
                serde_json::json!({"id": "100", "name": "1.0.0", "released": false, "archived": false}),
            ))
            .mount(&server)
            .await;

        let cmd = VersionCommand {
            command: VersionSubcommands::Create(CreateCommand {
                project: "PROJ".to_string(),
                name: "1.0.0".to_string(),
                description: None,
                release_date: None,
                start_date: None,
                released: false,
                archived: false,
            }),
        };
        let client = create_client_from(mock_credentials(&server.uri()));
        assert!(cmd.execute_with(client).await.is_ok());
    }

    #[tokio::test]
    async fn version_command_execute_release_dispatches_through_client() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/version/100"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "100", "name": "1.0"})),
            )
            .mount(&server)
            .await;

        let cmd = VersionCommand {
            command: VersionSubcommands::Release(ReleaseCommand {
                version_id: "100".to_string(),
                release_date: Some("2026-04-16".to_string()),
                require_resolved: false,
                move_unfixed_issues_to: None,
                dry_run: false,
            }),
        };
        let client = create_client_from(mock_credentials(&server.uri()));
        assert!(cmd.execute_with(client).await.is_ok());
    }

    #[tokio::test]
    async fn version_command_execute_rename_dispatches_through_client() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/version/100"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "100", "name": "2.0"})),
            )
            .mount(&server)
            .await;

        let cmd = VersionCommand {
            command: VersionSubcommands::Rename(RenameCommand {
                version_id: "100".to_string(),
                name: "2.0".to_string(),
                description: Some("Second release".to_string()),
            }),
        };
        let client = create_client_from(mock_credentials(&server.uri()));
        assert!(cmd.execute_with(client).await.is_ok());
    }

    // ── VersionCommand::execute() end-to-end ───────────────────────
    //
    // Drives the real top-level dispatch arm *and* each subcommand's public
    // execute() wrapper (create_client) — the `execute_with` DI-seam tests
    // above bypass both.

    fn version_put_mock() -> wiremock::Mock {
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/version/10000"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "10000", "name": "1.0"})),
            )
    }

    #[tokio::test]
    async fn version_command_execute_release_drives_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        version_put_mock().mount(&server).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        VersionCommand {
            command: VersionSubcommands::Release(ReleaseCommand {
                version_id: "10000".to_string(),
                release_date: Some("2026-06-01".to_string()),
                require_resolved: false,
                move_unfixed_issues_to: None,
                dry_run: false,
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn version_command_execute_archive_drives_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        version_put_mock().mount(&server).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        VersionCommand {
            command: VersionSubcommands::Archive(ArchiveCommand {
                version_id: "10000".to_string(),
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn version_command_execute_rename_drives_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        version_put_mock().mount(&server).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        VersionCommand {
            command: VersionSubcommands::Rename(RenameCommand {
                version_id: "10000".to_string(),
                name: "2.0".to_string(),
                description: None,
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn version_command_execute_delete_drives_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/version/10000/removeAndSwap",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        // `--force` skips the prompt, so the wrapper's real stdin is not read.
        VersionCommand {
            command: VersionSubcommands::Delete(DeleteCommand {
                version_id: "10000".to_string(),
                move_fix_issues_to: None,
                move_affected_issues_to: None,
                move_custom_fields: Vec::new(),
                force: true,
                dry_run: false,
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    // ── DeleteCommand (confirm-guarded, tested via execute_with_io) ──

    #[tokio::test]
    async fn delete_version_force_calls_delete() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/version/100/removeAndSwap",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _) = create_client_from(mock_credentials(&server.uri())).unwrap();
        let cmd = DeleteCommand {
            version_id: "100".to_string(),
            move_fix_issues_to: None,
            move_affected_issues_to: None,
            move_custom_fields: Vec::new(),
            force: true,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        assert!(String::from_utf8(output)
            .unwrap()
            .contains("Deleted version 100."));
    }

    /// A server whose version `id` is named "1.0", for the read a delete's
    /// prompt and dry run make (rust-works/jiraiya#490).
    async fn server_with_version(id: &str) -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_delete_target(
            &server,
            &format!("/rest/api/3/version/{id}"),
            serde_json::json!({"id": id, "name": "1.0"}),
        )
        .await;
        server
    }

    /// The dry run reads the version to name it, and deletes nothing, even
    /// with `--force`.
    #[tokio::test]
    async fn delete_version_dry_run_names_the_version_and_deletes_nothing() {
        let server = server_with_version("100").await;
        let (client, _) = create_client_from(mock_credentials(&server.uri())).unwrap();
        let cmd = DeleteCommand {
            version_id: "100".to_string(),
            move_fix_issues_to: None,
            move_affected_issues_to: None,
            move_custom_fields: Vec::new(),
            force: true,
            dry_run: true,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert_eq!(out, "Would delete version 100 (1.0).\n");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// rust-works/jiraiya#490: a dry run of a version that does not exist
    /// fails, rather than saying it would delete it.
    #[tokio::test]
    async fn delete_version_dry_run_of_a_missing_version_fails() {
        let server = wiremock::MockServer::start().await;
        let (client, _) = create_client_from(mock_credentials(&server.uri())).unwrap();
        let cmd = DeleteCommand {
            version_id: "99999".to_string(),
            move_fix_issues_to: None,
            move_affected_issues_to: None,
            move_custom_fields: Vec::new(),
            force: false,
            dry_run: true,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        let err = cmd
            .execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Version 99999 does not exist, or you cannot see it"),
            "{err}"
        );
        assert!(output.is_empty());
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// The `Archive` arm of the `execute_with` DI-seam dispatch.
    #[tokio::test]
    async fn version_command_execute_with_archive_dispatches() {
        let server = wiremock::MockServer::start().await;
        version_put_mock().mount(&server).await;
        let cmd = VersionCommand {
            command: VersionSubcommands::Archive(ArchiveCommand {
                version_id: "10000".to_string(),
            }),
        };
        let client = create_client_from(mock_credentials(&server.uri()));
        assert!(cmd.execute_with(client).await.is_ok());
    }

    /// The `Delete` arm of the `execute_with` DI-seam dispatch (`--force`, so
    /// the default-stdin prompt is skipped).
    #[tokio::test]
    async fn version_command_execute_with_delete_dispatches() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/version/10000/removeAndSwap",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let cmd = VersionCommand {
            command: VersionSubcommands::Delete(DeleteCommand {
                version_id: "10000".to_string(),
                move_fix_issues_to: None,
                move_affected_issues_to: None,
                move_custom_fields: Vec::new(),
                force: true,
                dry_run: false,
            }),
        };
        let client = create_client_from(mock_credentials(&server.uri()));
        assert!(cmd.execute_with(client).await.is_ok());
    }

    /// Answering "y" takes the `GuardOutcome::Proceed` arm.
    #[tokio::test]
    async fn delete_version_prompt_yes_calls_delete() {
        let server = server_with_version("10000").await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/version/10000/removeAndSwap",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _) = create_client_from(mock_credentials(&server.uri())).unwrap();
        let cmd = DeleteCommand {
            version_id: "10000".to_string(),
            move_fix_issues_to: None,
            move_affected_issues_to: None,
            move_custom_fields: Vec::new(),
            force: false,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Delete version 10000 (1.0)? [y/N] "));
        assert!(out.contains("Deleted version 10000."));
    }

    /// A failing writer makes the guard's `writeln` fail, covering the `?`
    /// propagation on `guard_destructive_with_io`.
    #[tokio::test]
    async fn delete_version_dry_run_propagates_guard_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = server_with_version("10000").await;
        let (client, _) = create_client_from(mock_credentials(&server.uri())).unwrap();
        let cmd = DeleteCommand {
            version_id: "10000".to_string(),
            move_fix_issues_to: None,
            move_affected_issues_to: None,
            move_custom_fields: Vec::new(),
            force: false,
            dry_run: true,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut writer = FailingWriter;
        let err = cmd
            .execute_with_io(&client, &mut input, &mut writer)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    #[tokio::test]
    async fn delete_version_prompt_no_makes_no_delete() {
        let server = server_with_version("100").await;
        let (client, _) = create_client_from(mock_credentials(&server.uri())).unwrap();
        let cmd = DeleteCommand {
            version_id: "100".to_string(),
            move_fix_issues_to: None,
            move_affected_issues_to: None,
            move_custom_fields: Vec::new(),
            force: false,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(b"n\n".to_vec());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
        assert!(!String::from_utf8(output)
            .unwrap()
            .contains("Deleted version"));
    }

    // ── show / edit / unrelease / unarchive (#163) ─────────────────

    async fn mount_version_details(server: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/version/10000"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "10000", "name": "1.0", "description": "First",
                    "released": false, "archived": false, "overdue": false,
                    "startDate": "2027-01-01"
                })),
            )
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/version/10000/relatedIssueCounts",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issuesFixedCount": 4, "issuesAffectedCount": 1,
                    "issueCountWithCustomFieldsShowingVersion": 2,
                    "customFieldUsage": [{
                        "customFieldId": 10010, "fieldName": "Target release",
                        "issueCountWithVersionInCustomField": 2
                    }]
                })),
            )
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/version/10000/unresolvedIssueCount",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"issuesCount": 4, "issuesUnresolvedCount": 1}),
                ),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn run_show_version_writes_the_counts_as_labelled_lines() {
        let server = wiremock::MockServer::start().await;
        mount_version_details(&server).await;
        let client = mock_client(&server.uri());
        let mut out = Vec::new();
        run_show_version(&client, "10000", &OutputFormat::Table, &mut out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Version 10000: 1.0\n\
             Description: First\n\
             Released:    no\n\
             Archived:    no\n\
             Overdue:     no\n\
             Start:       2027-01-01\n\
             Release:     -\n\
             Issues:      4 (1 unresolved)\n\
             Fixed in:    4\n\
             Affected:    1\n\
             In custom fields: 2\n\
             \x20 Target release (customfield_10010): 2\n"
        );
    }

    #[tokio::test]
    async fn run_show_version_writes_json() {
        let server = wiremock::MockServer::start().await;
        mount_version_details(&server).await;
        let client = mock_client(&server.uri());
        let mut out = Vec::new();
        run_show_version(&client, "10000", &OutputFormat::Json, &mut out)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(json["issue_counts"]["unresolved"], 1);
        assert_eq!(
            json["issue_counts"]["custom_fields"][0]["field_id"],
            "customfield_10010"
        );
    }

    #[test]
    fn version_listing_leaves_out_what_jira_did_not_send() {
        let details = JiraVersionDetails {
            id: "1".to_string(),
            name: "1.0".to_string(),
            description: Some(String::new()),
            project_id: None,
            released: true,
            archived: true,
            overdue: None,
            release_date: Some("2027-02-01".to_string()),
            start_date: None,
            issue_counts: crate::atlassian::jira_types::JiraVersionIssueCounts::default(),
        };
        let listing = version_listing(&details);
        assert_eq!(
            listing.csv_view(),
            "FIELD,VALUE\r\nID,1\r\nName,1.0\r\nReleased,yes\r\nArchived,yes\r\n\
             Start,\r\nRelease,2027-02-01\r\nIssues,0\r\nUnresolved,0\r\nFixed in,0\r\n\
             Affected,0\r\nIn custom fields,0\r\n"
        );
        assert_eq!(
            listing.table_view(),
            "Version 1: 1.0\n\
             Released:    yes\n\
             Archived:    yes\n\
             Start:       -\n\
             Release:     2027-02-01\n\
             Issues:      0 (0 unresolved)\n\
             Fixed in:    0\n\
             Affected:    0\n\
             In custom fields: 0\n"
        );
    }

    fn unresolved_mock(unresolved: u64) -> wiremock::Mock {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/version/10000/unresolvedIssueCount",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"issuesCount": 3, "issuesUnresolvedCount": unresolved}),
            ))
    }

    #[tokio::test]
    async fn run_release_version_warns_on_stderr_about_unresolved_issues() {
        let server = wiremock::MockServer::start().await;
        unresolved_mock(2).mount(&server).await;
        version_put_mock().expect(1).mount(&server).await;
        let client = mock_client(&server.uri());
        let (mut out, mut err) = (Vec::new(), Vec::new());
        run_release_version(
            &client, "10000", None, false, None, false, &mut out, &mut err,
        )
        .await
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "Released version 10000.\n");
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "Warning: Version 10000 still has 2 unresolved issues.\n"
        );
    }

    #[tokio::test]
    async fn run_release_version_with_everything_resolved_is_quiet() {
        let server = wiremock::MockServer::start().await;
        unresolved_mock(0).mount(&server).await;
        version_put_mock().expect(1).mount(&server).await;
        let client = mock_client(&server.uri());
        let (mut out, mut err) = (Vec::new(), Vec::new());
        run_release_version(
            &client, "10000", None, true, None, false, &mut out, &mut err,
        )
        .await
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "Released version 10000.\n");
        assert!(err.is_empty());
    }

    #[tokio::test]
    async fn release_requiring_resolution_refuses_without_updating() {
        let server = wiremock::MockServer::start().await;
        unresolved_mock(2).mount(&server).await;
        version_put_mock().expect(0).mount(&server).await;
        let cmd = VersionCommand {
            command: VersionSubcommands::Release(ReleaseCommand {
                version_id: "10000".to_string(),
                release_date: None,
                require_resolved: true,
                move_unfixed_issues_to: None,
                dry_run: false,
            }),
        };
        let client = create_client_from(mock_credentials(&server.uri()));
        let err = cmd.execute_with(client).await.unwrap_err();
        assert!(
            err.to_string().contains("2 of its 3 issues are unresolved"),
            "{err}"
        );
    }

    #[test]
    fn parse_field_move_splits_field_and_version() {
        assert_eq!(
            parse_field_move(" customfield_10010 = 10001 ").unwrap(),
            ("customfield_10010".to_string(), "10001".to_string())
        );
        for bad in ["customfield_10010", "=10001", "customfield_10010="] {
            let err = parse_field_move(bad).unwrap_err();
            assert!(err.contains("expected FIELD=VERSION"), "{err}");
        }
    }

    #[test]
    fn version_cli_parses_the_new_flags() {
        let delete = DeleteCommand::try_parse_from([
            "delete",
            "10000",
            "--move-custom-field",
            "customfield_10010=10001",
            "--move-custom-field",
            "10011=10002",
        ])
        .unwrap();
        assert_eq!(
            delete.move_custom_fields,
            [
                ("customfield_10010".to_string(), "10001".to_string()),
                ("10011".to_string(), "10002".to_string())
            ]
        );
        assert!(VersionCommand::try_parse_from([
            "version",
            "delete",
            "1",
            "--move-custom-field",
            "x"
        ])
        .is_err());
        // `edit` needs something to change.
        assert!(VersionCommand::try_parse_from(["version", "edit", "10000"]).is_err());
        assert!(VersionCommand::try_parse_from([
            "version",
            "edit",
            "10000",
            "--start-date",
            "2027-01-01"
        ])
        .is_ok());
        let cmd = VersionCommand::try_parse_from(["version", "release", "1", "--require-resolved"])
            .unwrap();
        assert!(matches!(
            cmd.command,
            VersionSubcommands::Release(ReleaseCommand {
                require_resolved: true,
                ..
            })
        ));
    }

    fn put_with_body(body: serde_json::Value) -> wiremock::Mock {
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/version/10000"))
            .and(wiremock::matchers::body_json(body))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "10000", "name": "1.0"})),
            )
            .expect(1)
    }

    #[tokio::test]
    async fn version_command_edit_unrelease_unarchive_show_send_their_requests() {
        let server = wiremock::MockServer::start().await;
        put_with_body(serde_json::json!({
            "name": "1.1", "description": "Patch",
            "startDate": "2027-01-01", "releaseDate": "2027-01-31"
        }))
        .mount(&server)
        .await;
        put_with_body(serde_json::json!({"released": false}))
            .mount(&server)
            .await;
        put_with_body(serde_json::json!({"archived": false}))
            .mount(&server)
            .await;
        mount_version_details(&server).await;

        for command in [
            VersionSubcommands::Edit(EditCommand {
                version_id: "10000".to_string(),
                name: Some("1.1".to_string()),
                description: Some("Patch".to_string()),
                start_date: Some("2027-01-01".to_string()),
                release_date: Some("2027-01-31".to_string()),
                clear_start_date: false,
                clear_release_date: false,
            }),
            VersionSubcommands::Unrelease(UnreleaseCommand {
                version_id: "10000".to_string(),
            }),
            VersionSubcommands::Unarchive(UnarchiveCommand {
                version_id: "10000".to_string(),
            }),
            VersionSubcommands::Show(ShowCommand {
                version_id: "10000".to_string(),
                output: OutputFormat::Yaml,
            }),
        ] {
            let client = create_client_from(mock_credentials(&server.uri()));
            VersionCommand { command }
                .execute_with(client)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn version_command_execute_new_commands_drive_create_client() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        version_put_mock().mount(&server).await;
        mount_version_details(&server).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        for command in [
            VersionSubcommands::Edit(EditCommand {
                version_id: "10000".to_string(),
                name: None,
                description: Some("d".to_string()),
                start_date: None,
                release_date: None,
                clear_start_date: false,
                clear_release_date: false,
            }),
            VersionSubcommands::Unrelease(UnreleaseCommand {
                version_id: "10000".to_string(),
            }),
            VersionSubcommands::Unarchive(UnarchiveCommand {
                version_id: "10000".to_string(),
            }),
            VersionSubcommands::Show(ShowCommand {
                version_id: "10000".to_string(),
                output: OutputFormat::Json,
            }),
        ] {
            VersionCommand { command }.execute().await.unwrap();
        }
    }

    fn edit_command(args: &[&str]) -> std::result::Result<EditCommand, clap::Error> {
        EditCommand::try_parse_from(["edit", "10000"].iter().chain(args))
    }

    #[test]
    fn edit_takes_a_clear_flag_as_a_change() {
        for flag in ["--clear-start-date", "--clear-release-date"] {
            assert!(edit_command(&[flag]).is_ok(), "{flag}");
        }
        // Each date can be removed while the other is set.
        assert!(edit_command(&["--clear-start-date", "--release-date", "2027-01-31"]).is_ok());
        assert!(edit_command(&["--clear-release-date", "--start-date", "2027-01-01"]).is_ok());
    }

    #[test]
    fn edit_refuses_a_date_and_its_removal() {
        for field in ["start-date", "release-date"] {
            let set = format!("--{field}");
            let clear = format!("--clear-{field}");
            let err = edit_command(&[&set, "2027-01-01", &clear])
                .err()
                .unwrap()
                .to_string();
            assert!(err.contains("cannot be used with"), "{err}");

            // And for a command built without clap.
            let mut command = edit_command(&[&clear]).unwrap();
            command.start_date = Some("2027-01-01".to_string());
            command.release_date = Some("2027-01-01".to_string());
            let err = command.edit().unwrap_err().to_string();
            assert_eq!(err, format!("Pass --{field} or --clear-{field}, not both"));
        }
    }

    #[tokio::test]
    async fn edit_sends_a_removed_date_as_null() {
        let server = wiremock::MockServer::start().await;
        put_with_body(serde_json::json!({
            "description": "d", "startDate": null, "releaseDate": null
        }))
        .mount(&server)
        .await;
        let command = edit_command(&[
            "--description",
            "d",
            "--clear-start-date",
            "--clear-release-date",
        ])
        .unwrap();
        let client = create_client_from(mock_credentials(&server.uri()));
        command.execute_with(client).await.unwrap();
    }

    #[tokio::test]
    async fn delete_version_forwards_custom_field_moves() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/version/10000/removeAndSwap",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "moveFixIssuesTo": 10001,
                "customFieldReplacementList": [{"customFieldId": 10010, "moveTo": 10002}]
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let (client, _) = create_client_from(mock_credentials(&server.uri())).unwrap();
        let cmd = DeleteCommand {
            version_id: "10000".to_string(),
            move_fix_issues_to: Some("10001".to_string()),
            move_affected_issues_to: None,
            move_custom_fields: vec![("customfield_10010".to_string(), "10002".to_string())],
            force: true,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn delete_version_dry_run_refuses_what_the_delete_would_refuse() {
        let (client, _) = create_client_from(mock_credentials("http://127.0.0.1:1")).unwrap();
        let cmd = DeleteCommand {
            version_id: "100".to_string(),
            move_fix_issues_to: Some("1.2".to_string()),
            move_affected_issues_to: None,
            move_custom_fields: Vec::new(),
            force: false,
            dry_run: true,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        let err = cmd
            .execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("numeric version ID"), "{err}");
        assert!(output.is_empty());
    }

    #[tokio::test]
    async fn run_show_version_writes_jsonl_and_reports_a_failed_write() {
        use crate::test_support::failing_io::FailingWriter;
        let server = wiremock::MockServer::start().await;
        mount_version_details(&server).await;
        let client = mock_client(&server.uri());
        let mut out = Vec::new();
        run_show_version(&client, "10000", &OutputFormat::Jsonl, &mut out)
            .await
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 1);
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(json["issue_counts"]["fixed"], 4);

        let err = run_show_version(&client, "10000", &OutputFormat::Table, &mut FailingWriter)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("simulated write failure"),
            "{err}"
        );
    }

    #[test]
    fn version_listing_keeps_a_long_description_under_its_label() {
        let details = JiraVersionDetails {
            id: "1".to_string(),
            name: "1.0\nReleased: yes".to_string(),
            description: Some("x\r\nReleased:    yes".to_string()),
            project_id: None,
            released: false,
            archived: false,
            overdue: None,
            release_date: None,
            start_date: None,
            issue_counts: crate::atlassian::jira_types::JiraVersionIssueCounts::default(),
        };
        let text = version_listing(&details).table_view();
        assert!(
            text.starts_with(
                "Version 1: 1.0 Released: yes\n\
                 Description: x\n             Released:    yes\n\
                 Released:    no\n"
            ),
            "{text}"
        );
    }

    /// rust-works/jiraiya#728: nothing is deleted when the version changed while
    /// the question waited.
    #[tokio::test]
    async fn a_version_changed_while_asked_is_not_deleted() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_changed_target(
            &server,
            "/rest/api/3/version/10000",
            serde_json::json!({"id": "10000", "name": "1.0"}),
            serde_json::json!({"id": "10000", "name": "2.0"}),
        )
        .await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let cmd = DeleteCommand {
            version_id: "10000".to_string(),
            move_fix_issues_to: None,
            move_affected_issues_to: None,
            move_custom_fields: Vec::new(),
            force: false,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        let err = cmd
            .execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("Version 10000 was not deleted: its name changed"),
            "{err}"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    // ── release --move-unfixed-issues-to & --dry-run, and merge (#765) ──

    #[test]
    fn release_and_merge_cli_parse_and_reject_conflicting_flags() {
        let release = ReleaseCommand::try_parse_from([
            "release",
            "10000",
            "--move-unfixed-issues-to",
            "10001",
            "--dry-run",
        ])
        .unwrap();
        assert_eq!(release.move_unfixed_issues_to.as_deref(), Some("10001"));
        assert!(release.dry_run);
        assert!(ReleaseCommand::try_parse_from([
            "release",
            "10000",
            "--require-resolved",
            "--move-unfixed-issues-to",
            "10001",
        ])
        .is_err());

        let merge = MergeCommand::try_parse_from([
            "merge",
            "10000",
            "--into",
            "10001",
            "--force",
            "--dry-run",
        ])
        .unwrap();
        assert_eq!(merge.version_id, "10000");
        assert_eq!(merge.move_issues_to, "10001");
        assert!(merge.force);
        assert!(merge.dry_run);
        assert!(MergeCommand::try_parse_from(["merge", "10000"]).is_err());
    }

    #[tokio::test]
    async fn run_release_version_moves_unfixed_issues_and_supports_dry_run() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/version/10000"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "10000", "name": "1.0"})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/version/10001"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "10001", "name": "1.1"})),
            )
            .mount(&server)
            .await;
        unresolved_mock(2).mount(&server).await;

        let client = mock_client(&server.uri());
        // Dry run moving unresolved issues prints preview and sends no PUT.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        run_release_version(
            &client,
            "10000",
            Some("2027-02-01"),
            false,
            Some("10001"),
            true,
            &mut out,
            &mut err,
        )
        .await
        .unwrap();
        let preview_out = String::from_utf8(out).unwrap();
        assert!(
            preview_out.starts_with(
                "Would release version 10000 (1.0), moving 2 unresolved issues to version 10001 (1.1).\n\n\
                 PUT /rest/api/3/version/10000\n"
            ),
            "{preview_out}"
        );
        assert!(
            preview_out.contains("\"moveUnfixedIssuesTo\""),
            "{preview_out}"
        );
        assert!(err.is_empty());
        assert!(crate::test_support::writes_sent(&server).await.is_empty());

        // Dry run without move target prints warning to stderr when unresolved remain.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        run_release_version(
            &client, "10000", None, false, None, true, &mut out, &mut err,
        )
        .await
        .unwrap();
        assert!(String::from_utf8(out)
            .unwrap()
            .starts_with("Would release version 10000 (1.0).\n\nPUT /rest/api/3/version/10000\n"));
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "Warning: Version 10000 still has 2 unresolved issues.\n"
        );

        // Real release with move target sends PUT and prints moved count.
        put_with_body(serde_json::json!({
            "released": true,
            "moveUnfixedIssuesTo": format!("{}/rest/api/3/version/10001", server.uri()),
        }))
        .mount(&server)
        .await;
        let (mut out, mut err) = (Vec::new(), Vec::new());
        run_release_version(
            &client,
            "10000",
            None,
            false,
            Some("10001"),
            false,
            &mut out,
            &mut err,
        )
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Released version 10000 (moved 2 unresolved issues to version 10001 (1.1)).\n"
        );
        assert!(err.is_empty());
    }

    async fn server_with_two_versions() -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        for (id, name) in [("10000", "1.0"), ("10001", "1.1")] {
            crate::test_support::mount_delete_target(
                &server,
                &format!("/rest/api/3/version/{id}"),
                serde_json::json!({"id": id, "name": name}),
            )
            .await;
        }
        server
    }

    #[tokio::test]
    async fn merge_version_force_and_dispatch_paths() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/version/10000/mergeto/10001",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(2)
            .mount(&server)
            .await;

        // DI-seam dispatch.
        let client = create_client_from(mock_credentials(&server.uri()));
        VersionCommand {
            command: VersionSubcommands::Merge(MergeCommand {
                version_id: "10000".to_string(),
                move_issues_to: "10001".to_string(),
                force: true,
                dry_run: false,
            }),
        }
        .execute_with(client)
        .await
        .unwrap();

        // Production execute() dispatch.
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        VersionCommand {
            command: VersionSubcommands::Merge(MergeCommand {
                version_id: "10000".to_string(),
                move_issues_to: "10001".to_string(),
                force: true,
                dry_run: false,
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn merge_command_execute_propagates_create_client_error() {
        let guard = EnvGuard::take();
        let _home = guard.clear_credentials();

        let cmd = VersionCommand {
            command: VersionSubcommands::Merge(MergeCommand {
                version_id: "10000".to_string(),
                move_issues_to: "10001".to_string(),
                force: true,
                dry_run: false,
            }),
        };
        assert!(cmd.execute().await.is_err());
    }

    #[tokio::test]
    async fn merge_version_dry_run_and_prompt_flows() {
        let server = server_with_two_versions().await;
        let (client, _) = create_client_from(mock_credentials(&server.uri())).unwrap();

        // Dry run wins over force, names both versions, and sends no PUT.
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        MergeCommand {
            version_id: "10000".to_string(),
            move_issues_to: "10001".to_string(),
            force: true,
            dry_run: true,
        }
        .execute_with_io(&client, &mut input, &mut output)
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "Would merge version 10000 (1.0) into version 10001 (1.1), deleting version 10000.\n"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());

        // Declining the prompt makes no merge.
        let mut input = std::io::Cursor::new(b"n\n".to_vec());
        let mut output = Vec::<u8>::new();
        MergeCommand {
            version_id: "10000".to_string(),
            move_issues_to: "10001".to_string(),
            force: false,
            dry_run: false,
        }
        .execute_with_io(&client, &mut input, &mut output)
        .await
        .unwrap();
        assert!(!String::from_utf8(output)
            .unwrap()
            .contains("Merged version"));
        assert!(crate::test_support::writes_sent(&server).await.is_empty());

        // Answering "y" rechecks both versions and sends PUT.
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/version/10000/mergeto/10001",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        MergeCommand {
            version_id: "10000".to_string(),
            move_issues_to: "10001".to_string(),
            force: false,
            dry_run: false,
        }
        .execute_with_io(&client, &mut input, &mut output)
        .await
        .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains(
            "Merge version 10000 (1.0) into version 10001 (1.1), deleting version 10000? [y/N] "
        ));
        assert!(out.contains("Merged version 10000 into version 10001."));
    }

    #[tokio::test]
    async fn merge_version_refuses_bad_input_missing_versions_and_changed_targets() {
        let (offline, _) = create_client_from(mock_credentials("http://127.0.0.1:1")).unwrap();
        for (source, into) in [("10000", "1.1"), ("10000", "10000"), ("../x", "10001")] {
            let mut input = std::io::Cursor::new(Vec::<u8>::new());
            let mut output = Vec::<u8>::new();
            assert!(MergeCommand {
                version_id: source.to_string(),
                move_issues_to: into.to_string(),
                force: false,
                dry_run: true,
            }
            .execute_with_io(&offline, &mut input, &mut output)
            .await
            .is_err());
        }

        // Missing target version fails dry run with `nothing was merged`.
        let server = server_with_version("10000").await;
        let (client, _) = create_client_from(mock_credentials(&server.uri())).unwrap();
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        let err = MergeCommand {
            version_id: "10000".to_string(),
            move_issues_to: "99999".to_string(),
            force: false,
            dry_run: true,
        }
        .execute_with_io(&client, &mut input, &mut output)
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.starts_with(
                "Version 99999 does not exist, or you cannot see it, so nothing was merged"
            ),
            "{err}"
        );

        // Destination version changing while asked stops the merge.
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_delete_target(
            &server,
            "/rest/api/3/version/10000",
            serde_json::json!({"id": "10000", "name": "1.0"}),
        )
        .await;
        crate::test_support::mount_changed_target(
            &server,
            "/rest/api/3/version/10001",
            serde_json::json!({"id": "10001", "name": "1.1"}),
            serde_json::json!({"id": "10001", "name": "2.0"}),
        )
        .await;
        let (client, _) = create_client_from(mock_credentials(&server.uri())).unwrap();
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        let err = MergeCommand {
            version_id: "10000".to_string(),
            move_issues_to: "10001".to_string(),
            force: false,
            dry_run: false,
        }
        .execute_with_io(&client, &mut input, &mut output)
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.starts_with("Version 10001 was not merged: its name changed"),
            "{err}"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());

        // Output write errors propagate on both dry-run release and merge.
        struct FailingWriter;
        impl std::io::Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("write failed"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let server = server_with_two_versions().await;
        unresolved_mock(0).mount(&server).await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/version/10000/mergeto/10001",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let (client, _) = create_client_from(mock_credentials(&server.uri())).unwrap();
        let (mut bad_out, mut err_buf) = (FailingWriter, Vec::new());
        assert!(run_release_version(
            &client,
            " 10000 ",
            None,
            false,
            None,
            true,
            &mut bad_out,
            &mut err_buf
        )
        .await
        .is_err());
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        assert!(MergeCommand {
            version_id: "10000".to_string(),
            move_issues_to: "10001".to_string(),
            force: true,
            dry_run: false,
        }
        .execute_with_io(&client, &mut input, &mut FailingWriter)
        .await
        .is_err());
    }

    #[tokio::test]
    async fn related_work_subcommand_lists_items_and_handles_empty() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/version/10000/relatedwork",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {
                        "relatedWorkId": "rw-1",
                        "category": "Documentation",
                        "title": "Release Guide",
                        "url": "https://example.atlassian.net/wiki/spaces/DOCS/pages/1",
                        "issueId": 10055
                    },
                    {
                        "relatedWorkId": null,
                        "category": "Communication",
                        "title": "Release notes",
                        "url": null
                    }
                ])),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/version/10001/relatedwork",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let mut out = Vec::new();
        run_related_work(&client, "10000", &OutputFormat::Table, &mut out)
            .await
            .unwrap();
        let table = String::from_utf8(out).unwrap();
        assert!(table.contains("rw-1"), "{table}");
        assert!(table.contains("Documentation"), "{table}");
        assert!(table.contains("Release Guide"), "{table}");
        assert!(table.contains("10055"), "{table}");

        let mut jsonl = Vec::new();
        run_related_work(&client, "10000", &OutputFormat::Jsonl, &mut jsonl)
            .await
            .unwrap();
        let jsonl = String::from_utf8(jsonl).unwrap();
        assert!(jsonl.contains("\"related_work_id\":\"rw-1\""), "{jsonl}");

        let mut empty_out = Vec::new();
        run_related_work(&client, "10001", &OutputFormat::Table, &mut empty_out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(empty_out).unwrap(),
            "No related work found.\n"
        );

        // Full VersionCommand::execute_with dispatch and client error propagation.
        VersionCommand {
            command: VersionSubcommands::RelatedWork(RelatedWorkCommand {
                version_id: "10000".to_string(),
                output: OutputFormat::Yaml,
            }),
        }
        .execute_with(Ok((mock_client(&server.uri()), server.uri())))
        .await
        .unwrap();

        assert!(RelatedWorkCommand {
            version_id: "10000".to_string(),
            output: OutputFormat::Table,
        }
        .execute_with(Err(anyhow::anyhow!("no credentials")))
        .await
        .is_err());
    }

    #[tokio::test]
    async fn release_notes_subcommand_formats_and_writes_file() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/version/10000"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "10000",
                    "name": "2.0.0",
                    "description": "Major release",
                    "released": true,
                    "archived": false,
                    "releaseDate": "2026-04-01"
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [
                        {
                            "key": "PROJ-7",
                            "fields": {
                                "summary": "Ship release notes",
                                "status": {"name": "Done"},
                                "issuetype": {"name": "Story"}
                            }
                        }
                    ]
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/version/10000/relatedwork",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let jfm_path = dir.path().join("notes.md");
        let yaml_path = dir.path().join("notes.yaml");
        let json_path = dir.path().join("notes.json");

        for (format, path) in [
            (ReleaseNotesFormat::Jfm, &jfm_path),
            (ReleaseNotesFormat::Yaml, &yaml_path),
            (ReleaseNotesFormat::Json, &json_path),
        ] {
            VersionCommand {
                command: VersionSubcommands::ReleaseNotes(ReleaseNotesCommand {
                    version_id: "10000".to_string(),
                    group_by: ReleaseNotesGroupBy::Type,
                    resolved_only: false,
                    no_related_work: false,
                    limit: 0,
                    format,
                    out_file: Some(path.to_string_lossy().into_owned()),
                }),
            }
            .execute_with(Ok((mock_client(&server.uri()), server.uri())))
            .await
            .unwrap();
        }

        let jfm = std::fs::read_to_string(&jfm_path).unwrap();
        assert!(jfm.contains("# Release notes: 2.0.0"), "{jfm}");
        assert!(jfm.contains("PROJ-7"), "{jfm}");

        let yaml = std::fs::read_to_string(&yaml_path).unwrap();
        assert!(yaml.contains("name: 2.0.0"), "{yaml}");
        assert!(yaml.contains("markdown:"), "{yaml}");

        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&json_path).unwrap()).unwrap();
        assert_eq!(json["version"]["name"], "2.0.0");
        assert_eq!(json["issue_count"], 1);

        // Stdout path and error propagation.
        VersionCommand {
            command: VersionSubcommands::ReleaseNotes(ReleaseNotesCommand {
                version_id: "10000".to_string(),
                group_by: ReleaseNotesGroupBy::Status,
                resolved_only: false,
                no_related_work: true,
                limit: 10,
                format: ReleaseNotesFormat::Jfm,
                out_file: None,
            }),
        }
        .execute_with(Ok((mock_client(&server.uri()), server.uri())))
        .await
        .unwrap();

        assert!(ReleaseNotesCommand {
            version_id: "10000".to_string(),
            group_by: ReleaseNotesGroupBy::Type,
            resolved_only: false,
            no_related_work: false,
            limit: 0,
            format: ReleaseNotesFormat::Jfm,
            out_file: None,
        }
        .execute_with(Err(anyhow::anyhow!("no credentials")))
        .await
        .is_err());

        // Exercise `VersionCommand::execute` -> `{RelatedWork,ReleaseNotes}Command::execute`.
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        VersionCommand {
            command: VersionSubcommands::RelatedWork(RelatedWorkCommand {
                version_id: "10000".to_string(),
                output: OutputFormat::Yaml,
            }),
        }
        .execute()
        .await
        .unwrap();
        VersionCommand {
            command: VersionSubcommands::ReleaseNotes(ReleaseNotesCommand {
                version_id: "10000".to_string(),
                group_by: ReleaseNotesGroupBy::Type,
                resolved_only: false,
                no_related_work: true,
                limit: 0,
                format: ReleaseNotesFormat::Jfm,
                out_file: None,
            }),
        }
        .execute()
        .await
        .unwrap();
    }
}
