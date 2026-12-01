//! CLI command for JIRA DevStatus (linked PRs, branches, repositories).

use anyhow::Result;
use clap::{Parser, ValueEnum};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::{
    JiraDevBranch, JiraDevCommit, JiraDevPullRequest, JiraDevRepository, JiraDevStatus,
    JiraDevStatusSummary,
};
use crate::cli::atlassian::format::{print_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;

/// Shows development status (PRs, branches, repositories) for a JIRA issue.
#[derive(Parser)]
pub struct DevCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Data type filter.
    #[arg(long)]
    pub r#type: Option<DevDataType>,

    /// Application type filter (e.g., GitHub, bitbucket, stash).
    /// If omitted, queries all available integrations.
    #[arg(long)]
    pub app: Option<String>,

    /// Show summary counts instead of full details.
    #[arg(long)]
    pub summary: bool,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

/// Development data type to retrieve.
#[derive(Clone, ValueEnum)]
pub enum DevDataType {
    /// Pull requests.
    Pullrequest,
    /// Branches.
    Branch,
    /// Repositories.
    Repository,
}

impl DevDataType {
    /// Returns the API data type string.
    fn as_api_str(&self) -> &str {
        match self {
            Self::Pullrequest => "pullrequest",
            Self::Branch => "branch",
            Self::Repository => "repository",
        }
    }
}

impl DevCommand {
    /// Executes the dev-status command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let data_type = self.r#type.as_ref().map(DevDataType::as_api_str);
        run_dev_status(
            &client,
            &self.key,
            data_type,
            self.app.as_deref(),
            self.summary,
            &self.output,
        )
        .await
    }
}

/// Fetches and displays development status for an issue.
async fn run_dev_status(
    client: &AtlassianClient,
    key: &str,
    data_type: Option<&str>,
    app_type: Option<&str>,
    summary: bool,
    output: &OutputFormat,
) -> Result<()> {
    if summary {
        let summary_data = client.get_dev_status_summary(key).await?;
        return print_listing(&summary_data, output, || {
            summary_listing(key, &summary_data)
        });
    }

    let status = client.get_dev_status(key, data_type, app_type).await?;
    print_listing(&status, output, || dev_status_listing(key, &status))
}

/// What `table` says of an issue with no linked development work.
fn no_development(key: &str) -> String {
    format!("{key}: no development information.\n")
}

/// A development status summary: a count of each kind and its providers.
fn summary_listing(key: &str, summary: &JiraDevStatusSummary) -> Listing {
    let rows = [
        ("pullrequest", &summary.pullrequest),
        ("branch", &summary.branch),
        ("repository", &summary.repository),
    ];
    let columns = [
        Column::new("TYPE"),
        Column::new("COUNT").right(),
        Column::new("PROVIDERS"),
    ];
    let table = Table::new(columns)
        .indented(2)
        .rows(rows.iter().map(|(name, count)| {
            let providers = (!count.providers.is_empty()).then(|| {
                // Show the display name, appending the instance-type identifier
                // only when it differs (e.g. "Bitbucket Server (stash)"), so a
                // provider whose name matches its key reads as plain "GitHub".
                count
                    .providers
                    .iter()
                    .map(|p| {
                        if p.name == p.instance_type {
                            p.name.clone()
                        } else {
                            format!("{} ({})", p.name, p.instance_type)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            });
            vec![
                Cell::new(*name),
                Cell::new(count.count.to_string()),
                Cell::optional(providers),
            ]
        }));

    let text = if rows.iter().all(|(_, count)| count.count == 0) {
        no_development(key)
    } else {
        format!("{key}:\n{}", table.text())
    };
    Listing::new(table).text(text)
}

/// An issue's development status: `table` shows a table for each kind it has;
/// `csv` and `plain` show one table of them all, named in its `TYPE` column.
fn dev_status_listing(key: &str, status: &JiraDevStatus) -> Listing {
    let mut sections = Vec::new();
    if !status.pull_requests.is_empty() {
        let table = pull_requests_table(&status.pull_requests);
        sections.push(format!("Pull Requests:\n{}", table.text()));
    }
    if !status.branches.is_empty() {
        let table = branches_table(&status.branches);
        sections.push(format!("Branches:\n{}", table.text()));
    }
    if !status.repositories.is_empty() {
        let table = repositories_table(&status.repositories);
        sections.push(format!("Repositories:\n{}", table.text()));
    }
    let text = if sections.is_empty() {
        no_development(key)
    } else {
        sections.join("\n")
    };
    Listing::new(combined_table(status)).text(text)
}

/// Every pull request, branch, repository and commit of `status` as one table,
/// each row filling the columns its kind has.
fn combined_table(status: &JiraDevStatus) -> Table {
    const COLUMNS: [&str; 11] = [
        "TYPE", "ID", "STATUS", "AUTHOR", "REPO", "SOURCE", "TARGET", "NAME", "COMMIT", "URL",
        "MESSAGE",
    ];
    let row = |values: &[(&str, &str)]| -> Vec<Cell> {
        COLUMNS
            .iter()
            .map(|column| {
                let value = values.iter().find(|(name, _)| name == column);
                Cell::new(value.map_or("", |(_, value)| value))
            })
            .collect()
    };
    let mut table = Table::new(COLUMNS);
    for pr in &status.pull_requests {
        table.push(row(&[
            ("TYPE", "pullrequest"),
            ("ID", &pr.id),
            ("STATUS", &pr.status),
            ("AUTHOR", pr.author.as_deref().unwrap_or_default()),
            ("REPO", &pr.repository_name),
            ("SOURCE", &pr.source_branch),
            ("TARGET", &pr.destination_branch),
            ("NAME", &pr.name),
            ("URL", &pr.url),
        ]));
    }
    for branch in &status.branches {
        let commit = branch.last_commit.as_ref();
        table.push(row(&[
            ("TYPE", "branch"),
            ("REPO", &branch.repository_name),
            ("NAME", &branch.name),
            ("COMMIT", commit.map_or("", |c| &c.display_id)),
            ("URL", &branch.url),
        ]));
    }
    for repo in &status.repositories {
        table.push(row(&[
            ("TYPE", "repository"),
            ("NAME", &repo.name),
            ("URL", &repo.url),
        ]));
        for commit in &repo.commits {
            table.push(row(&[
                ("TYPE", "commit"),
                ("AUTHOR", commit.author.as_deref().unwrap_or_default()),
                ("REPO", &repo.name),
                ("COMMIT", &commit.display_id),
                ("URL", &commit.url),
                ("MESSAGE", &commit.message),
            ]));
        }
    }
    table
}

/// Pull requests as a table.
fn pull_requests_table(prs: &[JiraDevPullRequest]) -> Table {
    let columns = ["ID", "STATUS", "AUTHOR", "REPO", "SOURCE", "TARGET", "NAME"];
    Table::new(columns).indented(2).rows(prs.iter().map(|pr| {
        vec![
            Cell::new(&pr.id),
            Cell::new(&pr.status),
            Cell::optional(pr.author.as_deref()),
            Cell::new(&pr.repository_name),
            Cell::new(&pr.source_branch),
            Cell::new(&pr.destination_branch),
            Cell::new(&pr.name),
        ]
    }))
}

/// Branches as a table.
fn branches_table(branches: &[JiraDevBranch]) -> Table {
    let columns = [
        Column::new("REPO"),
        Column::new("BRANCH"),
        // The length of a short SHA.
        Column::new("COMMIT").min_width(7),
        Column::new("URL"),
    ];
    Table::new(columns)
        .indented(2)
        .rows(branches.iter().map(|branch| {
            let commit = branch.last_commit.as_ref().map(|c| &c.display_id);
            vec![
                Cell::new(&branch.repository_name),
                Cell::new(&branch.name),
                Cell::optional(commit.map(String::as_str)),
                Cell::new(&branch.url),
            ]
        }))
}

/// Repositories as a table, each with its commits under it.
fn repositories_table(repos: &[JiraDevRepository]) -> Table {
    let mut table = Table::new(["NAME", "URL"]).indented(2);
    for repo in repos {
        let commits = if repo.commits.is_empty() {
            String::new()
        } else {
            commits_table(&repo.commits).text()
        };
        table.push_with_detail(vec![Cell::new(&repo.name), Cell::new(&repo.url)], commits);
    }
    table
}

/// Commits as the sub-table under their repository.
fn commits_table(commits: &[JiraDevCommit]) -> Table {
    let columns = [
        // The length of a short SHA.
        Column::new("SHA").min_width(7),
        Column::new("AUTHOR"),
        Column::new("MESSAGE"),
    ];
    Table::new(columns)
        .indented(4)
        .without_rule()
        .rows(commits.iter().map(|commit| {
            // The first line of the message stands for the whole.
            let subject = commit.message.lines().next().unwrap_or("");
            vec![
                Cell::new(&commit.display_id),
                Cell::optional(commit.author.as_deref()),
                Cell::new(&commit.message).shown_as(subject),
            ]
        }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_types::{JiraDevProvider, JiraDevStatusCount};

    fn github_provider() -> JiraDevProvider {
        JiraDevProvider {
            instance_type: "GitHub".to_string(),
            name: "GitHub".to_string(),
        }
    }

    fn sample_pr() -> JiraDevPullRequest {
        JiraDevPullRequest {
            id: "#42".to_string(),
            name: "Fix login bug".to_string(),
            status: "MERGED".to_string(),
            url: "https://github.com/org/repo/pull/42".to_string(),
            repository_name: "org/repo".to_string(),
            source_branch: "fix-login".to_string(),
            destination_branch: "main".to_string(),
            author: Some("John Doe".to_string()),
            reviewers: vec!["Jane Smith".to_string()],
            comment_count: Some(3),
            last_update: Some("2024-01-15T10:30:00.000+0000".to_string()),
        }
    }

    fn sample_commit() -> JiraDevCommit {
        JiraDevCommit {
            id: "abc123def456789".to_string(),
            display_id: "abc123d".to_string(),
            message: "Fix issue PROJ-123".to_string(),
            author: Some("John Doe".to_string()),
            timestamp: Some("2024-01-15T12:42:57.000+0000".to_string()),
            url: "https://github.com/org/repo/commit/abc123d".to_string(),
            file_count: 3,
            merge: false,
        }
    }

    fn sample_branch() -> JiraDevBranch {
        JiraDevBranch {
            name: "feature/new-ui".to_string(),
            url: "https://github.com/org/repo/tree/feature/new-ui".to_string(),
            repository_name: "org/repo".to_string(),
            create_pr_url: Some("https://github.com/org/repo/compare/feature/new-ui".to_string()),
            last_commit: Some(sample_commit()),
        }
    }

    fn sample_repo() -> JiraDevRepository {
        JiraDevRepository {
            name: "org/repo".to_string(),
            url: "https://github.com/org/repo".to_string(),
            commits: vec![sample_commit()],
        }
    }

    // ── DevDataType ───────────────────────────────────────────────

    #[test]
    fn dev_data_type_as_api_str() {
        assert_eq!(DevDataType::Pullrequest.as_api_str(), "pullrequest");
        assert_eq!(DevDataType::Branch.as_api_str(), "branch");
        assert_eq!(DevDataType::Repository.as_api_str(), "repository");
    }

    // ── print helpers ─────────────────────────────────────────────

    #[test]
    fn dev_status_listing_without_development() {
        let status = JiraDevStatus {
            pull_requests: vec![],
            branches: vec![],
            repositories: vec![],
        };
        let listing = dev_status_listing("PROJ-1", &status);
        assert_eq!(
            listing.table_view(),
            "PROJ-1: no development information.\n"
        );
        assert_eq!(listing.plain_view(), "");
    }

    #[test]
    fn dev_status_listing_with_prs() {
        let status = JiraDevStatus {
            pull_requests: vec![sample_pr()],
            branches: vec![],
            repositories: vec![],
        };
        assert_eq!(
            dev_status_listing("PROJ-1", &status).table_view(),
            "Pull Requests:\n  \
             ID   STATUS  AUTHOR    REPO      SOURCE     TARGET  NAME\n  \
             ---  ------  --------  --------  ---------  ------  ----\n  \
             #42  MERGED  John Doe  org/repo  fix-login  main    Fix login bug\n"
        );
    }

    #[test]
    fn dev_status_listing_with_branches() {
        let mut bare = sample_branch();
        bare.last_commit = None;
        let status = JiraDevStatus {
            pull_requests: vec![],
            branches: vec![sample_branch(), bare],
            repositories: vec![],
        };
        let table = dev_status_listing("PROJ-1", &status).table_view();
        assert!(table.starts_with("Branches:\n  REPO "), "{table}");
        assert!(
            table.contains("feature/new-ui  abc123d  https://"),
            "{table}"
        );
        assert!(
            table.contains("feature/new-ui  -        https://"),
            "{table}"
        );
    }

    #[test]
    fn dev_status_listing_with_repositories() {
        let mut empty = sample_repo();
        empty.commits = vec![];
        let status = JiraDevStatus {
            pull_requests: vec![],
            branches: vec![],
            repositories: vec![sample_repo(), empty],
        };
        assert_eq!(
            dev_status_listing("PROJ-1", &status).table_view(),
            "Repositories:\n  \
             NAME      URL\n  \
             --------  ---\n  \
             org/repo  https://github.com/org/repo\n    \
             SHA      AUTHOR    MESSAGE\n    \
             abc123d  John Doe  Fix issue PROJ-123\n  \
             org/repo  https://github.com/org/repo\n"
        );
    }

    #[test]
    fn dev_status_listing_puts_every_kind_in_one_table_of_rows() {
        let mut repo = sample_repo();
        repo.commits[0].message = "Subject\n\nBody, with a comma".to_string();
        let status = JiraDevStatus {
            pull_requests: vec![sample_pr()],
            branches: vec![sample_branch()],
            repositories: vec![repo],
        };
        let listing = dev_status_listing("PROJ-1", &status);
        let table = listing.table_view();
        assert!(table.contains("\n\nBranches:\n"), "{table}");
        assert!(table.contains("\n\nRepositories:\n"), "{table}");
        // The table keeps a commit message to its first line.
        assert!(table.ends_with("John Doe  Subject\n"), "{table}");
        assert_eq!(
            listing.csv_view(),
            "TYPE,ID,STATUS,AUTHOR,REPO,SOURCE,TARGET,NAME,COMMIT,URL,MESSAGE\r\n\
             pullrequest,#42,MERGED,John Doe,org/repo,fix-login,main,Fix login bug,,\
             https://github.com/org/repo/pull/42,\r\n\
             branch,,,,org/repo,,,feature/new-ui,abc123d,\
             https://github.com/org/repo/tree/feature/new-ui,\r\n\
             repository,,,,,,,org/repo,,https://github.com/org/repo,\r\n\
             commit,,,John Doe,org/repo,,,,abc123d,\
             https://github.com/org/repo/commit/abc123d,\"Subject\n\nBody, with a comma\"\r\n"
        );
    }

    #[test]
    fn summary_listing_without_development() {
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
        let listing = summary_listing("PROJ-1", &summary);
        assert_eq!(
            listing.table_view(),
            "PROJ-1: no development information.\n"
        );
        assert_eq!(
            listing.csv_view(),
            "TYPE,COUNT,PROVIDERS\r\npullrequest,0,\r\nbranch,0,\r\nrepository,0,\r\n"
        );
    }

    #[test]
    fn summary_listing_orders_its_columns() {
        let summary = JiraDevStatusSummary {
            pullrequest: JiraDevStatusCount {
                count: 2,
                providers: vec![github_provider()],
            },
            branch: JiraDevStatusCount {
                count: 1,
                providers: vec![github_provider()],
            },
            repository: JiraDevStatusCount {
                count: 1,
                providers: vec![
                    github_provider(),
                    JiraDevProvider {
                        instance_type: "stash".to_string(),
                        name: "Bitbucket Server".to_string(),
                    },
                ],
            },
        };
        let listing = summary_listing("PROJ-1", &summary);
        assert_eq!(
            listing.table_view(),
            "PROJ-1:\n  \
             TYPE         COUNT  PROVIDERS\n  \
             -----------  -----  ---------\n  \
             pullrequest      2  GitHub\n  \
             branch           1  GitHub\n  \
             repository       1  GitHub, Bitbucket Server (stash)\n"
        );
        assert_eq!(
            listing.plain_view(),
            "pullrequest\t2\tGitHub\nbranch\t1\tGitHub\n\
             repository\t1\tGitHub, Bitbucket Server (stash)\n"
        );
    }

    // ── struct fields ─────────────────────────────────────────────

    #[test]
    fn dev_command_fields() {
        let cmd = DevCommand {
            key: "PROJ-1".to_string(),
            r#type: None,
            app: None,
            summary: false,
            output: OutputFormat::Table,
        };
        assert_eq!(cmd.key, "PROJ-1");
        assert!(cmd.r#type.is_none());
        assert!(cmd.app.is_none());
        assert!(!cmd.summary);
    }

    #[test]
    fn dev_command_with_type_filter() {
        let cmd = DevCommand {
            key: "PROJ-1".to_string(),
            r#type: Some(DevDataType::Pullrequest),
            app: None,
            summary: false,
            output: OutputFormat::Json,
        };
        assert_eq!(cmd.key, "PROJ-1");
        assert!(cmd.r#type.is_some());
    }

    #[test]
    fn dev_command_with_app_filter() {
        let cmd = DevCommand {
            key: "PROJ-1".to_string(),
            r#type: None,
            app: Some("GitHub".to_string()),
            summary: false,
            output: OutputFormat::Table,
        };
        assert_eq!(cmd.app.as_deref(), Some("GitHub"));
    }

    #[test]
    fn dev_command_summary_mode() {
        let cmd = DevCommand {
            key: "PROJ-1".to_string(),
            r#type: None,
            app: None,
            summary: true,
            output: OutputFormat::Table,
        };
        assert!(cmd.summary);
    }

    #[test]
    fn pr_author_and_reviewers() {
        let pr = sample_pr();
        assert_eq!(pr.author.as_deref(), Some("John Doe"));
        assert_eq!(pr.reviewers, vec!["Jane Smith"]);
        assert_eq!(pr.comment_count, Some(3));
        assert!(pr.last_update.is_some());
    }

    #[test]
    fn commit_fields() {
        let commit = sample_commit();
        assert_eq!(commit.display_id, "abc123d");
        assert_eq!(commit.file_count, 3);
        assert!(!commit.merge);
    }

    #[test]
    fn branch_last_commit() {
        let branch = sample_branch();
        assert!(branch.last_commit.is_some());
        assert!(branch.create_pr_url.is_some());
    }

    #[test]
    fn repo_with_commits() {
        let repo = sample_repo();
        assert_eq!(repo.commits.len(), 1);
        assert_eq!(repo.commits[0].display_id, "abc123d");
    }

    // ── run_dev_status ─────────────────────────────────────────────

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    #[tokio::test]
    async fn run_dev_status_summary_mode() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"id": "10001", "key": "PROJ-1", "fields": {}}),
                ),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/dev-status/1.0/issue/summary",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "summary": {
                        "pullrequest": {"overall": {"count": 0}, "byInstanceType": {}},
                        "branch": {"overall": {"count": 0}, "byInstanceType": {}},
                        "repository": {"overall": {"count": 0}, "byInstanceType": {}}
                    }
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(
            run_dev_status(&client, "PROJ-1", None, None, true, &OutputFormat::Table)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_dev_status_detail_mode() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"id": "10001", "key": "PROJ-1", "fields": {}}),
                ),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/dev-status/1.0/issue/summary",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "summary": {
                        "pullrequest": {
                            "overall": {"count": 0},
                            "byInstanceType": {"GitHub": {"count": 0, "name": "GitHub"}}
                        },
                        "branch": {"overall": {"count": 0}, "byInstanceType": {}},
                        "repository": {"overall": {"count": 0}, "byInstanceType": {}}
                    }
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/dev-status/1.0/issue/detail",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "detail": [{
                        "pullRequests": [],
                        "branches": [],
                        "repositories": []
                    }]
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(
            run_dev_status(&client, "PROJ-1", None, None, false, &OutputFormat::Table)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_dev_status_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/NOPE-1"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_dev_status(&client, "NOPE-1", None, None, true, &OutputFormat::Table)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }
}
