//! CLI command for reading likes on Confluence pages, blog posts and comments
//! (rust-works/jiraiya#475).

use std::io::{self, Write};

use anyhow::Result;
use clap::{Args, Parser};

use crate::atlassian::confluence_api::{
    ConfluenceApi, ConfluenceLikeTargetKind, ConfluenceLikes, DEFAULT_LIKES_LIMIT,
};
use crate::cli::atlassian::format::{write_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal;

/// Target kind override flags for `confluence likes` (defaults to page).
#[derive(Debug, Clone, Default, Args)]
#[group(required = false, multiple = false)]
pub struct LikesTargetFlags {
    /// The ID is a blog post's instead of a page's.
    #[arg(long)]
    pub blog: bool,

    /// The ID is a footer comment's instead of a page's.
    #[arg(long)]
    pub footer_comment: bool,

    /// The ID is an inline comment's instead of a page's.
    #[arg(long)]
    pub inline_comment: bool,
}

impl LikesTargetFlags {
    /// Resolves the flags to a [`ConfluenceLikeTargetKind`].
    #[must_use]
    pub const fn target_kind(&self) -> ConfluenceLikeTargetKind {
        if self.blog {
            ConfluenceLikeTargetKind::BlogPost
        } else if self.footer_comment {
            ConfluenceLikeTargetKind::FooterComment
        } else if self.inline_comment {
            ConfluenceLikeTargetKind::InlineComment
        } else {
            ConfluenceLikeTargetKind::Page
        }
    }
}

/// Shows the like count and users who liked a Confluence page, blog post or comment.
#[derive(Parser)]
pub struct LikesCommand {
    /// Confluence page, blog post or comment ID. Also takes a page or blog post URL.
    #[arg(value_name = "ID", value_parser = pasted_url::content_id)]
    pub id: String,

    /// Target content type override (defaults to page).
    #[command(flatten)]
    pub target: LikesTargetFlags,

    /// Fetch only the like count without listing users.
    #[arg(long)]
    pub count_only: bool,

    /// Maximum number of users to list (0 for unlimited).
    #[arg(long, default_value_t = DEFAULT_LIKES_LIMIT)]
    pub limit: usize,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl LikesCommand {
    /// Executes the command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        run_likes(&api, &self, &mut io::stdout()).await
    }
}

/// Reads likes and writes them in the requested format.
async fn run_likes(
    api: &ConfluenceApi,
    cmd: &LikesCommand,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let kind = cmd.target.target_kind();
    let likes = api
        .get_likes(kind, &cmd.id, !cmd.count_only, cmd.limit)
        .await?;
    write_listing(&likes, &cmd.output, out, || likes_listing(&likes))
}

/// Formats likes as a listing: `table` shows a summary line and a table of
/// liker account IDs; `csv` and `plain` emit the account IDs with the summary
/// as a note.
fn likes_listing(likes: &ConfluenceLikes) -> Listing {
    let summary = format!(
        "{} like(s) on {} {}.",
        likes.count,
        likes.target_type.display_noun(),
        terminal::line(&likes.id)
    );
    let users = likes.users.as_deref().unwrap_or(&[]);
    let rows = users.iter().map(|account_id| vec![Cell::new(account_id)]);
    let table = Table::new([Column::new("ACCOUNT ID")]).rows(rows);

    let more_note = likes.has_more.then(|| {
        format!(
            "Showing {} of {} like(s); pass --limit 0 to list all.",
            users.len(),
            likes.count
        )
    });

    let mut text = format!("{summary}\n");
    if !users.is_empty() {
        text.push('\n');
        text.push_str(&table.text());
    }
    if let Some(note) = &more_note {
        text.push_str(&format!("\n{note}\n"));
    }

    Listing::new(table)
        .text(text)
        .note(summary)
        .maybe_note(more_note)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::client::AtlassianClient;

    fn command(args: &[&str]) -> LikesCommand {
        LikesCommand::try_parse_from(std::iter::once("likes").chain(args.iter().copied())).unwrap()
    }

    async fn run(server: &MockServer, args: &[&str]) -> Result<String> {
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let mut out = Vec::new();
        run_likes(&ConfluenceApi::new(client), &command(args), &mut out).await?;
        Ok(String::from_utf8(out).unwrap())
    }

    #[test]
    fn parses_urls_and_target_flags_and_rejects_conflicting_flags() {
        let page = command(&["https://example.atlassian.net/wiki/spaces/ENG/pages/123/Title"]);
        assert_eq!(page.id, "123");
        assert_eq!(page.target.target_kind(), ConfluenceLikeTargetKind::Page);
        assert_eq!(page.limit, DEFAULT_LIKES_LIMIT);
        assert!(!page.count_only);

        let blog = command(&["456", "--blog"]);
        assert_eq!(
            blog.target.target_kind(),
            ConfluenceLikeTargetKind::BlogPost
        );

        let footer = command(&["789", "--footer-comment"]);
        assert_eq!(
            footer.target.target_kind(),
            ConfluenceLikeTargetKind::FooterComment
        );

        let inline = command(&["987", "--inline-comment"]);
        assert_eq!(
            inline.target.target_kind(),
            ConfluenceLikeTargetKind::InlineComment
        );

        for bad in [
            vec!["likes"],
            vec!["likes", "1", "--blog", "--footer-comment"],
            vec!["likes", "1", "--footer-comment", "--inline-comment"],
            vec!["likes", "1", "--blog", "--inline-comment"],
        ] {
            assert!(LikesCommand::try_parse_from(&bad).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn likes_table_json_yaml_jsonl_csv_and_plain_outputs() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/42/likes/count"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"count": 3})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/42/likes/users"))
            .and(query_param("limit", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{"accountId": "acc-1"}, {"accountId": "acc-2"}],
                "_links": {"next": "/wiki/api/v2/pages/42/likes/users?cursor=c2"}
            })))
            .mount(&server)
            .await;

        let table = run(&server, &["42", "--limit", "2"]).await.unwrap();
        assert!(table.contains("3 like(s) on page 42."), "{table}");
        assert!(table.contains("ACCOUNT ID"), "{table}");
        assert!(table.contains("acc-1"), "{table}");
        assert!(table.contains("acc-2"), "{table}");
        assert!(
            table.contains("Showing 2 of 3 like(s); pass --limit 0 to list all."),
            "{table}"
        );

        let json_out = run(&server, &["42", "--limit", "2", "-o", "json"])
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_str(&json_out).unwrap();
        assert_eq!(
            value,
            json!({
                "id": "42",
                "type": "page",
                "count": 3,
                "users": ["acc-1", "acc-2"],
                "has_more": true
            })
        );

        let jsonl = run(&server, &["42", "--limit", "2", "-o", "jsonl"])
            .await
            .unwrap();
        assert_eq!(jsonl.lines().count(), 1);
        assert!(jsonl.contains("\"count\":3"), "{jsonl}");

        let yaml = run(&server, &["42", "--limit", "2", "-o", "yaml"])
            .await
            .unwrap();
        assert!(yaml.contains("count: 3"), "{yaml}");

        let csv = run(&server, &["42", "--limit", "2", "-o", "csv"])
            .await
            .unwrap();
        assert_eq!(csv, "ACCOUNT ID\r\nacc-1\r\nacc-2\r\n");

        let plain = run(&server, &["42", "--limit", "2", "-o", "plain"])
            .await
            .unwrap();
        assert_eq!(plain, "acc-1\nacc-2\n");
    }

    #[tokio::test]
    async fn likes_zero_and_count_only_omit_user_table() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/blogposts/7/likes/count"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"count": 0})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/footer-comments/8/likes/count"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"count": 4})))
            .mount(&server)
            .await;

        let zero = run(&server, &["7", "--blog"]).await.unwrap();
        assert_eq!(zero, "0 like(s) on blog post 7.\n");

        let count_only = run(&server, &["8", "--footer-comment", "--count-only"])
            .await
            .unwrap();
        assert_eq!(count_only, "4 like(s) on footer comment 8.\n");

        let count_only_json = run(
            &server,
            &["8", "--footer-comment", "--count-only", "-o", "json"],
        )
        .await
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&count_only_json).unwrap();
        assert_eq!(
            value,
            json!({
                "id": "8",
                "type": "footer-comment",
                "count": 4
            })
        );
    }

    #[tokio::test]
    async fn execute_reads_likes_with_environment_credentials() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/10/likes/count"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"count": 0})))
            .expect(1)
            .mount(&server)
            .await;
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        command(&["10"]).execute().await.unwrap();
    }
}
