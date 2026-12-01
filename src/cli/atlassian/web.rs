//! Opening Jira and Confluence content in the web browser
//! (rust-works/jiraiya#446): `jira open`, `confluence open`, and `--web` on
//! the read and search commands.
//!
//! Each URL is built from the configured instance URL, with the user's key,
//! ID or query percent-encoded by [`crate::atlassian::request_url`], so it
//! cannot leave the site or add a parameter. It is then opened with the
//! platform's opener ([`SystemOpener`]), run directly with the URL as one
//! argument and never through a shell, or printed: with `--print`, when
//! there is no display to open it on ([`has_display`]), or when the opener
//! fails. Tests replace the opener with [`Opener`], and in test builds the
//! system opener refuses to run at all, so no test launches a browser.

use std::io::{self, Write};
use std::process::{Command, Stdio};

use anyhow::{bail, Result};
use clap::Args;

use crate::atlassian::auth::AuthMode;
use crate::atlassian::query_literal::jql_literal;
use crate::atlassian::request_url::{path_segment, query_value};
use crate::utils::env::{EnvSource, SystemEnv};

/// `--web` and `--print`, for a command that reads or searches.
#[derive(Args, Debug, Clone, Default)]
pub struct WebArgs {
    /// Opens the result in the web browser instead of outputting it. No
    /// request is sent; the URL is built from the instance URL.
    #[arg(long)]
    pub web: bool,

    /// With `--web`, prints the URL instead of opening it. The URL is also
    /// printed when there is no display (an SSH session, or no `DISPLAY` or
    /// `WAYLAND_DISPLAY` on Linux).
    #[arg(long, visible_alias = "no-browser", requires = "web")]
    pub print: bool,
}

/// The web address of issue `key`: `{instance}/browse/{key}`.
pub(crate) fn issue_url(instance_url: &str, key: &str) -> Result<String> {
    Ok(format!(
        "{instance_url}/browse/{}",
        path_segment("issue key", key)?
    ))
}

/// The web address of `keys`: the issue's own page for one key, and an
/// issue search for `key in (…)` for several, so they open in one tab.
pub(crate) fn issues_url(instance_url: &str, keys: &[String]) -> Result<String> {
    match keys {
        [] => bail!("No issue keys to open"),
        [key] => issue_url(instance_url, key),
        keys => {
            let quoted: Vec<String> = keys.iter().map(|key| jql_literal(key)).collect();
            Ok(jql_search_url(
                instance_url,
                &format!("key in ({})", quoted.join(", ")),
            ))
        }
    }
}

/// The web address of an issue search for `jql`:
/// `{instance}/issues/?jql={jql}`.
pub(crate) fn jql_search_url(instance_url: &str, jql: &str) -> String {
    format!("{instance_url}/issues/?jql={}", query_value(jql))
}

/// The web address of the issue search of saved filter `filter_id`:
/// `{instance}/issues/?filter={id}`.
pub(crate) fn filter_search_url(instance_url: &str, filter_id: &str) -> String {
    format!("{instance_url}/issues/?filter={}", query_value(filter_id))
}

/// The web address of Confluence page or blog post `id`. Confluence
/// redirects it to the content's own link, which carries the space and, for
/// a blog post, its date, neither of which the ID alone gives. `mode` picks
/// the deployment ([`confluence_base`]).
pub(crate) fn content_url(instance_url: &str, mode: AuthMode, id: &str) -> String {
    format!(
        "{}/pages/viewpage.action?pageId={}",
        confluence_base(instance_url, mode),
        query_value(id)
    )
}

/// The web address of a Confluence search for `cql`.
///
/// Cloud takes it at `/wiki/search`. Its `dosearchsite.action`, which
/// Server and Data Center use, redirects there with the query decoded, so a
/// query holding `&` would be cut short.
pub(crate) fn cql_search_url(instance_url: &str, mode: AuthMode, cql: &str) -> String {
    let page = match mode {
        AuthMode::Basic => "search",
        AuthMode::Bearer => "dosearchsite.action",
    };
    format!(
        "{}/{page}?cql={}",
        confluence_base(instance_url, mode),
        query_value(cql)
    )
}

/// Where Confluence's pages are: under `/wiki` on Cloud (an API token), and
/// at the instance URL, which holds any context path, on Server and Data
/// Center (a personal access token); see
/// [`crate::atlassian::confluence_deployment`].
fn confluence_base(instance_url: &str, mode: AuthMode) -> String {
    match mode {
        AuthMode::Basic => format!("{instance_url}/wiki"),
        AuthMode::Bearer => instance_url.to_string(),
    }
}

/// The operating system family, which picks the opener and how a display is
/// detected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Os {
    /// macOS: `open`.
    Mac,
    /// Windows: the URL protocol handler, through `rundll32`.
    Windows,
    /// Linux and the other Unix systems: `xdg-open`.
    OtherUnix,
}

impl Os {
    /// The system this binary was built for.
    pub(crate) fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Mac
        } else if cfg!(windows) {
            Self::Windows
        } else {
            Self::OtherUnix
        }
    }
}

/// Whether a browser opened on `os` with environment `env` would show on
/// the user's screen.
///
/// In an SSH session on macOS or Windows it would open on the remote
/// machine, so there is none. On Linux and the other Unix systems there is
/// one only when `DISPLAY` or `WAYLAND_DISPLAY` is set, which covers SSH
/// without X forwarding and a console or headless machine.
pub(crate) fn has_display(os: Os, env: &impl EnvSource) -> bool {
    let set = |key: &str| env.var(key).is_some_and(|value| !value.is_empty());
    match os {
        Os::Mac | Os::Windows => !(set("SSH_CONNECTION") || set("SSH_TTY")),
        Os::OtherUnix => set("DISPLAY") || set("WAYLAND_DISPLAY"),
    }
}

/// Opens a URL in the browser. [`SystemOpener`] is the real one; tests pass
/// their own.
pub(crate) trait Opener {
    /// Opens `url`, or fails saying why.
    fn open(&self, url: &str) -> Result<()>;
}

/// The platform's opener, run directly (no shell); see [`opener_command`].
pub(crate) struct SystemOpener;

impl Opener for SystemOpener {
    fn open(&self, url: &str) -> Result<()> {
        launch(opener_command(Os::current(), url))
    }
}

/// The command that opens `url` on `os`, with the URL as its own argument.
///
/// Windows uses `rundll32 url.dll,FileProtocolHandler` rather than
/// `cmd /c start`: `cmd` would parse the URL's `&`, `^` and `%` itself. The
/// URL, built from the validated instance URL, starts with `https://` (or
/// `http://`), so no opener can read it as an option.
pub(crate) fn opener_command(os: Os, url: &str) -> Command {
    let mut command = match os {
        Os::Mac => Command::new("open"),
        Os::Windows => {
            let mut command = Command::new("rundll32");
            command.arg("url.dll,FileProtocolHandler");
            command
        }
        Os::OtherUnix => Command::new("xdg-open"),
    };
    command.arg(url).stdin(Stdio::null()).stdout(Stdio::null());
    command
}

/// Runs `command` and waits for it.
#[cfg(not(test))]
// patchcov: coverage ignore reason="process-bound: launches the real browser opener, which tests must never do; opener_command and deliver are the tested seams"
fn launch(mut command: Command) -> Result<()> {
    use anyhow::Context;
    let program = command.get_program().to_string_lossy().into_owned();
    let status = command
        .status()
        .with_context(|| format!("Failed to run {program}"))?;
    if !status.success() {
        bail!("{program} exited with {status}");
    }
    Ok(())
} // patchcov: coverage end

/// Test builds never launch a browser: the system opener fails instead, so
/// a test that reaches it prints the URL as when the opener is missing.
#[cfg(test)]
fn launch(command: Command) -> Result<()> {
    bail!(
        "test builds do not run {}",
        command.get_program().to_string_lossy()
    )
}

/// Opens each of `urls` with `opener`, or writes it to `out`, one per line:
/// with `print`, or when there is no `display`, or (after a warning on
/// `err`) when the opener fails.
pub(crate) fn deliver(
    urls: &[String],
    print: bool,
    display: bool,
    opener: &dyn Opener,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    for url in urls {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            bail!("Refusing to open {url:?}: it is not an http(s) URL");
        }
        if print || !display {
            writeln!(out, "{url}")?;
            continue;
        }
        match opener.open(url) {
            Ok(()) => writeln!(err, "Opening {url} in your browser.")?,
            Err(error) => {
                writeln!(
                    err,
                    "warning: could not open a browser ({error:#}); open this URL instead:"
                )?;
                writeln!(out, "{url}")?;
            }
        }
    }
    Ok(())
}

/// Opens `urls` in the browser, or prints them to standard output (see
/// [`deliver`]), detecting the display from the process environment.
pub(crate) fn open_urls(urls: &[String], print: bool) -> Result<()> {
    deliver(
        urls,
        print,
        has_display(Os::current(), &SystemEnv),
        &SystemOpener,
        &mut io::stdout().lock(),
        &mut io::stderr().lock(),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::test_support::env::MapEnv;

    const SITE: &str = "https://example.atlassian.net";

    /// An opener that records what it was asked to open, and fails when
    /// told to.
    #[derive(Default)]
    pub(crate) struct RecordingOpener {
        pub(crate) opened: RefCell<Vec<String>>,
        pub(crate) fail: bool,
    }

    impl Opener for RecordingOpener {
        fn open(&self, url: &str) -> Result<()> {
            if self.fail {
                bail!("no opener here");
            }
            self.opened.borrow_mut().push(url.to_string());
            Ok(())
        }
    }

    /// Runs [`deliver`], returning standard output and standard error.
    fn run(
        urls: &[&str],
        print: bool,
        display: bool,
        opener: &RecordingOpener,
    ) -> (Result<()>, String, String) {
        let urls: Vec<String> = urls.iter().map(ToString::to_string).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let result = deliver(&urls, print, display, opener, &mut out, &mut err);
        (
            result,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn issue_urls() {
        assert_eq!(
            issue_url(SITE, "PROJ-1").unwrap(),
            "https://example.atlassian.net/browse/PROJ-1"
        );
        // A self-hosted context path is kept.
        assert_eq!(
            issue_url("https://jira.example.com/jira", "PROJ-1").unwrap(),
            "https://jira.example.com/jira/browse/PROJ-1"
        );
        // A key cannot add a segment or a query.
        assert!(issue_url(SITE, "../admin").is_err());
        assert_eq!(
            issue_url(SITE, "A?b#c").unwrap(),
            "https://example.atlassian.net/browse/A%3Fb%23c"
        );
    }

    #[test]
    fn several_issues_open_as_one_search() {
        let keys = vec!["PROJ-1".to_string(), "PROJ-2".to_string()];
        assert_eq!(
            issues_url(SITE, &keys).unwrap(),
            "https://example.atlassian.net/issues/?jql=key%20in%20%28%22PROJ-1%22%2C%20%22PROJ-2%22%29"
        );
        assert_eq!(
            issues_url(SITE, &keys[..1]).unwrap(),
            "https://example.atlassian.net/browse/PROJ-1"
        );
        assert!(issues_url(SITE, &[]).is_err());
    }

    #[test]
    fn search_urls_encode_the_query() {
        assert_eq!(
            jql_search_url(SITE, "project = \"A&B\" AND text ~ 'x#y' ORDER BY rank"),
            "https://example.atlassian.net/issues/?jql=project%20%3D%20%22A%26B%22%20AND%20text%20~%20%27x%23y%27%20ORDER%20BY%20rank"
        );
        assert_eq!(
            filter_search_url(SITE, "10000&x=1"),
            "https://example.atlassian.net/issues/?filter=10000%26x%3D1"
        );
        assert_eq!(
            cql_search_url(SITE, AuthMode::Basic, "space = \"S\" AND title ~ \"a+b\""),
            "https://example.atlassian.net/wiki/search?cql=space%20%3D%20%22S%22%20AND%20title%20~%20%22a%2Bb%22"
        );
    }

    #[test]
    fn content_urls() {
        assert_eq!(
            content_url(SITE, AuthMode::Basic, "123456"),
            "https://example.atlassian.net/wiki/pages/viewpage.action?pageId=123456"
        );
        assert_eq!(
            content_url(SITE, AuthMode::Basic, "1&x=2"),
            "https://example.atlassian.net/wiki/pages/viewpage.action?pageId=1%26x%3D2"
        );
    }

    /// Server and Data Center have no `/wiki` of their own: their pages are
    /// under the instance URL, context path included.
    #[test]
    fn server_confluence_urls() {
        let site = "https://wiki.example.com/confluence";
        assert_eq!(
            content_url(site, AuthMode::Bearer, "123456"),
            "https://wiki.example.com/confluence/pages/viewpage.action?pageId=123456"
        );
        assert_eq!(
            cql_search_url(site, AuthMode::Bearer, "type = page"),
            "https://wiki.example.com/confluence/dosearchsite.action?cql=type%20%3D%20page"
        );
    }

    #[test]
    fn every_url_parses_back_to_the_site() {
        let urls = [
            issue_url(SITE, "PROJ-1").unwrap(),
            jql_search_url(SITE, "a = \"b c\" & d"),
            cql_search_url(SITE, AuthMode::Basic, "x ~ \"#\""),
            content_url(SITE, AuthMode::Basic, "1"),
        ];
        for raw in urls {
            let url = url::Url::parse(&raw).unwrap();
            assert_eq!(url.host_str(), Some("example.atlassian.net"), "{raw}");
            assert!(url.fragment().is_none(), "{raw}");
            assert!(url.query_pairs().count() <= 1, "{raw}");
        }
    }

    #[test]
    fn display_detection() {
        let none = MapEnv::new();
        let ssh = MapEnv::new().with("SSH_CONNECTION", "10.0.0.1 1 10.0.0.2 22");
        let ssh_tty = MapEnv::new().with("SSH_TTY", "/dev/pts/0");
        let x = MapEnv::new().with("DISPLAY", ":0");
        let x_over_ssh = x.clone().with("SSH_CONNECTION", "10.0.0.1 1 10.0.0.2 22");
        let wayland = MapEnv::new().with("WAYLAND_DISPLAY", "wayland-0");
        let blank = MapEnv::new().with("DISPLAY", "");

        assert!(has_display(Os::Mac, &none));
        assert!(!has_display(Os::Mac, &ssh));
        assert!(!has_display(Os::Mac, &ssh_tty));
        assert!(has_display(Os::Windows, &none));
        assert!(!has_display(Os::Windows, &ssh));

        assert!(!has_display(Os::OtherUnix, &none));
        assert!(!has_display(Os::OtherUnix, &ssh));
        assert!(!has_display(Os::OtherUnix, &blank));
        assert!(has_display(Os::OtherUnix, &x));
        assert!(has_display(Os::OtherUnix, &x_over_ssh));
        assert!(has_display(Os::OtherUnix, &wayland));
    }

    #[test]
    fn opener_commands_take_the_url_as_one_argument() {
        let url = "https://example.atlassian.net/issues/?jql=a%20%26%20b&x";
        let parts = |os| {
            let command = opener_command(os, url);
            let mut parts = vec![command.get_program().to_string_lossy().into_owned()];
            parts.extend(command.get_args().map(|a| a.to_string_lossy().into_owned()));
            parts
        };
        assert_eq!(parts(Os::Mac), ["open", url]);
        assert_eq!(parts(Os::OtherUnix), ["xdg-open", url]);
        assert_eq!(
            parts(Os::Windows),
            ["rundll32", "url.dll,FileProtocolHandler", url]
        );
        let _ = Os::current();
    }

    #[test]
    fn the_system_opener_never_runs_in_tests() {
        let message = SystemOpener.open(SITE).unwrap_err().to_string();
        assert!(message.contains("test builds do not run"), "{message}");
    }

    #[test]
    fn opens_each_url_when_there_is_a_display() {
        let opener = RecordingOpener::default();
        let (result, out, err) = run(&[SITE, "http://localhost:1/x"], false, true, &opener);
        result.unwrap();
        assert_eq!(*opener.opened.borrow(), [SITE, "http://localhost:1/x"]);
        assert_eq!(out, "");
        assert!(
            err.contains(&format!("Opening {SITE} in your browser.")),
            "{err}"
        );
    }

    #[test]
    fn print_writes_the_urls_and_opens_nothing() {
        let opener = RecordingOpener::default();
        let (result, out, err) = run(&[SITE, SITE], true, true, &opener);
        result.unwrap();
        assert!(opener.opened.borrow().is_empty());
        assert_eq!(out, format!("{SITE}\n{SITE}\n"));
        assert_eq!(err, "");
    }

    /// SSH set and `DISPLAY` unset on Linux: the URL is printed, not opened.
    #[test]
    fn no_display_falls_back_to_printing() {
        let env = MapEnv::new().with("SSH_CONNECTION", "10.0.0.1 1 10.0.0.2 22");
        let display = has_display(Os::OtherUnix, &env);
        let opener = RecordingOpener::default();
        let (result, out, _) = run(&[SITE], false, display, &opener);
        result.unwrap();
        assert!(opener.opened.borrow().is_empty());
        assert_eq!(out, format!("{SITE}\n"));
    }

    #[test]
    fn a_failing_opener_falls_back_to_printing() {
        let opener = RecordingOpener {
            fail: true,
            ..RecordingOpener::default()
        };
        let (result, out, err) = run(&[SITE], false, true, &opener);
        result.unwrap();
        assert_eq!(out, format!("{SITE}\n"));
        assert!(
            err.contains("could not open a browser (no opener here)"),
            "{err}"
        );
    }

    #[test]
    fn only_http_urls_are_opened_or_printed() {
        let opener = RecordingOpener::default();
        for url in ["file:///etc/passwd", "-a Calculator", "javascript:alert(1)"] {
            let (result, out, _) = run(&[url], false, true, &opener);
            assert!(result.is_err(), "{url}");
            assert_eq!(out, "");
        }
        assert!(opener.opened.borrow().is_empty());
    }

    #[test]
    fn open_urls_prints_with_print() {
        open_urls(&[SITE.to_string()], true).unwrap();
    }

    /// `--web` and `--print` parse on every command that has them, and
    /// `--web` refuses the flags that shape the output it replaces.
    #[test]
    fn web_parses_and_conflicts_with_the_output_flags() {
        use clap::Parser;
        let parse = |args: &str| {
            let argv: Vec<&str> = std::iter::once("jiraiya")
                .chain(args.split_whitespace())
                .collect();
            crate::cli::Cli::try_parse_from(argv).map(|_| ())
        };
        for ok in [
            "jira open PROJ-1 --print",
            "jira open PROJ-1 --no-browser",
            "confluence open 123456 --print",
            "jira read PROJ-1 PROJ-2 --web --print",
            "jira search --project PROJ --web",
            "jira search --filter 10000 --web --no-browser",
            "confluence read 123456 --web",
            "confluence blog read 123456 --web --print",
            "confluence search --space SPACE --web --print",
        ] {
            assert!(parse(ok).is_ok(), "{ok}");
        }
        for refused in [
            "jira read PROJ-1 --print",
            "jira read PROJ-1 --web --out-file x",
            "jira read PROJ-1 --web --format adf",
            "jira read PROJ-1 --web --fields x",
            "jira read PROJ-1 --web --all-fields",
            "jira search --project PROJ --web --count",
            "jira search --project PROJ --web --limit 5",
            "jira search --project PROJ --web -o json",
            "confluence read 123456 --web --version 2",
            "confluence read 123456 --web --out-file x",
            "confluence blog read 123456 --web --version 2",
            "confluence search --space SPACE --web --limit 5",
            "confluence search --space SPACE --web --excerpt none",
        ] {
            let message = parse(refused).unwrap_err().to_string();
            assert!(
                message.contains("cannot be used with") || message.contains("required"),
                "{refused}: {message}"
            );
        }
    }

    /// Every command that opens a URL builds it from the configured
    /// instance and sends no request.
    #[tokio::test(flavor = "current_thread")]
    async fn web_commands_send_no_request() {
        use clap::Parser;
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let server = wiremock::MockServer::start().await;
        let _home = guard.set_credentials(&server.uri());
        for args in [
            "jira open PROJ-1 --print",
            "confluence open 123456 --print",
            "jira read PROJ-1 PROJ-2 --web --print",
            "jira search --jql project=PROJ --web --print",
            "jira search --filter 10000 --web --print",
            "confluence read 123456 --web --print",
            "confluence blog read 123456 --web --print",
            "confluence search --space SPACE --web --print",
        ] {
            let argv: Vec<&str> = std::iter::once("jiraiya")
                .chain(args.split_whitespace())
                .collect();
            let cli = crate::cli::Cli::try_parse_from(argv).unwrap();
            cli.execute()
                .await
                .unwrap_or_else(|e| panic!("{args}: {e:#}"));
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn print_requires_web_and_has_a_no_browser_alias() {
        use clap::Parser;
        #[derive(Parser)]
        struct Probe {
            #[command(flatten)]
            web: WebArgs,
        }
        let probe = Probe::try_parse_from(["probe", "--web", "--no-browser"]).unwrap();
        assert!(probe.web.web && probe.web.print);
        assert!(Probe::try_parse_from(["probe", "--print"]).is_err());
    }
}
