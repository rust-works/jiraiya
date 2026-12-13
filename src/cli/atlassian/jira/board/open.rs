//! CLI command for opening a JIRA agile board in the web browser.

use anyhow::Result;
use clap::Parser;

use crate::atlassian::client::AtlassianClient;
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::atlassian::web;

/// Opens a JIRA board in the web browser, or prints its URL.
#[derive(Parser)]
pub struct OpenCommand {
    /// Board ID. Also takes the board's URL.
    #[arg(value_name = "ID", value_parser = pasted_url::board_id)]
    pub board_id: u64,

    /// Prints the URL instead of opening it. The URL is also printed when
    /// there is no display: an SSH session on macOS or Windows, or neither
    /// `DISPLAY` nor `WAYLAND_DISPLAY` set on Linux.
    #[arg(long, visible_alias = "no-browser")]
    pub print: bool,
}

impl OpenCommand {
    /// Opens the board.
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
        web::open_url(&web::board_url(&instance_url, self.board_id), self.print)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const SITE: &str = "https://example.atlassian.net";

    #[derive(Parser)]
    struct Probe {
        #[command(flatten)]
        open: OpenCommand,
    }

    fn parse(args: &[&str]) -> clap::error::Result<OpenCommand> {
        let probe = Probe::try_parse_from(std::iter::once("probe").chain(args.iter().copied()));
        crate::cli::atlassian::pasted_url::take_parsed_urls();
        probe.map(|probe| probe.open)
    }

    #[test]
    fn prints_the_board_url() {
        let cmd = OpenCommand {
            board_id: 3,
            print: true,
        };
        cmd.execute_with(|| Ok((crate::test_support::pat_client(SITE), SITE.to_string())))
            .unwrap();
    }

    #[test]
    fn a_client_that_cannot_be_made_fails_the_command() {
        let cmd = OpenCommand {
            board_id: 3,
            print: true,
        };
        let error = cmd
            .execute_with(|| anyhow::bail!("no credentials"))
            .unwrap_err();
        assert_eq!(error.to_string(), "no credentials");
    }

    #[test]
    fn execute_reads_the_configured_instance() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.set_credentials(SITE);
        let cmd = OpenCommand {
            board_id: 3,
            print: true,
        };
        cmd.execute().unwrap();
    }

    /// Each address Jira Cloud serves a board at names it, as does the one
    /// this command prints.
    #[test]
    fn parses_the_id_every_board_url_and_the_print_aliases() {
        for path in [
            "jira/software/projects/PROJ/boards/7",
            "jira/software/c/projects/PROJ/boards/7/backlog",
            "jira/people/abc123/boards/7",
            "secure/RapidBoard.jspa?rapidView=7",
        ] {
            let url = format!("{SITE}/{path}");
            assert_eq!(parse(&[&url]).unwrap().board_id, 7, "{path}");
        }
        let cmd = parse(&["7", "--no-browser"]).unwrap();
        assert_eq!(cmd.board_id, 7);
        assert!(cmd.print);
        assert!(!parse(&["7"]).unwrap().print);
        for bad in ["x", "-1", "1&x=2", ""] {
            assert!(parse(&[bad]).is_err(), "{bad}");
        }
        assert!(parse(&[]).is_err());
    }
}
