//! CLI command for opening a JIRA issue in the web browser.

use anyhow::Result;
use clap::Parser;

use crate::atlassian::client::AtlassianClient;
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::atlassian::web;

/// Opens a JIRA issue in the web browser, or prints its URL.
#[derive(Parser)]
pub struct OpenCommand {
    /// JIRA issue key (e.g., PROJ-123), or the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Prints the URL instead of opening it. The URL is also printed when
    /// there is no display: an SSH session on macOS or Windows, or neither
    /// `DISPLAY` nor `WAYLAND_DISPLAY` set on Linux.
    #[arg(long, visible_alias = "no-browser")]
    pub print: bool,
}

impl OpenCommand {
    /// Opens the issue.
    pub fn execute(self) -> Result<()> {
        self.execute_with(create_client)
    }

    /// Runs with an injected client factory, used only for the instance
    /// URL: no request is sent.
    fn execute_with(
        self,
        client: impl FnOnce() -> Result<(AtlassianClient, String)>,
    ) -> Result<()> {
        let (_client, instance_url) = client()?;
        let url = web::issue_url(&instance_url, &self.key)?;
        web::open_url(&url, self.print)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const SITE: &str = "https://example.atlassian.net";

    fn client() -> Result<(AtlassianClient, String)> {
        Ok((crate::test_support::pat_client(SITE), SITE.to_string()))
    }

    #[test]
    fn prints_the_issue_url() {
        let cmd = OpenCommand {
            key: "PROJ-1".to_string(),
            print: true,
        };
        cmd.execute_with(client).unwrap();
    }

    #[test]
    fn refuses_a_key_that_is_not_one_segment() {
        let cmd = OpenCommand {
            key: "../x".to_string(),
            print: true,
        };
        assert!(cmd.execute_with(client).is_err());
    }

    #[test]
    fn execute_reads_the_configured_instance() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.set_credentials(SITE);
        let cmd = OpenCommand {
            key: "PROJ-1".to_string(),
            print: true,
        };
        cmd.execute().unwrap();
    }

    #[test]
    fn parses_the_key_url_and_the_print_aliases() {
        #[derive(Parser)]
        struct Probe {
            #[command(flatten)]
            open: OpenCommand,
        }
        let probe = Probe::try_parse_from([
            "probe",
            "https://example.atlassian.net/browse/PROJ-7",
            "--no-browser",
        ])
        .unwrap();
        assert_eq!(probe.open.key, "PROJ-7");
        assert!(probe.open.print);
        crate::cli::atlassian::pasted_url::take_parsed_urls();
    }
}
