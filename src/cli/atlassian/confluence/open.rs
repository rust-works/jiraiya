//! CLI command for opening a Confluence page or blog post in the web browser.

use anyhow::Result;
use clap::Parser;

use crate::atlassian::client::AtlassianClient;
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::atlassian::web;

/// Opens a Confluence page or blog post in the web browser, or prints its URL.
#[derive(Parser)]
pub struct OpenCommand {
    /// Confluence page or blog post ID (e.g., 12345678), or its URL.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: String,

    /// Prints the URL instead of opening it. The URL is also printed when
    /// there is no display: an SSH session on macOS or Windows, or neither
    /// `DISPLAY` nor `WAYLAND_DISPLAY` set on Linux.
    #[arg(long, visible_alias = "no-browser")]
    pub print: bool,
}

impl OpenCommand {
    /// Opens the page or blog post.
    pub fn execute(self) -> Result<()> {
        self.execute_with(create_client)
    }

    /// Runs with an injected client factory, used only for the instance URL
    /// and deployment: no request is sent.
    fn execute_with(
        self,
        client: impl FnOnce() -> Result<(AtlassianClient, String)>,
    ) -> Result<()> {
        let (client, instance_url) = client()?;
        let url = web::content_url(&instance_url, client.auth_mode(), &self.id)?;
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
    fn prints_the_content_url() {
        let cmd = OpenCommand {
            id: "123456".to_string(),
            print: true,
        };
        cmd.execute_with(client).unwrap();
    }

    #[test]
    fn execute_reads_the_configured_instance() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.set_credentials(SITE);
        let cmd = OpenCommand {
            id: "123456".to_string(),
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
            "https://example.atlassian.net/wiki/spaces/S/blog/2026/01/31/13/T",
            "--no-browser",
        ])
        .unwrap();
        assert_eq!(probe.open.id, "13");
        assert!(probe.open.print);
        crate::cli::atlassian::pasted_url::take_parsed_urls();
    }
}
