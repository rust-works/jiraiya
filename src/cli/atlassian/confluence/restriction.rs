//! CLI commands for managing Confluence page content restrictions.

use std::io::{self, BufRead, Write};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};

use crate::atlassian::confluence_api::{ConfluenceApi, ResolvedRestriction};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_writeln};

/// Manages read/update restrictions on a Confluence page.
#[derive(Parser)]
pub struct RestrictionCommand {
    /// The restriction subcommand to execute.
    #[command(subcommand)]
    pub command: RestrictionSubcommands,
}

/// Restriction subcommands.
#[derive(Subcommand)]
pub enum RestrictionSubcommands {
    /// Shows the current restrictions on a page (mirrors the `confluence_restriction_get` MCP tool).
    Get(GetCommand),
    /// Grants a user or group a restriction for an operation (mirrors the `confluence_restriction_grant` MCP tool).
    Grant(SubjectCommand),
    /// Revokes a user's or group's restriction for an operation (mirrors the `confluence_restriction_revoke` MCP tool).
    ///
    /// Prompts for confirmation unless `--force`.
    Revoke(RevokeCommand),
}

impl RestrictionCommand {
    /// Executes the restriction command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            RestrictionSubcommands::Get(cmd) => cmd.execute().await,
            RestrictionSubcommands::Grant(cmd) => cmd.grant().await,
            RestrictionSubcommands::Revoke(cmd) => cmd.execute().await,
        }
    }
}

/// The operation a restriction applies to.
#[derive(Copy, Clone, Debug, ValueEnum)]
pub enum RestrictionOperation {
    /// Restrict who can view the page.
    Read,
    /// Restrict who can edit the page.
    Update,
}

impl RestrictionOperation {
    fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Update => "update",
        }
    }
}

/// Shows current restrictions on a page.
#[derive(Parser)]
pub struct GetCommand {
    /// Confluence page (content) ID. Also takes the page's or blog post's URL.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: String,
}

impl GetCommand {
    async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let value = api.get_content_restrictions(&self.id).await?;
        let yaml =
            serde_norway::to_string(&value).context("Failed to serialize restrictions as YAML")?;
        print!("{yaml}");
        Ok(())
    }
}

/// The page, operation and user or group of a grant or revocation.
#[derive(Parser)]
pub struct SubjectCommand {
    /// Confluence page (content) ID. Also takes the page's or blog post's URL.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: String,

    /// Operation the restriction applies to.
    #[arg(long, value_enum)]
    pub operation: RestrictionOperation,

    /// Atlassian `accountId` of the user. Mutually exclusive with `--group`.
    #[arg(long, conflicts_with = "group")]
    pub account_id: Option<String>,

    /// Group ID or name; a name is looked up to find its ID (see
    /// `confluence group search`). Mutually exclusive with `--account-id`.
    #[arg(long, conflicts_with = "account_id")]
    pub group: Option<String>,
}

/// Revokes a user's or group's restriction on a Confluence page.
#[derive(Parser)]
pub struct RevokeCommand {
    /// The restriction to revoke.
    #[command(flatten)]
    pub subject: SubjectCommand,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be revoked without revoking it. Reads the site to
    /// look up a group, and whether the restriction is in place.
    #[arg(long)]
    pub dry_run: bool,
}

impl RevokeCommand {
    /// Revokes the restriction.
    async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = io::BufReader::new(io::stdin());
        let mut writer = io::stdout();
        self.execute_with_io(&api, &mut reader, &mut writer).await
    }

    /// Inner form taking explicit API and IO handles, for unit tests.
    async fn execute_with_io(
        self,
        api: &ConfluenceApi,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let subject = &self.subject;
        let op = subject.operation.as_str();
        // Rejects an ID or subject the revocation would, and looks a group up,
        // before asking.
        let restriction = subject.resolve(api).await?;
        let who = terminal::line(&restriction.subject.label());
        let what = format!("{op} restriction on page {} from {who}", subject.id);
        if (!self.force || self.dry_run)
            && !api.restriction_in_place(&subject.id, &restriction).await?
        {
            // Not there to revoke: say so rather than ask
            // (rust-works/jiraiya#490).
            safe_writeln!(
                writer,
                "Page {} has no {op} restriction for {who}; nothing {}.",
                subject.id,
                if self.dry_run {
                    "would be revoked"
                } else {
                    "was revoked"
                }
            )?;
            return Ok(());
        }
        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &format!("Revoke {what}? [y/N] "),
                dry_run_message: &format!("Would revoke {what}."),
                force: self.force,
                dry_run: self.dry_run,
            },
            reader,
            writer,
        )?;
        if outcome == GuardOutcome::Proceed {
            api.revoke_restriction(&restriction).await?;
            safe_writeln!(writer, "Revoked {what}.")?;
        }
        Ok(())
    }
}

impl SubjectCommand {
    /// Grants the restriction.
    async fn grant(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        self.grant_with_io(&api, &mut io::stdout()).await
    }

    /// Inner form of [`Self::grant`] taking explicit API and output handles,
    /// for unit tests.
    async fn grant_with_io(
        self,
        api: &ConfluenceApi,
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let restriction = self.resolve(api).await?;
        api.grant_restriction(&restriction).await?;
        safe_writeln!(
            writer,
            "Granted {} restriction on page {} to {}.",
            self.operation.as_str(),
            self.id,
            terminal::line(&restriction.subject.label())
        )?;
        Ok(())
    }

    /// Checks the page ID, operation and subject, and looks a group up.
    async fn resolve(&self, api: &ConfluenceApi) -> Result<ResolvedRestriction> {
        api.resolve_restriction(
            &self.id,
            self.operation.as_str(),
            self.account_id.as_deref(),
            self.group.as_deref(),
        )
        .await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// The ID of the `devs` group the mock site knows.
    const DEVS_ID: &str = "5f0c2e1a-3b4d-4c6e-8f9a-0b1c2d3e4f5a";

    /// Answers a group search for `devs` with that one group, and any other
    /// group search with none.
    async fn mount_devs_group(server: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/group/picker"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .with_priority(10)
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/group/picker"))
            .and(wiremock::matchers::query_param("query", "devs"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": DEVS_ID, "name": "devs", "type": "group"}]
                })),
            )
            .mount(server)
            .await;
    }

    /// Each request as `METHOD path?query`.
    fn described(requests: &[wiremock::Request]) -> Vec<String> {
        requests
            .iter()
            .map(|r| {
                let query = r.url.query().map(|q| format!("?{q}")).unwrap_or_default();
                format!("{} {}{query}", r.method, r.url.path())
            })
            .collect()
    }

    #[test]
    fn restriction_command_get_variant() {
        let cmd = RestrictionCommand {
            command: RestrictionSubcommands::Get(GetCommand {
                id: "12345".to_string(),
            }),
        };
        assert!(matches!(cmd.command, RestrictionSubcommands::Get(_)));
    }

    #[test]
    fn restriction_command_grant_variant() {
        let cmd = RestrictionCommand {
            command: RestrictionSubcommands::Grant(SubjectCommand {
                id: "12345".to_string(),
                operation: RestrictionOperation::Read,
                account_id: Some("acc-1".to_string()),
                group: None,
            }),
        };
        assert!(matches!(cmd.command, RestrictionSubcommands::Grant(_)));
    }

    #[test]
    fn operation_as_str_maps() {
        assert_eq!(RestrictionOperation::Read.as_str(), "read");
        assert_eq!(RestrictionOperation::Update.as_str(), "update");
    }

    // ── execute() end-to-end (drives create_client + the API call) ──

    #[tokio::test]
    async fn get_execute_prints_restrictions() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/restriction",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"operation": "read"}]})),
            )
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        GetCommand {
            id: "12345".to_string(),
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn grant_execute_puts_user_restriction() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/restriction/byOperation/update/user",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        // Routed through the parent so the `Grant` dispatch arm is covered too.
        RestrictionCommand {
            command: RestrictionSubcommands::Grant(SubjectCommand {
                id: "12345".to_string(),
                operation: RestrictionOperation::Update,
                account_id: Some("0000000000000000000acc01".to_string()),
                group: None,
            }),
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn grant_looks_the_group_up_and_puts_it_by_id() {
        let server = wiremock::MockServer::start().await;
        mount_devs_group(&server).await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let mut out = Vec::<u8>::new();
        SubjectCommand {
            id: "12345".to_string(),
            operation: RestrictionOperation::Update,
            account_id: None,
            group: Some("devs".to_string()),
        }
        .grant_with_io(&api, &mut out)
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("Granted update restriction on page 12345 to group devs ({DEVS_ID}).\n")
        );
        assert_eq!(
            described(&server.received_requests().await.unwrap()),
            [
                "GET /wiki/rest/api/group/picker?query=devs&limit=200".to_string(),
                format!(
                    "PUT /wiki/rest/api/content/12345/restriction/byOperation/update/byGroupId/{DEVS_ID}"
                ),
            ]
        );
    }

    #[tokio::test]
    async fn grant_of_an_unknown_group_sends_no_write() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let mut out = Vec::<u8>::new();
        let err = SubjectCommand {
            id: "12345".to_string(),
            operation: RestrictionOperation::Read,
            account_id: None,
            group: Some("nobody".to_string()),
        }
        .grant_with_io(&api, &mut out)
        .await
        .unwrap_err();
        assert!(err.to_string().contains("No Confluence group"), "{err}");
        assert!(out.is_empty());
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
    }

    #[tokio::test]
    async fn revoke_execute_deletes_group_restriction_by_id() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        mount_devs_group(&server).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(format!(
                "/wiki/rest/api/content/12345/restriction/byOperation/read/byGroupId/{DEVS_ID}"
            )))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        // Routed through the parent so the `Revoke` dispatch arm is covered too.
        RestrictionCommand {
            command: RestrictionSubcommands::Revoke(revoke_command(true, false)),
        }
        .execute()
        .await
        .unwrap();
    }

    fn revoke_command(force: bool, dry_run: bool) -> RevokeCommand {
        RevokeCommand {
            subject: SubjectCommand {
                id: "12345".to_string(),
                operation: RestrictionOperation::Read,
                account_id: None,
                group: Some("devs".to_string()),
            },
            force,
            dry_run,
        }
    }

    /// Runs `command` against a site that knows the `devs` group and accepts
    /// the revocation, with `input` on standard input; returns its result, its
    /// output and the requests that changed something.
    async fn run_revoke(
        command: RevokeCommand,
        input: &[u8],
    ) -> (Result<()>, String, Vec<wiremock::Request>) {
        let server = wiremock::MockServer::start().await;
        mount_devs_group(&server).await;
        // The group holds the restriction (rust-works/jiraiya#490).
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/rest/api/content/12345/restriction/byOperation/read/byGroupId/{DEVS_ID}"
            )))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let mut reader = io::Cursor::new(input.to_vec());
        let mut writer = Vec::<u8>::new();
        let result = command
            .execute_with_io(&api, &mut reader, &mut writer)
            .await;
        let writes = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method.as_str() != "GET")
            .collect();
        (result, String::from_utf8(writer).unwrap(), writes)
    }

    #[tokio::test]
    async fn revoke_asks_before_revoking() {
        let (result, out, writes) = run_revoke(revoke_command(false, false), b"n\n").await;
        result.unwrap();
        assert_eq!(
            out,
            format!(
                "Revoke read restriction on page 12345 from group devs ({DEVS_ID})? [y/N] Cancelled.\n"
            )
        );
        assert!(writes.is_empty());

        let (result, out, writes) = run_revoke(revoke_command(false, false), b"y\n").await;
        result.unwrap();
        assert!(
            out.ends_with(&format!(
                "Revoked read restriction on page 12345 from group devs ({DEVS_ID}).\n"
            )),
            "{out}"
        );
        assert_eq!(
            described(&writes),
            [format!(
            "DELETE /wiki/rest/api/content/12345/restriction/byOperation/read/byGroupId/{DEVS_ID}"
        )]
        );

        let (result, _, writes) = run_revoke(revoke_command(false, false), b"").await;
        assert!(result.unwrap_err().to_string().contains("Pass --force"));
        assert!(writes.is_empty());
    }

    #[tokio::test]
    async fn revoke_dry_run_only_describes_the_revocation() {
        for force in [false, true] {
            let (result, out, writes) = run_revoke(revoke_command(force, true), b"").await;
            result.unwrap();
            assert_eq!(
                out,
                format!(
                    "Would revoke read restriction on page 12345 from group devs ({DEVS_ID}).\n"
                )
            );
            assert!(writes.is_empty());
        }
    }

    /// A user's revocation reads only whether the user holds the restriction
    /// (rust-works/jiraiya#490), and sends nothing.
    #[tokio::test]
    async fn revoke_dry_run_for_a_user_sends_nothing() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/restriction/byOperation/read/user",
            ))
            .and(wiremock::matchers::query_param(
                "accountId",
                "0000000000000000000acc01",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let mut command = revoke_command(false, true);
        command.subject.group = None;
        command.subject.account_id = Some("0000000000000000000acc01".to_string());
        let mut writer = Vec::<u8>::new();
        command
            .execute_with_io(&api, &mut io::Cursor::new(Vec::new()), &mut writer)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(writer).unwrap(),
            "Would revoke read restriction on page 12345 from user 0000000000000000000acc01.\n"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// rust-works/jiraiya#490: a restriction the user does not hold is
    /// reported, with nothing asked or revoked, and a missing page fails.
    #[tokio::test]
    async fn revoke_of_a_restriction_that_is_not_there_revokes_nothing() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_delete_target(
            &server,
            "/wiki/api/v2/pages/12345",
            serde_json::json!({"id": "12345", "status": "current", "title": "T", "spaceId": "1", "version": {"number": 1}}),
        )
        .await;
        let api = ConfluenceApi::new(
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap(),
        );
        for (dry_run, input, outcome) in [
            (true, &b""[..], "would be revoked"),
            (false, &b"y\n"[..], "was revoked"),
        ] {
            let mut command = revoke_command(false, dry_run);
            command.subject.group = None;
            command.subject.account_id = Some("0000000000000000000acc01".to_string());
            let mut writer = Vec::<u8>::new();
            command
                .execute_with_io(&api, &mut io::Cursor::new(input.to_vec()), &mut writer)
                .await
                .unwrap();
            assert_eq!(
                String::from_utf8(writer).unwrap(),
                format!(
                    "Page 12345 has no read restriction for user 0000000000000000000acc01; \
                     nothing {outcome}.\n"
                )
            );
        }
        // A write failure on that line is reported.
        let mut command = revoke_command(false, true);
        command.subject.group = None;
        command.subject.account_id = Some("0000000000000000000acc01".to_string());
        let err = command
            .execute_with_io(
                &api,
                &mut io::Cursor::new(Vec::new()),
                &mut crate::test_support::failing_io::FailingWriter,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
        let mut command = revoke_command(false, true);
        command.subject.id = "99999".to_string();
        command.subject.group = None;
        command.subject.account_id = Some("0000000000000000000acc01".to_string());
        let mut writer = Vec::<u8>::new();
        let err = command
            .execute_with_io(&api, &mut io::Cursor::new(Vec::new()), &mut writer)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Page 99999 does not exist, or you cannot see it, so nothing was revoked"
        );
        assert!(writer.is_empty());
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn revoke_dry_run_rejects_what_the_revocation_would_reject() {
        let mut no_subject = revoke_command(false, true);
        no_subject.subject.group = None;
        let mut bad_id = revoke_command(false, true);
        bad_id.subject.id = "1/2".to_string();
        let mut unknown_group = revoke_command(false, true);
        unknown_group.subject.group = Some("nobody".to_string());
        for (command, wanted) in [
            (no_subject, "Specify a user"),
            (bad_id, "Invalid content ID"),
            (unknown_group, "No Confluence group has the name \"nobody\""),
        ] {
            let (result, out, writes) = run_revoke(command, b"").await;
            let err = result.unwrap_err().to_string();
            assert!(err.contains(wanted), "{err}");
            assert_eq!(out, "");
            assert!(writes.is_empty());
        }
    }
}
