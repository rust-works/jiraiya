//! Opening Jira and Confluence content in the web browser
//! (rust-works/jiraiya#446): `jira open`, `jira board open`,
//! `confluence open`, and `--web` on the read and search commands.
//!
//! Each URL is built from the configured instance URL, with the user's key,
//! ID or query percent-encoded by [`crate::atlassian::request_url`], so it
//! cannot leave the site or add a parameter. It is then opened with the
//! platform's opener ([`SystemOpener`]), run directly with the URL as one
//! argument and never through a shell, or printed: with `--print`, when
//! there is no display to open it on ([`has_display`]), or when the opener
//! fails at once. Tests replace the opener with [`Opener`], and in test builds the
//! system opener refuses to run at all, so no test launches a browser.

use std::io::{self, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::Args;

use crate::atlassian::auth::AuthMode;
use crate::atlassian::query_literal::jql_literal;
use crate::atlassian::request_url::{path_segment, query_value};
use crate::utils::env::{EnvSource, SystemEnv};
use crate::utils::terminal::safe_writeln;

/// `--web` and `--print`, for a command that reads or searches.
#[derive(Args, Debug, Clone, Default)]
pub struct WebArgs {
    /// Opens the result in the web browser instead of outputting it. No
    /// request is sent; the URL is built from the instance URL.
    #[arg(long)]
    pub web: bool,

    /// With `--web`, prints the URL instead of opening it. The URL is also
    /// printed when there is no display: an SSH session on macOS or Windows,
    /// or neither `DISPLAY` nor `WAYLAND_DISPLAY` set on Linux.
    // A flag that conflicts with `--web` must conflict with this too: clap
    // drops `requires` when the required flag conflicts with one given.
    #[arg(long, visible_alias = "no-browser", requires = "web")]
    pub print: bool,
}

/// The longest URL opened or printed. Jira Cloud answers one of 8,196 bytes
/// and refuses one of 8,416 (HTTP 414).
const MAX_URL_BYTES: usize = 8000;

/// The web address of issue `key`: `{instance}/browse/{key}`.
pub(crate) fn issue_url(instance_url: &str, key: &str) -> Result<String> {
    Ok(format!(
        "{instance_url}/browse/{}",
        path_segment("issue key", key.trim())?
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
pub(crate) fn filter_search_url(instance_url: &str, filter_id: &str) -> Result<String> {
    Ok(format!(
        "{instance_url}/issues/?filter={}",
        numeric_id("filter ID", filter_id)?
    ))
}

/// The web address of agile board `board_id`:
/// `{instance}/secure/RapidBoard.jspa?rapidView={id}`.
///
/// Jira redirects it to the board's page, whose path depends on where the
/// board is: a team-managed project, a company-managed one or a user. So no
/// request has to find that out, and Server and Data Center serve the board
/// at this address too.
pub(crate) fn board_url(instance_url: &str, board_id: u64) -> String {
    format!("{instance_url}/secure/RapidBoard.jspa?rapidView={board_id}")
}

/// The web address of Confluence page or blog post `id`. Confluence
/// redirects it to the content's own link, which carries the space and, for
/// a blog post, its date, neither of which the ID alone gives. `mode` picks
/// the deployment ([`confluence_base`]).
pub(crate) fn content_url(instance_url: &str, mode: AuthMode, id: &str) -> Result<String> {
    Ok(format!(
        "{}/pages/viewpage.action?pageId={}",
        confluence_base(instance_url, mode),
        numeric_id("content ID", id)?
    ))
}

/// `value`, trimmed, if it is a number, as every page, blog post and filter
/// ID is. No request checks it, so anything else would open an error page.
fn numeric_id<'a>(what: &str, value: &'a str) -> Result<&'a str> {
    let id = value.trim();
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
        bail!("Invalid {what} {value:?}: it must be a number");
    }
    Ok(id)
}

/// The web address of a Confluence search for `cql`.
///
/// Cloud takes it at `/wiki/search`. Its `dosearchsite.action`, which
/// Server and Data Center use, redirects there with the query decoded, so a
/// query holding `&` would be cut short.
pub(crate) fn cql_search_url(instance_url: &str, mode: AuthMode, cql: &str) -> String {
    let page = match mode {
        AuthMode::Basic | AuthMode::OAuth => "search",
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
        AuthMode::Basic | AuthMode::OAuth => format!("{instance_url}/wiki"),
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
        Self::from_name(std::env::consts::OS)
    }

    /// The family of the system [`std::env::consts::OS`] calls `name`.
    fn from_name(name: &str) -> Self {
        match name {
            "macos" => Self::Mac,
            "windows" => Self::Windows,
            _ => Self::OtherUnix,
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

/// How long to wait for the opener to fail before leaving it running.
#[cfg(not(test))]
const OPENER_PATIENCE: Duration = Duration::from_secs(3);

#[cfg(not(test))]
impl Opener for SystemOpener {
    // patchcov: coverage ignore reason="process-bound: launches the real browser opener, which tests must never do; opener_command, run_opener and deliver are the tested seams"
    fn open(&self, url: &str) -> Result<()> {
        run_opener(opener_command(Os::current(), url), OPENER_PATIENCE)
    } // patchcov: coverage end
}

/// Test builds never launch a browser: the system opener fails instead, so
/// a test that reaches it prints the URL as when the opener is missing.
#[cfg(test)]
impl Opener for SystemOpener {
    fn open(&self, url: &str) -> Result<()> {
        let command = opener_command(Os::current(), url);
        bail!(
            "test builds do not run {}",
            command.get_program().to_string_lossy()
        )
    }
}

/// The command that opens `url` on `os`, with the URL as its own argument.
///
/// Windows uses `rundll32 url.dll,FileProtocolHandler` rather than
/// `cmd /c start`: `cmd` would parse the URL's `&`, `^` and `%` itself. The
/// URL, built from the validated instance URL, starts with `https://` (or
/// `http://`), so no opener can read it as an option.
///
/// The opener's streams are closed off, and on Unix it has a process group
/// of its own, so a browser it starts neither writes to the terminal nor
/// receives its Ctrl-C.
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
    command
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    command
}

/// Starts `command` and waits up to `patience` for it to fail. One still
/// running then is left to run: some `xdg-open` set-ups run the browser
/// itself, and return only when it is closed.
fn run_opener(mut command: Command, patience: Duration) -> Result<()> {
    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = command
        .spawn()
        .with_context(|| format!("Failed to run {program}"))?;
    let started = Instant::now();
    loop {
        let status = child
            .try_wait()
            .with_context(|| format!("Failed to wait for {program}"))?; // patchcov: coverage ignore-line reason="try_wait on a live, owned child fails only if waitpid itself errors, which a test cannot provoke"
        match status {
            Some(status) if !status.success() => bail!("{program} exited with {status}"),
            Some(_) => return Ok(()),
            None if started.elapsed() >= patience => return Ok(()),
            None => thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// Opens `url` with `opener`, or writes it to `out`: with `print`, or when
/// there is no `display`, or (after a warning on `err`) when the opener
/// fails.
///
/// # Errors
///
/// A URL that is not `http(s)`, or is longer than [`MAX_URL_BYTES`], and a
/// failure to write.
pub(crate) fn deliver(
    url: &str,
    print: bool,
    display: bool,
    opener: &dyn Opener,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        bail!("Refusing to open {url:?}: it is not an http(s) URL");
    }
    if url.len() > MAX_URL_BYTES {
        bail!(
            "The URL is {} bytes long, and a site refuses one much over {MAX_URL_BYTES}: \
             open fewer issues at once, or use a shorter query or a saved filter",
            url.len()
        );
    }
    if print || !display {
        safe_writeln!(out, "{url}")?;
        return Ok(());
    }
    match opener.open(url) {
        Ok(()) => safe_writeln!(err, "Opening {url} in your browser.")?,
        Err(error) => {
            safe_writeln!(
                err,
                "warning: could not open a browser ({error:#}); open this URL instead:"
            )?;
            safe_writeln!(out, "{url}")?;
        }
    }
    Ok(())
}

/// Opens `url` in the browser, or prints it to standard output (see
/// [`deliver`]), detecting the display from the process environment.
pub(crate) fn open_url(url: &str, print: bool) -> Result<()> {
    deliver(
        url,
        print,
        has_display(Os::current(), &SystemEnv),
        &SystemOpener,
        &mut io::stdout().lock(),
        &mut io::stderr().lock(),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::cell::RefCell;

    use clap::{CommandFactory, Parser};

    use super::*;
    use crate::cli::Cli;
    use crate::test_support::env::MapEnv;
    use crate::test_support::failing_io::assert_every_write_failure_propagates;

    const SITE: &str = "https://example.atlassian.net";

    /// An opener that records what it was asked to open, and fails when
    /// told to.
    #[derive(Default)]
    struct RecordingOpener {
        opened: RefCell<Vec<String>>,
        fail: bool,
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
        url: &str,
        print: bool,
        display: bool,
        opener: &RecordingOpener,
    ) -> (Result<()>, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let result = deliver(url, print, display, opener, &mut out, &mut err);
        (
            result,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    fn parse(args: &str) -> clap::error::Result<Cli> {
        Cli::try_parse_from(std::iter::once("jiraiya").chain(args.split_whitespace()))
    }

    #[test]
    fn issue_urls() {
        assert_eq!(
            issue_url(SITE, "PROJ-1").unwrap(),
            "https://example.atlassian.net/browse/PROJ-1"
        );
        // Surrounding space is not part of the key.
        assert_eq!(
            issue_url(SITE, " PROJ-1 ").unwrap(),
            "https://example.atlassian.net/browse/PROJ-1"
        );
        // A self-hosted context path is kept.
        assert_eq!(
            issue_url("https://jira.example.com/jira", "PROJ-1").unwrap(),
            "https://jira.example.com/jira/browse/PROJ-1"
        );
        // A key cannot add a segment, a query or a fragment.
        assert!(issue_url(SITE, "../admin").is_err());
        assert!(issue_url(SITE, " ").is_err());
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
        // A key cannot end its literal and add to the query.
        let keys = vec!["A\") OR (\"".to_string(), "B-1".to_string()];
        let url = url::Url::parse(&issues_url(SITE, &keys).unwrap()).unwrap();
        let (_, jql) = url.query_pairs().next().unwrap();
        assert_eq!(jql, r#"key in ("A\") OR (\"", "B-1")"#);
    }

    #[test]
    fn search_urls_encode_the_query() {
        assert_eq!(
            jql_search_url(SITE, "project = \"A&B\" AND text ~ 'x#y' ORDER BY rank"),
            "https://example.atlassian.net/issues/?jql=project%20%3D%20%22A%26B%22%20AND%20text%20~%20%27x%23y%27%20ORDER%20BY%20rank"
        );
        assert_eq!(
            filter_search_url(SITE, " 10000 ").unwrap(),
            "https://example.atlassian.net/issues/?filter=10000"
        );
        assert_eq!(
            cql_search_url(SITE, AuthMode::Basic, "space = \"S\" AND title ~ \"a+b\""),
            "https://example.atlassian.net/wiki/search?cql=space%20%3D%20%22S%22%20AND%20title%20~%20%22a%2Bb%22"
        );
    }

    #[test]
    fn board_urls() {
        assert_eq!(
            board_url(SITE, 3),
            "https://example.atlassian.net/secure/RapidBoard.jspa?rapidView=3"
        );
        // A self-hosted context path is kept.
        assert_eq!(
            board_url("https://jira.example.com/jira", 42),
            "https://jira.example.com/jira/secure/RapidBoard.jspa?rapidView=42"
        );
    }

    #[test]
    fn content_urls() {
        assert_eq!(
            content_url(SITE, AuthMode::Basic, "123456").unwrap(),
            "https://example.atlassian.net/wiki/pages/viewpage.action?pageId=123456"
        );
    }

    /// Nothing checks a content or filter ID with the site, so one that is
    /// not a number is refused rather than opened as an error page.
    #[test]
    fn ids_must_be_numbers() {
        for id in ["", " ", "abc", "1&x=2", "1 2", "-1"] {
            let message = content_url(SITE, AuthMode::Basic, id)
                .unwrap_err()
                .to_string();
            assert!(message.contains("Invalid content ID"), "{message}");
            let message = filter_search_url(SITE, id).unwrap_err().to_string();
            assert!(message.contains("Invalid filter ID"), "{message}");
        }
    }

    /// Server and Data Center have no `/wiki` of their own: their pages are
    /// under the instance URL, context path included.
    #[test]
    fn server_confluence_urls() {
        let site = "https://wiki.example.com/confluence";
        assert_eq!(
            content_url(site, AuthMode::Bearer, "123456").unwrap(),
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
            content_url(SITE, AuthMode::Basic, "1").unwrap(),
        ];
        for raw in urls {
            let url = url::Url::parse(&raw).unwrap();
            assert_eq!(url.host_str(), Some("example.atlassian.net"), "{raw}");
            assert!(url.fragment().is_none(), "{raw}");
            assert!(url.query_pairs().count() <= 1, "{raw}");
        }
    }

    #[test]
    fn os_families() {
        assert_eq!(Os::from_name("macos"), Os::Mac);
        assert_eq!(Os::from_name("windows"), Os::Windows);
        for unix in ["linux", "freebsd", "openbsd"] {
            assert_eq!(Os::from_name(unix), Os::OtherUnix, "{unix}");
        }
        assert_eq!(Os::current(), Os::from_name(std::env::consts::OS));
    }

    #[test]
    fn display_detection() {
        let none = MapEnv::new();
        let ssh = MapEnv::new().with("SSH_CONNECTION", "192.0.2.1 1 192.0.2.2 22");
        let ssh_tty = MapEnv::new().with("SSH_TTY", "/dev/pts/0");
        let x = MapEnv::new().with("DISPLAY", ":0");
        let x_over_ssh = x.clone().with("SSH_CONNECTION", "192.0.2.1 1 192.0.2.2 22");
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
    }

    #[test]
    fn the_system_opener_never_runs_in_tests() {
        let message = SystemOpener.open(SITE).unwrap_err().to_string();
        assert!(message.contains("test builds do not run"), "{message}");
    }

    #[test]
    fn a_missing_opener_is_an_error() {
        let command = Command::new("jiraiya-test-no-such-opener");
        let message = format!(
            "{:#}",
            run_opener(command, Duration::from_secs(5)).unwrap_err()
        );
        assert!(
            message.contains("Failed to run jiraiya-test-no-such-opener"),
            "{message}"
        );
    }

    /// `true`, `false` and `sleep` stand in for the opener.
    #[cfg(unix)]
    #[test]
    fn waits_for_the_opener_to_fail_and_no_longer_than_that() {
        let patience = Duration::from_secs(30);
        run_opener(Command::new("true"), patience).unwrap();
        let message = run_opener(Command::new("false"), patience)
            .unwrap_err()
            .to_string();
        assert!(message.starts_with("false exited with"), "{message}");

        // One still running when patience runs out is left running.
        let mut sleep = Command::new("sleep");
        sleep.arg("2");
        let started = Instant::now();
        run_opener(sleep, Duration::from_millis(50)).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn opens_the_url_when_there_is_a_display() {
        let opener = RecordingOpener::default();
        let (result, out, err) = run(SITE, false, true, &opener);
        result.unwrap();
        assert_eq!(*opener.opened.borrow(), [SITE]);
        assert_eq!(out, "");
        assert_eq!(err, format!("Opening {SITE} in your browser.\n"));
    }

    #[test]
    fn print_writes_the_url_and_opens_nothing() {
        let opener = RecordingOpener::default();
        let (result, out, err) = run("http://localhost:1/x", true, true, &opener);
        result.unwrap();
        assert!(opener.opened.borrow().is_empty());
        assert_eq!(out, "http://localhost:1/x\n");
        assert_eq!(err, "");
    }

    /// SSH set and `DISPLAY` unset on Linux: the URL is printed, not opened.
    #[test]
    fn no_display_falls_back_to_printing() {
        let env = MapEnv::new().with("SSH_CONNECTION", "192.0.2.1 1 192.0.2.2 22");
        let display = has_display(Os::OtherUnix, &env);
        let opener = RecordingOpener::default();
        let (result, out, err) = run(SITE, false, display, &opener);
        result.unwrap();
        assert!(opener.opened.borrow().is_empty());
        assert_eq!(out, format!("{SITE}\n"));
        assert_eq!(err, "");
    }

    #[test]
    fn a_failing_opener_falls_back_to_printing() {
        let opener = RecordingOpener {
            fail: true,
            ..RecordingOpener::default()
        };
        let (result, out, err) = run(SITE, false, true, &opener);
        result.unwrap();
        assert_eq!(out, format!("{SITE}\n"));
        assert!(
            err.contains("could not open a browser (no opener here)"),
            "{err}"
        );
    }

    #[test]
    fn every_failed_write_is_returned() {
        let working = RecordingOpener::default();
        let failing = RecordingOpener {
            fail: true,
            ..RecordingOpener::default()
        };
        let mut sink = Vec::new();
        // The printed URL, the "Opening" message, and after a failed opener
        // the warning and then the URL.
        assert_every_write_failure_propagates(|out| {
            deliver(SITE, true, true, &working, out, &mut sink)
        });
        assert_every_write_failure_propagates(|err| {
            deliver(SITE, false, true, &working, &mut sink, err)
        });
        assert_every_write_failure_propagates(|err| {
            deliver(SITE, false, true, &failing, &mut sink, err)
        });
        assert_every_write_failure_propagates(|out| {
            deliver(SITE, false, true, &failing, out, &mut sink)
        });
    }

    #[test]
    fn only_http_urls_are_opened_or_printed() {
        let opener = RecordingOpener::default();
        for url in ["file:///etc/passwd", "-a Calculator", "javascript:alert(1)"] {
            let (result, out, _) = run(url, false, true, &opener);
            assert!(result.is_err(), "{url}");
            assert_eq!(out, "");
        }
        assert!(opener.opened.borrow().is_empty());
    }

    #[test]
    fn a_url_the_site_would_refuse_is_not_opened() {
        let opener = RecordingOpener::default();
        let url = |length: usize| format!("{SITE}/{}", "a".repeat(length - SITE.len() - 1));
        let (result, _, _) = run(&url(MAX_URL_BYTES), false, true, &opener);
        result.unwrap();
        for print in [false, true] {
            let (result, out, _) = run(&url(MAX_URL_BYTES + 1), print, true, &opener);
            let message = result.unwrap_err().to_string();
            assert!(message.contains("8001 bytes long"), "{message}");
            assert_eq!(out, "");
        }
        assert_eq!(opener.opened.borrow().len(), 1);
    }

    #[test]
    fn open_url_prints_with_print() {
        open_url(SITE, true).unwrap();
    }

    #[test]
    fn print_requires_web_and_has_a_no_browser_alias() {
        #[derive(Parser)]
        struct Probe {
            #[command(flatten)]
            web: WebArgs,
        }
        let probe = Probe::try_parse_from(["probe", "--web", "--no-browser"]).unwrap();
        assert!(probe.web.web && probe.web.print);
        assert!(Probe::try_parse_from(["probe", "--print"]).is_err());
    }

    /// `--web` and `--print` parse on every command that has them, and
    /// `--web` refuses the flags that shape the output it replaces. So does
    /// `--print` without `--web`.
    #[test]
    fn web_parses_and_conflicts_with_the_output_flags() {
        for ok in [
            "jira open PROJ-1 --print",
            "jira open PROJ-1 --no-browser",
            "jira board open 3 --print",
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
        for (command, flags) in [
            ("jira read PROJ-1", "--out-file x"),
            ("jira read PROJ-1", "--output x"),
            ("jira read PROJ-1", "--format adf"),
            ("jira read PROJ-1", "--fields x"),
            ("jira read PROJ-1", "--all-fields"),
            ("jira search --project PROJ", "--count"),
            ("jira search --project PROJ", "--limit 5"),
            ("jira search --project PROJ", "--fields x"),
            ("jira search --project PROJ", "-o json"),
            ("confluence read 123456", "--version 2"),
            ("confluence read 123456", "--out-file x"),
            ("confluence read 123456", "--output x"),
            ("confluence read 123456", "--format adf"),
            ("confluence blog read 123456", "--version 2"),
            ("confluence blog read 123456", "--out-file x"),
            ("confluence blog read 123456", "--format adf"),
            ("confluence search --space SPACE", "--limit 5"),
            ("confluence search --space SPACE", "--excerpt none"),
            ("confluence search --space SPACE", "-o json"),
        ] {
            assert!(parse(&format!("{command} {flags}")).is_ok(), "{flags}");
            for web in ["--web", "--print", "--no-browser", "--web --print"] {
                let args = format!("{command} {flags} {web}");
                let message = parse(&args).err().expect(&args).to_string();
                assert!(message.contains("cannot be used with"), "{args}: {message}");
            }
        }
        let message = parse("jira read PROJ-1 --print").err().unwrap().to_string();
        assert!(message.contains("--web"), "{message}");
    }

    /// A new flag that `--web` refuses must be refused by `--print` too:
    /// without `--web`, it would otherwise be taken and `--print` ignored.
    #[test]
    fn whatever_conflicts_with_web_conflicts_with_print() {
        fn check(command: &clap::Command, found: &mut usize) {
            if command.get_arguments().any(|arg| arg.get_id() == "web") {
                *found += 1;
                for arg in command.get_arguments() {
                    let conflicts: Vec<&str> = command
                        .get_arg_conflicts_with(arg)
                        .iter()
                        .map(|other| other.get_id().as_str())
                        .collect();
                    assert_eq!(
                        conflicts.contains(&"web"),
                        conflicts.contains(&"print"),
                        "{} --{}: {conflicts:?}",
                        command.get_name(),
                        arg.get_id()
                    );
                }
            }
            for sub in command.get_subcommands() {
                check(sub, found);
            }
        }
        let mut command = Cli::command();
        command.build();
        let mut found = 0;
        check(&command, &mut found);
        assert_eq!(found, 5, "jira read and search, and three in confluence");
    }

    /// Every command that opens a URL builds it from the configured
    /// instance and sends no request.
    #[tokio::test(flavor = "current_thread")]
    async fn web_commands_send_no_request() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let server = wiremock::MockServer::start().await;
        let _home = guard.set_credentials(&server.uri());
        for args in [
            "jira open PROJ-1 --print",
            "jira board open 3 --print",
            "confluence open 123456 --print",
            "jira read PROJ-1 PROJ-2 --web --print",
            "jira search --jql project=PROJ --web --print",
            "jira search --filter 10000 --web --print",
            "confluence read 123456 --web --print",
            "confluence blog read 123456 --web --print",
            "confluence search --space SPACE --web --print",
        ] {
            parse(args)
                .unwrap()
                .execute()
                .await
                .unwrap_or_else(|e| panic!("{args}: {e:#}"));
        }
        // A bad ID fails each command that checks one.
        for args in [
            "confluence open abc --print",
            "confluence read abc --web --print",
            "confluence blog read abc --web --print",
            "jira search --filter abc --web --print",
        ] {
            let error = parse(args).unwrap().execute().await.unwrap_err();
            assert!(error.to_string().contains("must be a number"), "{args}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
