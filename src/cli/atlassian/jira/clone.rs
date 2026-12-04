//! CLI command for cloning a JIRA issue.

use anyhow::{Context, Result};
use clap::Parser;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::custom_fields::{parse_field_args, parse_set_fields};
use crate::atlassian::jira_clone::{plan_clone, run_clone, CloneOptions};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal::{self, safe_eprintln};

/// `--help` epilogue saying what a clone copies and what it does not.
const CLONE_AFTER_HELP: &str = "\
WHAT IS COPIED:
  The fields the target's create screen accepts, as `jira read --all-fields`
  piped to `jira create` would copy them: the description, labels, priority,
  assignee, reporter (with the Modify Reporter permission), the parent, and
  the custom fields. Each field with a value that cannot be copied is named in
  a warning. The clone is linked to the original with a `Cloners` link (the
  clone clones the original), and starts in its workflow's first status.

  --with-subtasks clones each sub-task under the clone (keeping its summary),
  --with-links makes each issue link again with the clone in the original's
  place (but for the original's own Cloners links), and --with-attachments
  copies each attachment. They apply to the
  sub-tasks' clones too. --set-field applies to the clone only, but a field it
  clears is left out of the sub-tasks' clones too; --subtask-field sets a field
  on each sub-task's clone. A link between two issues being cloned joins their
  clones.

  A sub-task's clone keeps its type where the project has a sub-task type of
  that name; otherwise it takes the project's only sub-task type, with a
  warning, and with more than one the clone is refused until --subtask-type
  names one.

  Comments, worklogs, history, watchers, votes and remote links are never
  copied.

  Everything is checked before anything is created, each issue's type, parent
  and required fields too: a clone that would be a sub-task or an epic cannot
  take --with-subtasks; a sub-task cloned as a standard issue must drop the
  parent it keeps (--set-field parent=); a sub-task cloned into another project
  needs a parent there (--set-field parent=<KEY>); and a required field a clone
  would leave empty stops it (--set-field gives it to the clone, --subtask-field
  to the sub-tasks' clones). A failure after the clone is created (a link, an
  attachment, a sub-task) does not stop the rest: it is listed under `failed:`
  and the command exits non-zero.";

/// Clones a JIRA issue (mirrors the `jira_clone` MCP tool).
#[derive(Parser)]
#[command(after_help = CLONE_AFTER_HELP)]
pub struct CloneCommand {
    /// Key of the issue to clone (e.g., PROJ-123).
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// The clone's summary, in place of the original's.
    #[arg(long, conflicts_with = "summary_prefix")]
    pub summary: Option<String>,

    /// What the original's summary is prefixed with (default: "CLONE - "); "" keeps it
    /// as it is.
    #[arg(long, value_name = "TEXT")]
    pub summary_prefix: Option<String>,

    /// The project to clone into (default: the original's). The original's
    /// parent is not copied into another project.
    /// Also takes the project's URL.
    #[arg(long, value_parser = pasted_url::project_key)]
    pub project: Option<String>,

    /// The clone's issue type (default: the original's).
    #[arg(long, value_name = "TYPE")]
    pub r#type: Option<String>,

    /// Set a field on the clone, over the copied value, as `jira create
    /// --set-field` does. Repeatable. An empty VALUE clears the field, which
    /// leaves a copied value the target rejects out of the clone (and out of
    /// the sub-tasks' clones).
    #[arg(long = "set-field", value_name = "NAME=VALUE")]
    pub set_fields: Vec<String>,

    /// Clone each sub-task under the clone.
    #[arg(long)]
    pub with_subtasks: bool,

    /// The type of the sub-tasks' clones: a sub-task type of the project the
    /// clone goes to (default: each original's, or the project's only
    /// sub-task type where it has none of that name).
    #[arg(long = "subtask-type", value_name = "TYPE", requires = "with_subtasks")]
    pub subtask_type: Option<String>,

    /// Set a field on each sub-task's clone, over the copied value (the
    /// description too), as --set-field does on the clone. Repeatable. An
    /// empty VALUE clears the field. The parent, project and type cannot be
    /// set this way.
    #[arg(
        long = "subtask-field",
        value_name = "NAME=VALUE",
        requires = "with_subtasks"
    )]
    pub subtask_fields: Vec<String>,

    /// Copy each issue link to the clone.
    #[arg(long)]
    pub with_links: bool,

    /// Copy each attachment to the clone.
    #[arg(long)]
    pub with_attachments: bool,

    /// Shows the issues that would be created, the links and the attachments,
    /// and creates nothing. Reads the original, the create screens, the issue
    /// types and the parent.
    #[arg(long)]
    pub dry_run: bool,
}

impl CloneCommand {
    /// Executes the clone command.
    // patchcov: coverage ignore reason="process-bound: reads real credentials and opens a real network connection; options and run_clone_command are the tested seams"
    pub async fn execute(self) -> Result<()> {
        let options = self.options()?;
        let (client, _instance_url) = create_client()?;
        let out = run_clone_command(&client, &self.key, &options, self.dry_run).await?;
        print!("{out}");
        Ok(())
    } // patchcov: coverage end

    /// The clone options the flags give.
    fn options(&self) -> Result<CloneOptions> {
        Ok(CloneOptions {
            summary: self.summary.clone(),
            summary_prefix: self.summary_prefix.clone(),
            project: self.project.clone(),
            issue_type: self.r#type.clone(),
            set_fields: parse_set_fields(&self.set_fields)?.into_iter().collect(),
            with_subtasks: self.with_subtasks,
            subtask_type: self.subtask_type.clone(),
            subtask_fields: parse_field_args("--subtask-field", &self.subtask_fields)?
                .into_iter()
                .collect(),
            with_links: self.with_links,
            with_attachments: self.with_attachments,
        })
    }
}

/// Plans the clone, printing its warnings to standard error, and returns the
/// dry run's preview or, having cloned, the report (both without the
/// warnings).
///
/// # Errors
///
/// When the plan or the first create fails, or, after printing the report,
/// when anything after the first create failed.
async fn run_clone_command(
    client: &AtlassianClient,
    key: &str,
    options: &CloneOptions,
    dry_run: bool,
) -> Result<String> {
    let mut plan = plan_clone(client, key, options).await?;
    // Said once, on standard error, not in the YAML too.
    for warning in std::mem::take(&mut plan.warnings) {
        safe_eprintln!("warning: {warning}");
    }
    if dry_run {
        return terminal::stdout_yaml(&plan.preview()?)
            .context("Failed to serialize the clone preview as YAML");
    }
    let report = run_clone(client, plan).await?;
    let yaml =
        terminal::stdout_yaml(&report).context("Failed to serialize the clone report as YAML")?;
    if report.failed.is_empty() {
        return Ok(yaml);
    }
    print!("{yaml}");
    anyhow::bail!(
        "the clone was made, but {} step(s) failed: {}",
        report.failed.len(),
        report.failed.join("; ")
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_clone::test_mocks::mount_plain_clone;
    use wiremock::MockServer;

    /// `jiraiya jira clone` with `args`.
    #[derive(clap::Parser)]
    struct Cli {
        #[command(flatten)]
        clone: CloneCommand,
    }

    fn parse(args: &[&str]) -> Result<CloneCommand, clap::Error> {
        Cli::try_parse_from(std::iter::once("clone").chain(args.iter().copied()))
            .map(|cli| cli.clone)
    }

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap()
    }

    #[test]
    fn the_flags_give_the_options() {
        let cmd = parse(&[
            "PROJ-1",
            "--summary-prefix",
            "",
            "--project",
            "OTHER",
            "--type",
            "Bug",
            "--set-field",
            "Story Points=3",
            "--with-subtasks",
            "--with-links",
            "--with-attachments",
            "--dry-run",
        ])
        .unwrap();
        assert_eq!(cmd.key, "PROJ-1");
        assert!(cmd.dry_run);
        let options = cmd.options().unwrap();
        assert_eq!(options.summary, None);
        assert_eq!(options.summary_prefix.as_deref(), Some(""));
        assert_eq!(options.project.as_deref(), Some("OTHER"));
        assert_eq!(options.issue_type.as_deref(), Some("Bug"));
        assert_eq!(
            options.set_fields,
            vec![("Story Points".to_string(), "3".into())]
        );
        assert!(options.with_subtasks && options.with_links && options.with_attachments);
    }

    #[test]
    fn the_subtask_flags_give_the_options_and_need_the_subtasks() {
        let cmd = parse(&[
            "PROJ-1",
            "--with-subtasks",
            "--subtask-type",
            "Sub-task",
            "--subtask-field",
            "Team=Red",
        ])
        .unwrap();
        let options = cmd.options().unwrap();
        assert_eq!(options.subtask_type.as_deref(), Some("Sub-task"));
        assert_eq!(
            options.subtask_fields,
            vec![("Team".to_string(), "Red".into())]
        );
        assert!(parse(&["PROJ-1", "--subtask-type", "Sub-task"]).is_err());
        assert!(parse(&["PROJ-1", "--subtask-field", "Team=Red"]).is_err());
        let cmd = parse(&["PROJ-1", "--with-subtasks", "--subtask-field", "=x"]).unwrap();
        assert_eq!(
            cmd.options().unwrap_err().to_string(),
            "--subtask-field requires a non-empty name before '='"
        );
    }

    #[test]
    fn a_summary_and_a_prefix_conflict() {
        assert!(parse(&["PROJ-1", "--summary", "A", "--summary-prefix", "B"]).is_err());
    }

    #[test]
    fn a_set_field_without_a_name_is_refused() {
        let cmd = parse(&["PROJ-1", "--set-field", "no equals sign"]).unwrap();
        assert!(cmd.options().is_err());
    }

    #[test]
    fn a_subtask_field_name_given_twice_is_refused() {
        let args = [
            "PROJ-1",
            "--with-subtasks",
            "--subtask-field",
            "Team=A",
            "--subtask-field",
            "Team=B",
        ];
        let err = parse(&args).unwrap().options().unwrap_err().to_string();
        assert!(
            err.contains("--subtask-field gives `Team` more than once"),
            "{err}"
        );
    }

    #[test]
    fn a_set_field_name_given_twice_is_refused() {
        // Issue #628.
        let cmd = parse(&["PROJ-1", "--set-field", "Team=A", "--set-field", "Team=B"]).unwrap();
        let err = cmd.options().unwrap_err().to_string();
        assert!(err.contains("gives `Team` more than once"), "{err}");
    }

    #[tokio::test]
    async fn a_dry_run_returns_the_preview() {
        let server = MockServer::start().await;
        mount_plain_clone(&server, 500, 500).await;

        let out = run_clone_command(&client(&server), "PROJ-1", &CloneOptions::default(), true)
            .await
            .unwrap();

        assert!(out.contains("dry_run: true"), "{out}");
        assert!(out.contains("summary: CLONE - Original"), "{out}");
        let posts = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method.as_str() == "POST")
            .count();
        assert_eq!(posts, 0);
    }

    #[tokio::test]
    async fn a_clone_returns_the_report() {
        let server = MockServer::start().await;
        mount_plain_clone(&server, 201, 201).await;

        let out = run_clone_command(&client(&server), "PROJ-1", &CloneOptions::default(), false)
            .await
            .unwrap();

        assert!(out.contains("key: PROJ-10"), "{out}");
        assert!(out.contains("type: Cloners"), "{out}");
    }

    #[tokio::test]
    async fn a_failed_link_fails_the_command_after_the_report() {
        let server = MockServer::start().await;
        mount_plain_clone(&server, 201, 404).await;

        let err = run_clone_command(&client(&server), "PROJ-1", &CloneOptions::default(), false)
            .await
            .unwrap_err();

        assert!(
            err.to_string()
                .starts_with("the clone was made, but 1 step(s) failed: link PROJ-10"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn warnings_are_left_out_of_the_output() {
        let server = MockServer::start().await;
        mount_plain_clone(&server, 500, 500).await;
        let options = CloneOptions {
            set_fields: vec![("Summary".to_string(), "Another".into())],
            ..CloneOptions::default()
        };

        let out = run_clone_command(&client(&server), "PROJ-1", &options, true)
            .await
            .unwrap();

        assert!(out.contains("summary: Another"), "{out}");
        assert!(!out.contains("warnings"), "{out}");
    }

    #[tokio::test]
    async fn a_failed_plan_is_an_error() {
        let server = MockServer::start().await;

        let err = run_clone_command(&client(&server), "PROJ-1", &CloneOptions::default(), true)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("Failed to read PROJ-1"), "{err}");
    }
}
