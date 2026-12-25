//! JIRA CLI subcommands.

pub(crate) mod archive;
pub(crate) mod assign;
pub(crate) mod attachment;
pub(crate) mod backlog;
pub(crate) mod board;
pub(crate) mod bulk;
pub(crate) mod changelog;
pub(crate) mod clone;
pub(crate) mod comment;
pub(crate) mod comment_audience;
pub(crate) mod component;
pub(crate) mod create;
pub(crate) mod dashboard;
pub(crate) mod delete;
pub(crate) mod dev;
pub(crate) mod edit;
pub(crate) mod edit_meta;
pub(crate) mod epic;
pub(crate) mod field;
pub(crate) mod field_admin;
pub(crate) mod filter;
pub(crate) mod form;
pub(crate) mod group;
pub(crate) mod jql;
pub(crate) mod label;
pub(crate) mod link;
pub(crate) mod move_issue;
pub(crate) mod notify;
pub(crate) mod open;
pub(crate) mod patch;
pub(crate) mod permissions;
pub(crate) mod pick;
pub(crate) mod priority;
pub(crate) mod project;
pub(crate) mod project_admin;
pub(crate) mod property;
pub(crate) mod rank;
pub(crate) mod read;
pub(crate) mod resolution;
pub(crate) mod scheme;
pub(crate) mod scheme_write;
pub(crate) mod screen;
pub(crate) mod screen_admin;
pub(crate) mod screen_scheme;
pub(crate) mod search;
pub(crate) mod sprint;
pub(crate) mod sprint_report;
pub(crate) mod time_in_status;
pub(crate) mod transition;
pub(crate) mod user;
pub(crate) mod version;
pub(crate) mod visibility;
pub(crate) mod vote;
pub(crate) mod watcher;
pub(crate) mod wiki;
pub(crate) mod workflow;
pub(crate) mod workflow_write;
pub(crate) mod worklog;
pub(crate) mod write;

use anyhow::Result;
use clap::{Parser, Subcommand};

/// JIRA issue management, search, agile boards, and more.
#[derive(Parser)]
pub struct JiraCommand {
    /// The JIRA subcommand to execute.
    #[command(subcommand)]
    pub command: JiraSubcommands,

    /// `--instance`, inherited by every JIRA subcommand.
    #[command(flatten)]
    pub instance: super::InstanceArg,
}

/// JIRA subcommands.
#[derive(Subcommand)]
pub enum JiraSubcommands {
    /// Fetches JIRA issues and outputs them as JFM markdown or ADF JSON (mirrors the `jira_read` and `jira_read_many` MCP tools).
    ///
    /// Several keys are read together, up to 100 per request (Jira Cloud
    /// only). JFM output is each issue's document in turn, separated by a
    /// blank line, and `--format adf` gives a JSON array of `{key, adf}`. A
    /// key that cannot be read does not stop the others: the issues that
    /// were read are still output, each failed key is named with its reason
    /// (and has an `{key, error}` entry in ADF output), and the command exits
    /// non-zero. Repeated keys are read once.
    ///
    /// In JFM output, `assignee` and `reporter` are display names, each followed
    /// by the person's account ID (`assignee_account_id`, `reporter_account_id`);
    /// editing `assignee_account_id` reassigns the issue on `jira write`, and
    /// editing `reporter_account_id` changes its reporter. A user-valued field
    /// from `--fields` is `{name, account_id}` in JFM (a list of them for a
    /// multi-user field); with `--format adf` it is Jira's raw user object.
    ///
    /// `--section` outputs only the section under one heading of one issue's
    /// description (or, with `--field`, of one rich-text field), which `jira
    /// patch --section` takes back and `jira write` refuses. It records a
    /// digest of the section's body, so that putting it back is refused if the
    /// section has changed since.
    Read(read::ReadCommand),
    /// Opens a JIRA issue in the web browser, or prints its URL.
    ///
    /// The URL is built from the instance URL and no request is sent. With
    /// `--print` (or `--no-browser`), or when there is no display to open it
    /// on (an SSH session on macOS or Windows, or neither `DISPLAY` nor
    /// `WAYLAND_DISPLAY` set on Linux), the URL is printed instead.
    Open(open::OpenCommand),
    /// Pushes content to a JIRA issue (mirrors the `jira_write` MCP tool).
    ///
    /// With a JFM document, the body becomes the description and every writable
    /// frontmatter field that differs from the issue (summary, labels, priority,
    /// issue_type, parent, assignee, custom_fields) is applied too. Read-only
    /// fields such as status are reported, and unknown frontmatter keys are
    /// rejected.
    Write(write::WriteCommand),
    /// Edits one section of a JIRA issue's description or rich-text field in place (mirrors the `jira_patch` MCP tool).
    ///
    /// Replaces the body under a heading, appends to it, or replaces text,
    /// leaving the rest of the ADF identical. By default the description is
    /// edited and only the description is sent; `--field` selects a rich-text
    /// custom field or `Environment` instead and sends only that field.
    /// `--dry-run` shows the change as a diff.
    ///
    /// JIRA cannot refuse an update made on a stale read, so the target body is
    /// read again just before the update, and the edit refused if it has changed
    /// since it was made. A change made between that read and the update is still
    /// overwritten.
    ///
    /// A section as `jira read --section` (with `--field` for a field) gives it
    /// can be put back, edited. A replace with it is refused if the section has
    /// changed since it was read, unless `--overwrite-changed-section` is given.
    /// A read with no `digest` in its frontmatter cannot be checked: it replaces
    /// the section, with a warning.
    Patch(patch::PatchCommand),
    /// Interactive fetch-edit-push cycle for a JIRA issue.
    Edit(edit::EditCommand),
    /// Shows the edit-screen fields and allowed values for a JIRA issue (mirrors the `jira_edit_meta` MCP tool).
    ///
    /// Lists every field that the issue's edit screen accepts, required fields
    /// first, with its field ID, schema type, display name and allowed values.
    /// Use `--search` to filter by name or field ID, and `-o yaml` or `-o json`
    /// for full metadata including supported operations (`set`, `add`, `remove`),
    /// option IDs, cascading-select children and default values.
    EditMeta(edit_meta::EditMetaCommand),
    /// Searches JIRA issues using JQL (mirrors the `jira_search` MCP tool).
    Search(search::SearchCommand),
    /// Suggests JIRA Cloud issues from partial text or a key (mirrors the `jira_pick` MCP tool).
    ///
    /// Uses Jira's issue picker to return grouped suggestions (such as History
    /// Search and Current Search). Omit QUERY to see recent history. Use
    /// `--jql`, `--project` (key or numeric ID) and `--exclude-issue` to narrow
    /// suggestions, and `--no-subtasks` / `--no-subtask-parent` to hide
    /// subtasks or their parent. Jira Cloud only.
    Pick(pick::PickCommand),
    /// Checks JQL queries and looks up their fields, functions and values.
    Jql(jql::JqlCommand),
    /// Creates a new JIRA issue (mirrors the `jira_create` MCP tool).
    ///
    /// Metadata is resolved with this precedence: CLI flags first, then JFM
    /// frontmatter, then a derived or default value. Flags always win.
    ///
    /// Frontmatter is optional. A file with no `---` block is treated entirely as
    /// the issue body, with every field taken from flags (the same way the MCP
    /// `jira_create` tool works) — so `--project` and `--summary` (plus an
    /// optional `--type`) are enough to create an issue from a plain markdown
    /// body. No `instance` is needed: the target is taken from auth config.
    Create(create::CreateCommand),
    /// Clones a JIRA issue, optionally with its sub-tasks, links and attachments (mirrors the `jira_clone` MCP tool).
    ///
    /// Prints a YAML report of the issues created, the links made and the
    /// attachments copied; warnings go to standard error.
    Clone(clone::CloneCommand),
    /// Lists or executes workflow transitions on a JIRA issue.
    Transition(transition::TransitionCommand),
    /// Assigns a JIRA issue, unassigns it, or gives it the project's default assignee (mirrors the `jira_assign` MCP tool).
    ///
    /// USER is a display name or email, looked up among the users who can be
    /// assigned the issue (an app account is found too); an account ID, sent
    /// as written; `me`; `none`, which unassigns the issue; or `default`, the
    /// project's default assignee. A name or email that several users match
    /// is refused, with each of them listed. `--dry-run` shows the request
    /// without sending it: it looks up a name, email or `me`, but with an
    /// account ID, `none` or `default` it checks nothing, not even that the
    /// issue exists. On Jira Server and Data Center the user is named by user
    /// name, and a value other than `me`, `none` and `default` is looked up.
    Assign(assign::AssignCommand),
    /// Manages comments on a JIRA issue.
    Comment(comment::CommentCommand),
    /// Emails people about a JIRA issue without adding a comment (mirrors the `jira_notify` MCP tool).
    ///
    /// The body is JFM, read from FILE or standard input, and is sent both as
    /// plain text and as HTML, rendered from it. Name the recipients with
    /// `--to` (the issue's reporter, assignee, watchers or voters), `--user`
    /// (an account ID, or on Server/Data Center a user name) and `--group` (a
    /// group name). Jira queues the email and
    /// reports no delivery result, and it skips recipients who may not see the
    /// issue. `--dry-run` shows the request and sends nothing.
    Notify(notify::NotifyCommand),
    /// Deletes a JIRA issue (mirrors the `jira_delete` MCP tool).
    Delete(delete::DeleteCommand),
    /// Archives issues, by key or by JQL (mirrors the `jira_archive` MCP tool).
    ///
    /// An archived issue is hidden from search and boards; `jira unarchive`
    /// brings it back, and its sub-tasks go with it. By key, at most 1,000
    /// issues are archived at once, and the command fails if Jira did not
    /// archive them all. With `--jql`, it first says how many issues the query
    /// matches and names some, then Jira archives up to 100,000 of them as a
    /// task: pass `--wait`, or see how it went with `jira archive-status`. Asks
    /// first unless `--force`. Requires the Jira administrator permission and
    /// a Premium or Enterprise plan. Jira Cloud only. Not tested against a
    /// site: Atlassian marks the API experimental.
    Archive(archive::ArchiveCommand),
    /// Brings archived issues back, by key (mirrors the `jira_unarchive` MCP tool).
    ///
    /// At most 1,000 issues at once; the command fails if Jira did not
    /// unarchive them all. Asks first unless `--force`. Requires the Jira
    /// administrator permission and a Premium or Enterprise plan. Jira Cloud
    /// only. Not tested against a site.
    Unarchive(archive::UnarchiveCommand),
    /// Shows how an archiving or export task went (mirrors the `jira_archive_status` MCP tool).
    ///
    /// Fails for a task that failed or did not archive every issue. Jira
    /// Cloud only.
    ArchiveStatus(archive::ArchiveStatusCommand),
    /// Has Jira email a CSV file of archived issues (mirrors the `jira_export_archived` MCP tool).
    ///
    /// No file is written by jiraiya: Jira emails a link to the account that
    /// asked, when the file is ready. Without filters it exports every
    /// archived issue on the site. Only system fields and who archived each
    /// issue and when are in the file. Asks first unless `--force`. Requires
    /// the Jira administrator permission and a Premium or Enterprise plan.
    /// Jira Cloud only. Not tested against a site.
    ExportArchived(archive::ExportArchivedCommand),
    /// Moves issues to another project, issue type or parent (mirrors the `jira_move` MCP tool).
    ///
    /// Runs as a Jira bulk move, which changes what a field edit cannot: the
    /// project, an issue type the edit screen rejects, or a sub-task into a
    /// standard issue and back. Field values are kept, statuses the destination
    /// workflow lacks go to its initial status, and subtasks follow their
    /// parent, unless `--status-map` or `--field` say otherwise. An issue
    /// converted to a subtask type takes its subtasks along, to be under
    /// `--parent` too.
    ///
    /// The prompt and `--dry-run` name the subtasks of the selected issues and
    /// say what will happen to them: where they end up, and for a move to
    /// another project, which go to an initial status, what is cleared, and
    /// which required fields they leave empty, for which Jira refuses the
    /// move. `--force` without `--dry-run` does not read them.
    Move(move_issue::MoveCommand),
    /// Applies one transition or field edit to many issues, and creates issues in bulk.
    Bulk(bulk::BulkCommand),
    /// Shows development status (linked PRs, branches, repositories) for a JIRA issue (mirrors the `jira_dev` MCP tool).
    Dev(dev::DevCommand),
    /// Lists and manages JIRA projects, and shows one project's details, issue types, statuses, create screen and schemes.
    Project(project::ProjectCommand),
    /// Manages JIRA entity properties on issues, projects, comments and users.
    Property(property::PropertyCommand),
    /// Reads, answers, submits and reopens the forms on a JIRA issue (Jira Forms, formerly ProForma).
    ///
    /// Forms are a Jira Cloud feature. `list` and `get` read; `answer` saves
    /// answers to an open form, and `submit` and `reopen` change its status.
    Form(form::FormCommand),
    /// Lists JIRA issue priorities.
    Priority(priority::PriorityCommand),
    /// Lists JIRA issue resolutions.
    Resolution(resolution::ResolutionCommand),
    /// Manages JIRA fields, their contexts and options, field schemes and associations.
    ///
    /// Writes are for company-managed fields and projects on Jira Cloud, need
    /// the Administer Jira permission, and each takes `--dry-run`. One that
    /// replaces or removes configuration, or reaches other projects, says so
    /// and asks first (`--force` skips the question).
    Field(field::FieldCommand),
    /// Lists, inspects, exports and writes JIRA Cloud workflows, and lists the rules they may use.
    Workflow(workflow::WorkflowCommand),
    /// Lists, shows, writes and assigns the workflow schemes of company-managed JIRA Cloud projects.
    WorkflowScheme(scheme::WorkflowSchemeCommand),
    /// Lists, inspects and changes JIRA Cloud screens (tabs and fields).
    Screen(screen::ScreenCommand),
    /// Lists and manages the screen schemes of company-managed JIRA Cloud projects.
    ScreenScheme(screen_scheme::ScreenSchemeCommand),
    /// Lists, manages and assigns the issue type screen schemes of company-managed JIRA Cloud projects.
    IssueTypeScreenScheme(screen_scheme::IssueTypeScreenSchemeCommand),
    /// Manages JIRA agile boards.
    Board(board::BoardCommand),
    /// Shows JIRA Cloud epic progress, hierarchy and cross-project dependencies.
    Epic(epic::EpicCommand),
    /// Manages JIRA agile sprints.
    Sprint(sprint::SprintCommand),
    /// Manages the JIRA Software backlog.
    Backlog(backlog::BacklogCommand),
    /// Ranks issues before or after another issue (mirrors the `jira_issue_rank` MCP tool).
    Rank(rank::RankCommand),
    /// Manages JIRA issue links.
    Link(link::LinkCommand),
    /// Lists site labels, and adds or removes labels on a JIRA issue incrementally.
    Label(label::LabelCommand),
    /// Shows change history for JIRA issues (mirrors the `jira_changelog` and `jira_changelog_many` MCP tools).
    ///
    /// A key that cannot be read does not stop the others: the issues that
    /// were read are still output, each failed key is named with its reason
    /// (and has an `error` entry in JSON or YAML output), and the command
    /// exits non-zero. Repeated keys are read once. The table names each
    /// change's author; JSON and YAML output give the display name (`author`)
    /// and the account ID (`author_account_id`). Jira Server and Data Center
    /// have no account IDs: there the user name is `author_name`.
    ///
    /// On Jira Cloud, several keys are read together with Jira's bulk
    /// changelog endpoint, and their times are in UTC; an error from it
    /// stops the whole run. Otherwise each key is read in turn, and an error
    /// that would fail every key alike (rejected credentials, an unreachable
    /// site, a server error) stops at that key.
    Changelog(changelog::ChangelogCommand),
    /// Computes time in status, cycle time and lead time from JIRA issue changelogs (mirrors the `jira_time_in_status` MCP tool).
    ///
    /// Pass one or more issue keys (space- or comma-separated, or issue URLs)
    /// or `--jql` to select issues by query. Uses Jira Cloud's bulk issue and
    /// status-filtered changelog endpoints rather than one request per issue.
    ///
    /// Lead time runs from issue creation to entering the final contiguous
    /// "Done" stretch (`done` status category). Cycle time runs from the first
    /// entry into an "In Progress" (`indeterminate`) status to completion.
    /// Pass `--start-status` or `--done-status` (status names or IDs) to
    /// override those boundaries. Reopened issues that are not currently done
    /// have no completion time under the default category rule.
    ///
    /// Multi-issue selections include a cohort summary with min, median, p85,
    /// mean and max lead and cycle times plus per-status totals, means and
    /// medians. Unreadable or missing keys are reported in `errors` without
    /// stopping the rest, and the command exits non-zero. Jira Cloud only.
    TimeInStatus(time_in_status::TimeInStatusCommand),
    /// Lists, uploads, downloads and deletes JIRA issue attachments.
    Attachment(attachment::AttachmentCommand),
    /// Manages watchers on a JIRA issue.
    Watcher(watcher::WatcherCommand),
    /// Reads, adds and withdraws your vote on a JIRA issue.
    Vote(vote::VoteCommand),
    /// Manages worklogs (time tracking) on JIRA issues and cross-issue timesheets.
    Worklog(worklog::WorklogCommand),
    /// JIRA user operations (search by name or email).
    User(user::UserCommand),
    /// Lists and searches JIRA Cloud groups and their members.
    Group(group::GroupCommand),
    /// Manages JIRA project versions (release versions).
    Version(version::VersionCommand),
    /// Manages JIRA project components.
    Component(component::ComponentCommand),
    /// Manages saved JIRA filters.
    Filter(filter::FilterCommand),
    /// Lists, searches and inspects JIRA Cloud dashboards and their gadgets.
    Dashboard(dashboard::DashboardCommand),
    /// Checks the authenticated user's JIRA permissions globally, on a project, or on an issue (mirrors the `jira_permissions` MCP tool).
    ///
    /// Pass `--project` or `--issue` (keys, numeric IDs, or URLs) to scope the
    /// check, or omit both to check global permissions. Pass `--permission`
    /// (repeatable or comma-separated, e.g. `EDIT_ISSUES,DELETE_ISSUES`) to
    /// check specific keys; omit it to check a curated set of standard
    /// permissions for the chosen scope.
    ///
    /// Jira Cloud only.
    Permissions(permissions::PermissionsCommand),
}

impl JiraCommand {
    /// Executes the JIRA command.
    pub async fn execute(self) -> Result<()> {
        self.instance.apply();
        match self.command {
            JiraSubcommands::Read(cmd) => cmd.execute().await,
            JiraSubcommands::Open(cmd) => cmd.execute(),
            JiraSubcommands::Write(cmd) => cmd.execute().await,
            JiraSubcommands::Patch(cmd) => cmd.execute().await,
            JiraSubcommands::Edit(cmd) => cmd.execute().await,
            JiraSubcommands::EditMeta(cmd) => cmd.execute().await,
            JiraSubcommands::Search(cmd) => cmd.execute().await,
            JiraSubcommands::Pick(cmd) => cmd.execute().await,
            JiraSubcommands::Jql(cmd) => cmd.execute().await,
            JiraSubcommands::Create(cmd) => cmd.execute().await,
            JiraSubcommands::Clone(cmd) => cmd.execute().await, // patchcov: coverage ignore-line reason="process-bound: the command reads real credentials and opens a real network connection; run_clone_command is the tested seam"
            JiraSubcommands::Transition(cmd) => cmd.execute().await,
            JiraSubcommands::Assign(cmd) => cmd.execute().await,
            JiraSubcommands::Comment(cmd) => cmd.execute().await,
            JiraSubcommands::Notify(cmd) => cmd.execute().await,
            JiraSubcommands::Delete(cmd) => cmd.execute().await,
            JiraSubcommands::Archive(cmd) => cmd.execute().await,
            JiraSubcommands::Unarchive(cmd) => cmd.execute().await,
            JiraSubcommands::ArchiveStatus(cmd) => cmd.execute().await,
            JiraSubcommands::ExportArchived(cmd) => cmd.execute().await,
            JiraSubcommands::Move(cmd) => cmd.execute().await,
            JiraSubcommands::Bulk(cmd) => cmd.execute().await,
            JiraSubcommands::Dev(cmd) => cmd.execute().await,
            JiraSubcommands::Project(cmd) => cmd.execute().await,
            JiraSubcommands::Property(cmd) => cmd.execute().await,
            JiraSubcommands::Form(cmd) => cmd.execute().await,
            JiraSubcommands::Priority(cmd) => cmd.execute().await,
            JiraSubcommands::Resolution(cmd) => cmd.execute().await,
            JiraSubcommands::Field(cmd) => cmd.execute().await,
            JiraSubcommands::Workflow(cmd) => cmd.execute().await,
            JiraSubcommands::WorkflowScheme(cmd) => cmd.execute().await,
            JiraSubcommands::Screen(cmd) => cmd.execute().await,
            JiraSubcommands::ScreenScheme(cmd) => cmd.execute().await,
            JiraSubcommands::IssueTypeScreenScheme(cmd) => cmd.execute().await,
            JiraSubcommands::Board(cmd) => cmd.execute().await,
            JiraSubcommands::Epic(cmd) => cmd.execute().await,
            JiraSubcommands::Sprint(cmd) => cmd.execute().await,
            JiraSubcommands::Backlog(cmd) => cmd.execute().await,
            JiraSubcommands::Rank(cmd) => cmd.execute().await,
            JiraSubcommands::Link(cmd) => cmd.execute().await,
            JiraSubcommands::Label(cmd) => cmd.execute().await,
            JiraSubcommands::Changelog(cmd) => cmd.execute().await,
            JiraSubcommands::TimeInStatus(cmd) => cmd.execute().await,
            JiraSubcommands::Attachment(cmd) => cmd.execute().await,
            JiraSubcommands::Watcher(cmd) => cmd.execute().await,
            JiraSubcommands::Vote(cmd) => cmd.execute().await,
            JiraSubcommands::Worklog(cmd) => cmd.execute().await,
            JiraSubcommands::User(cmd) => cmd.execute().await,
            JiraSubcommands::Group(cmd) => cmd.execute().await,
            JiraSubcommands::Version(cmd) => cmd.execute().await,
            JiraSubcommands::Component(cmd) => cmd.execute().await,
            JiraSubcommands::Filter(cmd) => cmd.execute().await,
            JiraSubcommands::Dashboard(cmd) => cmd.execute().await,
            JiraSubcommands::Permissions(cmd) => cmd.execute().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::atlassian::format::{JiraContentFormat, OutputFormat};

    #[test]
    fn jira_subcommands_read_variant() {
        let cmd = JiraCommand {
            command: JiraSubcommands::Read(read::ReadCommand {
                keys: vec!["PROJ-1".to_string()],
                out_file: None,
                output: None,
                format: JiraContentFormat::Jfm,
                fields: vec![],
                all_fields: false,
                field: None,
                web: crate::cli::atlassian::web::WebArgs::default(),
                section: crate::cli::atlassian::section::SectionArgs::default(),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, JiraSubcommands::Read(_)));
    }

    #[test]
    fn jira_subcommands_write_variant() {
        let cmd = JiraCommand {
            command: JiraSubcommands::Write(write::WriteCommand {
                key: "PROJ-1".to_string(),
                file: None,
                format: JiraContentFormat::Jfm,
                no_content: false,
                assignee: None,
                reporter: None,
                set_fields: vec![],
                force: false,
                dry_run: false,
                upload_images: false,
                no_notify: false,
                overwrite_changed_fields: false,
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, JiraSubcommands::Write(_)));
    }

    #[test]
    fn jira_subcommands_edit_variant() {
        let cmd = JiraCommand {
            command: JiraSubcommands::Edit(edit::EditCommand {
                key: "PROJ-1".to_string(),
                upload_images: false,
                no_notify: false,
                overwrite_changed_fields: false,
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, JiraSubcommands::Edit(_)));
    }

    #[test]
    fn jira_subcommands_create_variant() {
        let cmd = JiraCommand {
            command: JiraSubcommands::Create(create::CreateCommand {
                file: None,
                format: JiraContentFormat::Jfm,
                project: Some("PROJ".to_string()),
                r#type: None,
                summary: Some("Test".to_string()),
                set_fields: vec![],
                dry_run: false,
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, JiraSubcommands::Create(_)));
    }

    #[test]
    fn jira_subcommands_search_variant() {
        let cmd = JiraCommand {
            command: JiraSubcommands::Search(search::SearchCommand {
                jql: Some("project = PROJ".to_string()),
                project: None,
                assignee: None,
                status: None,
                filter: None,
                limit: 50,
                fields: vec![],
                count: false,
                output: OutputFormat::Table,
                web: crate::cli::atlassian::web::WebArgs::default(),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, JiraSubcommands::Search(_)));
    }

    #[test]
    fn jira_subcommands_transition_variant() {
        let cmd = JiraCommand {
            command: JiraSubcommands::Transition(transition::TransitionCommand {
                command: transition::TransitionSubcommands::Execute(transition::ExecuteCommand {
                    key: "PROJ-1".to_string(),
                    transition: "Done".to_string(),
                    set_fields: vec![],
                    resolution: None,
                    comment: None,
                    visibility: crate::cli::atlassian::jira::visibility::VisibilityArgs::default(),
                    dry_run: false,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, JiraSubcommands::Transition(_)));
    }

    #[test]
    fn jira_subcommands_comment_variant() {
        let cmd = JiraCommand {
            command: JiraSubcommands::Comment(comment::CommentCommand {
                command: comment::CommentSubcommands::List(comment::ListCommand {
                    key: "PROJ-1".to_string(),
                    output: OutputFormat::Table,
                    limit: 0,
                    format: None,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, JiraSubcommands::Comment(_)));
    }

    #[test]
    fn jira_subcommands_delete_variant() {
        let cmd = JiraCommand {
            command: JiraSubcommands::Delete(delete::DeleteCommand {
                key: "PROJ-1".to_string(),
                force: true,
                dry_run: false,
                delete_subtasks: false,
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, JiraSubcommands::Delete(_)));
    }

    #[test]
    fn jira_subcommands_dev_variant() {
        let cmd = JiraCommand {
            command: JiraSubcommands::Dev(dev::DevCommand {
                key: "PROJ-1".to_string(),
                r#type: None,
                app: None,
                summary: false,
                output: OutputFormat::Table,
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, JiraSubcommands::Dev(_)));
    }

    #[test]
    fn jira_subcommands_project_variant() {
        let cmd = JiraCommand {
            command: JiraSubcommands::Project(project::ProjectCommand {
                command: project::ProjectSubcommands::List(project::ListCommand {
                    query: None,
                    limit: 50,
                    output: OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, JiraSubcommands::Project(_)));
    }

    #[test]
    fn jira_subcommands_field_variant() {
        let cmd = JiraCommand {
            command: JiraSubcommands::Field(field::FieldCommand {
                command: field::FieldSubcommands::List(field::ListCommand {
                    search: None,
                    output: OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, JiraSubcommands::Field(_)));
    }

    #[test]
    fn jira_subcommands_board_variant() {
        let cmd = JiraCommand {
            command: JiraSubcommands::Board(board::BoardCommand {
                command: board::BoardSubcommands::List(board::ListCommand {
                    project: None,
                    r#type: None,
                    name: None,
                    limit: 50,
                    output: OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, JiraSubcommands::Board(_)));
    }

    #[test]
    fn jira_subcommands_sprint_variant() {
        let cmd = JiraCommand {
            command: JiraSubcommands::Sprint(sprint::SprintCommand {
                command: sprint::SprintSubcommands::List(sprint::ListCommand {
                    board_id: 1,
                    state: None,
                    limit: 50,
                    output: OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, JiraSubcommands::Sprint(_)));
    }

    #[test]
    fn jira_subcommands_link_variant() {
        let cmd = JiraCommand {
            command: JiraSubcommands::Link(link::LinkCommand {
                command: link::LinkSubcommands::Types(link::TypesCommand {
                    output: OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, JiraSubcommands::Link(_)));
    }

    #[test]
    fn jira_subcommands_changelog_variant() {
        let cmd = JiraCommand {
            command: JiraSubcommands::Changelog(changelog::ChangelogCommand {
                keys: "PROJ-1".to_string(),
                limit: 50,
                output: OutputFormat::Table,
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, JiraSubcommands::Changelog(_)));
    }

    #[test]
    fn jira_subcommands_attachment_variant() {
        let cmd = JiraCommand {
            command: JiraSubcommands::Attachment(attachment::AttachmentCommand {
                command: attachment::AttachmentSubcommands::Download(attachment::DownloadCommand {
                    key: "PROJ-1".to_string(),
                    output_dir: ".".to_string(),
                    filter: None,
                    overwrite: false,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, JiraSubcommands::Attachment(_)));
    }

    #[test]
    fn jira_subcommands_watcher_variant() {
        let cmd = JiraCommand {
            command: JiraSubcommands::Watcher(watcher::WatcherCommand {
                command: watcher::WatcherSubcommands::List(watcher::ListCommand {
                    key: "PROJ-1".to_string(),
                    output: OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, JiraSubcommands::Watcher(_)));
    }

    #[test]
    fn jira_subcommands_worklog_variant() {
        let cmd = JiraCommand {
            command: JiraSubcommands::Worklog(worklog::WorklogCommand {
                command: worklog::WorklogSubcommands::List(worklog::ListCommand {
                    key: "PROJ-1".to_string(),
                    limit: 50,
                    output: OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, JiraSubcommands::Worklog(_)));
    }

    #[test]
    fn jira_subcommands_user_variant() {
        let cmd = JiraCommand {
            command: JiraSubcommands::User(user::UserCommand {
                command: user::UserSubcommands::Search(user::UserSearchCommand {
                    query: "alice".to_string(),
                    limit: 25,
                    output: OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, JiraSubcommands::User(_)));
    }

    #[test]
    fn jira_subcommands_version_variant() {
        let cmd = JiraCommand {
            command: JiraSubcommands::Version(version::VersionCommand {
                command: version::VersionSubcommands::List(version::ListCommand {
                    project: "PROJ".to_string(),
                    released: false,
                    unreleased: false,
                    archived: false,
                    unarchived: false,
                    output: OutputFormat::Table,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(matches!(cmd.command, JiraSubcommands::Version(_)));
    }

    /// Drives `JiraCommand::execute` end-to-end through the new `Version`
    /// arm so the dispatch line in the match block is exercised. Other
    /// arms remain pre-existing convention gaps.
    #[tokio::test]
    async fn jira_command_execute_version_arm() {
        use crate::atlassian::auth::test_util::EnvGuard;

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

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());

        let cmd = JiraCommand {
            command: JiraSubcommands::Version(version::VersionCommand {
                command: version::VersionSubcommands::List(version::ListCommand {
                    project: "PROJ".to_string(),
                    released: false,
                    unreleased: false,
                    archived: false,
                    unarchived: false,
                    output: OutputFormat::Yaml,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(cmd.execute().await.is_ok());
    }

    /// The `Notify` arm: `NotifyCommand::execute` reads the body from a file,
    /// builds the client and sends the notification.
    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn jira_command_execute_notify_arm() {
        use crate::atlassian::auth::test_util::EnvGuard;
        use crate::atlassian::jira_notify::NotifyRole;

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/notify"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "subject": "S",
                "textBody": "Body",
                "htmlBody": "<p>Body</p>",
                "to": {"reporter": true},
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("body.md");
        std::fs::write(&file, "Body\n").unwrap();

        let cmd = JiraCommand {
            command: JiraSubcommands::Notify(notify::NotifyCommand {
                key: "PROJ-1".to_string(),
                file: Some(file.to_string_lossy().into_owned()),
                subject: "S".to_string(),
                to: vec![NotifyRole::Reporter],
                users: vec![],
                groups: vec![],
                dry_run: false,
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        cmd.execute().await.unwrap();
    }

    /// The `Assign` arm, through `AssignCommand::execute`.
    #[tokio::test]
    async fn jira_command_execute_assign_arm() {
        use crate::atlassian::auth::test_util::EnvGuard;

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/assignee",
            ))
            .and(wiremock::matchers::body_json(
                serde_json::json!({"accountId": "-1"}),
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());

        let cmd = JiraCommand {
            command: JiraSubcommands::Assign(assign::AssignCommand {
                key: "PROJ-1".to_string(),
                user: "default".to_string(),
                dry_run: false,
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(cmd.execute().await.is_ok());
    }

    /// The `Vote` arm, through `VoteCommand`'s own dispatch.
    #[tokio::test]
    async fn jira_command_execute_vote_arm() {
        use crate::atlassian::auth::test_util::EnvGuard;

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/votes"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"votes": 0, "hasVoted": false})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());

        let cmd = JiraCommand {
            command: JiraSubcommands::Vote(vote::VoteCommand {
                command: vote::VoteSubcommands::List(vote::ListCommand {
                    key: "PROJ-1".to_string(),
                    output: OutputFormat::Yaml,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(cmd.execute().await.is_ok());
    }

    /// The `Label` arm — also drives `LabelCommand`'s own dispatch and
    /// `AddCommand::execute` (create_client, the label read and the
    /// `update`-verb PUT).
    #[tokio::test]
    async fn jira_command_execute_label_arm() {
        use crate::atlassian::auth::test_util::EnvGuard;

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"fields": {"labels": []}})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());

        let cmd = JiraCommand {
            command: JiraSubcommands::Label(label::LabelCommand {
                command: label::LabelSubcommands::Add(label::AddCommand {
                    key: "PROJ-1".to_string(),
                    labels: vec!["backend".to_string()],
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(cmd.execute().await.is_ok());
    }

    /// The `Board` arm through `board epics`: `BoardCommand`'s dispatch and
    /// `EpicsCommand::execute` (create_client and the epic listing).
    #[tokio::test]
    async fn jira_command_execute_board_epics_arm() {
        use crate::atlassian::auth::test_util::EnvGuard;

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/agile/1.0/board/3/epic"))
            .and(wiremock::matchers::query_param("done", "true"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"isLast": true, "values": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());

        let cmd = JiraCommand {
            command: JiraSubcommands::Board(board::BoardCommand {
                command: board::BoardSubcommands::Epics(board::EpicsCommand {
                    board_id: 3,
                    done: Some(true),
                    limit: 50,
                    output: OutputFormat::Yaml,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(cmd.execute().await.is_ok());
    }

    /// The `Component` arm — also drives `ComponentCommand`'s own dispatch and
    /// `ListCommand::execute`.
    #[tokio::test]
    async fn jira_command_execute_component_arm() {
        use crate::atlassian::auth::test_util::EnvGuard;

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/project/PROJ/components",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"id": "10000", "name": "Backend"}
                ])),
            )
            .mount(&server)
            .await;

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());

        let cmd = JiraCommand {
            command: JiraSubcommands::Component(component::ComponentCommand {
                command: component::ComponentSubcommands::List(component::ListCommand {
                    project: "PROJ".to_string(),
                    output: OutputFormat::Yaml,
                }),
            }),
            instance: crate::cli::atlassian::InstanceArg::default(),
        };
        assert!(cmd.execute().await.is_ok());
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::unwrap_used)]
    async fn patch_runs_through_the_command() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        use crate::test_support::{mount_sectioned_issue, put_bodies};
        use clap::Parser;
        let server = wiremock::MockServer::start().await;
        mount_sectioned_issue(&server).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let cmd = JiraCommand::try_parse_from([
            "jira",
            "patch",
            "PROJ-1",
            "--find",
            "Run",
            "--replace",
            "Start",
            "--force",
        ])
        .unwrap();
        cmd.execute().await.unwrap();
        assert_eq!(put_bodies(&server).await.len(), 1);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn patch_takes_an_issues_url() {
        use clap::Parser;
        let cmd = JiraCommand::try_parse_from([
            "jira",
            "patch",
            "https://example.atlassian.net/browse/PROJ-1",
            "--find",
            "a",
            "--replace",
            "b",
        ])
        .unwrap();
        crate::cli::atlassian::pasted_url::take_parsed_urls();
        assert!(matches!(cmd.command, JiraSubcommands::Patch(patch) if patch.key == "PROJ-1"));
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::unwrap_used)]
    async fn property_runs_through_the_command() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        use clap::Parser;

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/properties",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"keys": [{"key": "app.k"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/properties/app.k",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "app.k", "value": 1})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/properties/app.k",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/properties/app.k",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        for args in [
            vec![
                "jira", "property", "list", "--issue", "PROJ-1", "-o", "yaml",
            ],
            vec![
                "jira", "property", "get", "--issue", "PROJ-1", "app.k", "-o", "json",
            ],
            vec![
                "jira", "property", "set", "--issue", "PROJ-1", "app.k", "--value", "1",
            ],
            vec![
                "jira", "property", "delete", "--issue", "PROJ-1", "app.k", "--force",
            ],
        ] {
            let cmd = JiraCommand::try_parse_from(args).unwrap();
            cmd.execute().await.unwrap();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::unwrap_used)]
    async fn edit_meta_runs_through_the_command() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        use clap::Parser;

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/editmeta",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "fields": {
                        "summary": {
                            "name": "Summary",
                            "required": true,
                            "schema": { "type": "string" },
                            "operations": ["set"]
                        }
                    }
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let cmd =
            JiraCommand::try_parse_from(["jira", "edit-meta", "PROJ-1", "-o", "yaml"]).unwrap();
        cmd.execute().await.unwrap();
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn jira_command_execute_dashboard_arm() {
        use crate::atlassian::auth::test_util::EnvGuard;

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/dashboard/search"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "isLast": true,
                    "values": [{"id": "10000", "name": "System Dashboard"}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/dashboard/10000"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "10000", "name": "System Dashboard"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/dashboard/10000/gadget",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"gadgets": []})),
            )
            .expect(2)
            .mount(&server)
            .await;

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        for args in [
            vec!["jira", "dashboard", "list", "-o", "yaml"],
            vec!["jira", "dashboard", "show", "10000", "-o", "json"],
            vec!["jira", "dashboard", "gadgets", "10000", "-o", "yaml"],
        ] {
            let cmd = JiraCommand::try_parse_from(args).unwrap();
            cmd.execute().await.unwrap();
        }
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn jira_command_execute_epic_arm() {
        use crate::atlassian::auth::test_util::EnvGuard;

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/field"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/bulkfetch"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [
                        {
                            "id": "10",
                            "key": "PROJ-1",
                            "fields": {
                                "summary": "Epic one",
                                "project": {"key": "PROJ"},
                                "status": {"name": "To Do", "statusCategory": {"key": "new"}}
                            }
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/search/jql"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"issues": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let cmd = JiraCommand::try_parse_from(["jira", "epic", "progress", "PROJ-1", "-o", "yaml"])
            .unwrap();
        cmd.execute().await.unwrap();
    }

    #[tokio::test]
    #[allow(clippy::unwrap_used)]
    async fn jira_command_execute_time_in_status_arm() {
        use crate::atlassian::auth::test_util::EnvGuard;

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/bulkfetch"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [{
                        "id": "10001",
                        "key": "PROJ-1",
                        "fields": {
                            "summary": "Check",
                            "created": "2026-04-01T00:00:00.000+0000",
                            "status": {"id": "1", "name": "To Do", "statusCategory": {"key": "new"}}
                        }
                    }]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/changelog/bulkfetch"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"issueChangeLogs": []})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/status"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let cmd = JiraCommand::try_parse_from(["jira", "time-in-status", "PROJ-1", "-o", "json"])
            .unwrap();
        cmd.execute().await.unwrap();
    }
}
