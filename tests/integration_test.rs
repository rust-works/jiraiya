#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::fs;

use anyhow::Result;
use tempfile::TempDir;

#[test]
fn help_all_golden() -> Result<()> {
    // Capture the help-all output using the help generator directly
    use jiraiya::cli::help::HelpGenerator;

    let generator = HelpGenerator::new();
    let help_output = generator.generate_all_help()?;

    // Use insta for snapshot testing - this creates a .snap file with the expected output
    insta::assert_snapshot!("help_all_output", help_output);

    println!("✅ Golden test for help-all command completed");
    Ok(())
}

// ── CLI binary invocation tests ─────────────────────────────────

/// The `jiraiya` binary as [`common::binary`] runs it, with no settings, no
/// credentials and the request log off.
fn jiraiya_unlogged() -> std::process::Command {
    common::binary(env!("CARGO_BIN_EXE_jiraiya"))
}

/// [`jiraiya_unlogged`] with the request log on and written to `log`, for the
/// tests of the log.
fn jiraiya_logging_to(log: &std::path::Path) -> std::process::Command {
    common::logged_binary(env!("CARGO_BIN_EXE_jiraiya"), log)
}

/// rust-works/jiraiya#1016: `confluence comment stored` needs no credentials,
/// reads a file from standard input, and creates nothing in the store.
#[test]
fn stored_comments_are_read_offline_from_standard_input() -> Result<()> {
    use std::io::Write as _;
    use std::process::Stdio;

    let dir = TempDir::new()?;
    let store = dir.path().join("store");
    let mut child = jiraiya_unlogged()
        .args(["confluence", "comment", "stored", "-", "--compact"])
        .env("JIRAIYA_STORE_DIR", &store)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("no stdin"))?
        .write_all(
            b"---\ntype: confluence\ninstance: https://a.atlassian.net\npage_id: '9'\n\
              title: T\nspace_key: S\n---\n\nText\n",
        )?;
    let output = child.wait_with_output()?;
    assert!(output.status.success());
    let printed: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(printed["format"], 1);
    assert_eq!(printed["instance"], "https://a.atlassian.net");
    assert_eq!(printed["synced"], false);
    assert!(!store.exists());
    Ok(())
}

/// rust-works/jiraiya#1001: `auth status` lists the profiles, and none of
/// their values, when there are no credentials to verify and when the selected
/// profile's are incomplete.
// Not in a Windows release build, which does not read the planted `HOME`.
#[cfg(any(unix, debug_assertions))]
#[test]
fn auth_status_lists_the_profiles_when_it_cannot_sign_in() {
    let home = TempDir::new().unwrap();
    let dir = home.path().join(".jiraiya");
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("settings.json"),
        r#"{"profiles": {
            "work": {"env": {"ATLASSIAN_EMAIL": "never@example.com",
                             "ATLASSIAN_API_TOKEN": "never-print"}},
            "oss": {"env": {"ATLASSIAN_PAT_COMMAND": "never-print"}}
        }}"#,
    )
    .unwrap();

    for (args, listed) in [
        (&["auth", "status"][..], "  oss\n  work\n"),
        (
            &["--profile", "work", "auth", "status"][..],
            "  oss\n  work (selected)\n",
        ),
    ] {
        let output = jiraiya_unlogged()
            .env("HOME", home.path())
            .args(args)
            .output()
            .expect("failed to run binary");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{stdout}{stderr}");
        assert!(stdout.starts_with("Profiles in settings.json"), "{stdout}");
        assert!(stdout.ends_with(listed), "{stdout}");
        assert!(
            !format!("{stdout}{stderr}").contains("never"),
            "{stdout}{stderr}"
        );
    }
}

/// A temporary `HOME` whose `settings.json` holds `contents`.
#[cfg(any(unix, debug_assertions))]
fn home_with_settings(contents: &str) -> TempDir {
    let home = TempDir::new().unwrap();
    let dir = home.path().join(".jiraiya");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("settings.json"), contents).unwrap();
    home
}

/// A site that answers the current-user request with `response`, and settings
/// with the profile `work` for it beside an empty one, `oss`.
#[cfg(any(unix, debug_assertions))]
async fn signed_in_site(response: wiremock::ResponseTemplate) -> (wiremock::MockServer, TempDir) {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/myself"))
        .respond_with(response)
        .mount(&server)
        .await;
    let settings = serde_json::json!({"profiles": {
        "oss": {},
        "work": {"env": {
            "ATLASSIAN_INSTANCE_URL": server.uri(),
            "ATLASSIAN_EMAIL": "never@example.com",
            "ATLASSIAN_API_TOKEN": "never-print"
        }}
    }});
    let home = home_with_settings(&settings.to_string());
    (server, home)
}

/// rust-works/jiraiya#1001: the list follows both a successful sign-in and a
/// refused one, and `JIRAIYA_PROFILE` marks the profile as `--profile` does.
#[cfg(any(unix, debug_assertions))]
#[tokio::test(flavor = "multi_thread")]
async fn auth_status_lists_the_profiles_after_signing_in_or_being_refused() {
    let user = serde_json::json!({"accountId": "abc123", "displayName": "Alice"});
    for (response, code) in [
        (wiremock::ResponseTemplate::new(200).set_body_json(user), 0),
        (wiremock::ResponseTemplate::new(401), 1),
    ] {
        let (_server, home) = signed_in_site(response).await;
        let output = jiraiya_unlogged()
            .env("HOME", home.path())
            .env("JIRAIYA_PROFILE", "work")
            .args(["auth", "status"])
            .output()
            .expect("failed to run binary");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(code), "{stdout}{stderr}");
        assert!(
            stdout.ends_with(
                "\n\nProfiles in settings.json (select one with --profile <NAME> or \
                 JIRAIYA_PROFILE):\n  oss\n  work (selected)\n"
            ),
            "{stdout}"
        );
        assert_eq!(stderr.contains("401"), code == 1, "{stderr}");
        assert!(
            !format!("{stdout}{stderr}").contains("never"),
            "{stdout}{stderr}"
        );
    }
}

/// A reader that leaves before the list is written does not hide why the
/// sign-in failed.
#[cfg(any(unix, debug_assertions))]
#[tokio::test(flavor = "multi_thread")]
async fn auth_status_reports_a_refusal_when_its_output_has_closed() {
    use std::io::BufRead as _;

    // Late enough for the reader to close first.
    let refusal = wiremock::ResponseTemplate::new(401).set_delay(std::time::Duration::from_secs(3));
    let (_server, home) = signed_in_site(refusal).await;
    let (reader, writer) = std::io::pipe().unwrap();
    let child = jiraiya_unlogged()
        .env("HOME", home.path())
        .args(["--profile", "work", "auth", "status"])
        .stdout(writer)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = std::io::BufReader::new(reader);
    let mut line = String::new();
    while !line.starts_with("Checking") {
        line.clear();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
    }
    drop(reader);

    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("401"), "{stderr}");
}

/// A `settings.json` that does not load is warned about, and lists nothing.
#[cfg(any(unix, debug_assertions))]
#[test]
fn auth_status_lists_nothing_from_settings_that_do_not_load() {
    let home = home_with_settings("{bad");
    let output = jiraiya_unlogged()
        .env("HOME", home.path())
        .args(["auth", "status"])
        .output()
        .expect("failed to run binary");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stdout}{stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains("Failed to parse settings file"), "{stderr}");
}

/// The positive control for every test that runs the binary with no settings
/// (rust-works/jiraiya#604): the settings it reads are those under `HOME`, on
/// Windows too, so pointing `HOME` elsewhere does keep it from the
/// developer's.
// Not in a Windows release build, which does not read the planted `HOME`.
#[cfg(any(unix, debug_assertions))]
#[test]
fn binary_reads_the_settings_under_its_home() {
    let home = TempDir::new().unwrap();
    let run = || {
        jiraiya_unlogged()
            .env("HOME", home.path())
            .args(["jira", "open", "PROJ-1", "--print"])
            .output()
            .expect("failed to run binary")
    };

    let output = run();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("credentials not configured"), "{stderr}");

    fs::create_dir(home.path().join(".jiraiya")).unwrap();
    fs::write(
        home.path().join(".jiraiya/settings.json"),
        r#"{"env":{
            "ATLASSIAN_INSTANCE_URL":"https://planted.atlassian.net",
            "ATLASSIAN_EMAIL":"user@example.com",
            "ATLASSIAN_API_TOKEN":"made-up"
        }}"#,
    )
    .unwrap();
    let output = run();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "https://planted.atlassian.net/browse/PROJ-1\n"
    );
}

#[test]
fn binary_help_flag_succeeds() {
    let output = jiraiya_unlogged()
        .arg("--help")
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("CLI and MCP server for Jira and Confluence"));
}

#[test]
fn binary_prints_conversion_warnings_as_warning_lines() {
    // Issue #162: what a conversion drops is a plain `warning:` line on
    // stderr, not a log record, and stdout holds only the document.
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.md");
    std::fs::write(&input, "![a](https://example.com/a.png \"img title\")\n").unwrap();
    let output = jiraiya_unlogged()
        .args(["convert", "to-adf", "--compact"])
        .arg(&input)
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr,
        "warning: An image has no title in ADF, so \"img title\" is dropped from the image \
         https://example.com/a.png\n"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.starts_with("{\"version\":1"), "{stdout}");
}

#[test]
fn binary_warns_of_an_attribute_a_span_ignores() {
    // Issue #395: the underline a `:span` does not read is a `warning:` line,
    // and the colour it does read is kept.
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.md");
    std::fs::write(&input, ":span[x]{color=#ff0000 underline}\n").unwrap();
    let output = jiraiya_unlogged()
        .args(["convert", "to-adf", "--compact"])
        .arg(&input)
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr,
        "warning: Ignored `underline` on the span `:span[x]{color=#ff0000 underline}`, which \
         reads only `color`, `bg`, `sub` and `sup`; for `underline`, put the `:span` inside a \
         bracketed span, as in `[:span[x]{color=#ff0000}]{underline}`\n"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("\"textColor\""), "{stdout}");
}

#[test]
fn binary_warns_of_an_attribute_a_directive_ignores() {
    // Issue #402: the attribute a panel does not read is a `warning:` line,
    // and the type it does read is kept.
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.md");
    std::fs::write(&input, ":::panel{type=note foo=1}\nx\n:::\n").unwrap();
    let output = jiraiya_unlogged()
        .args(["convert", "to-adf", "--compact"])
        .arg(&input)
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr,
        "warning: Ignored `foo=1` on the panel `:::panel{type=note foo=1}`, which reads only \
         `type`, `icon`, `iconId`, `iconText` and `color`\n"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("\"panelType\":\"note\""), "{stdout}");
}

#[test]
fn binary_warns_of_attributes_a_block_image_and_attribute_line_ignore() {
    // Issue #411: the attribute an image does not read, and the value a
    // paragraph's attribute line cannot read, are `warning:` lines, and what
    // each does read is kept.
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.md");
    std::fs::write(
        &input,
        "![a](https://example.com/a.png){foo=1 imageHeight=5}\n\npara\n{align=center indent=x}\n",
    )
    .unwrap();
    let output = jiraiya_unlogged()
        .args(["convert", "to-adf", "--compact"])
        .arg(&input)
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr,
        "warning: Ignored `foo=1` on the external image \
         `![a](https://example.com/a.png){foo=1 imageHeight=5}`, which reads only `type`, \
         `imageWidth`, `imageHeight`, `width`, `localId`, `layout`, `widthType`, `mode`, `link`, \
         `mediaLink`, `annotation-id`, `annotation-type`, `border-color` and `border-size`\n\
         warning: Ignored `indent=x` on the paragraph's attribute line `{align=center indent=x}`, \
         which reads `indent` only as a whole number\n"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("\"height\":5"), "{stdout}");
    assert!(stdout.contains("\"align\":\"center\""), "{stdout}");
}

/// The warning for `**Note: **text`.
const LITERAL_NOTE_WARNING: &str =
    "warning: Left `**` as text in `**Note: **text`, where it pairs with nothing, which a space \
     or punctuation just inside it can cause, so move those outside; read the page again if an \
     earlier version saved this file, or, if the `**` is meant as text, write `\\*\\*` or use \
     a code span\n";

#[test]
fn binary_warns_of_delimiters_left_as_text() {
    // Issue #564: asterisks which look meant as formatting, and are left as text,
    // are a `warning:` line; ordinary ones are not.
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.md");
    std::fs::write(&input, "**Note: **text\n\na * b * c and `**x **`\n").unwrap();
    let output = jiraiya_unlogged()
        .args(["convert", "to-adf", "--compact"])
        .arg(&input)
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stderr, LITERAL_NOTE_WARNING);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("**Note: **text"), "{stdout}");
}

#[test]
fn binary_dry_run_warns_of_delimiters_left_as_text() {
    // Issue #564: a dry run of a write says so too, here without credentials.
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("page.md");
    std::fs::write(
        &input,
        "---\ntype: confluence\ninstance: https://example.atlassian.net\npage_id: \"123456\"\n\
         title: T\nspace_key: SPACE\n---\n\n**Note: **text\n",
    )
    .unwrap();
    let output = jiraiya_unlogged()
        .args(["confluence", "write", "123456", "--dry-run"])
        .arg(&input)
        .output()
        .expect("failed to run binary");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.starts_with(LITERAL_NOTE_WARNING), "{stderr}");
}

#[test]
fn binary_version_flag_succeeds() {
    let output = jiraiya_unlogged()
        .arg("--version")
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("jiraiya"));
}

#[test]
fn binary_unknown_command_fails() {
    let output = jiraiya_unlogged()
        .arg("nonexistent")
        .output()
        .expect("failed to run binary");
    assert!(!output.status.success());
}

#[test]
fn binary_resources_show_jfm_succeeds() {
    let output = jiraiya_unlogged()
        .args(["resources", "show", "specs/jfm"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    // Byte-equality with the embedded const: catches any header drift or
    // accidental trailing newline added by `println!` vs `print!`.
    assert_eq!(stdout.as_ref(), jiraiya::resources::SPEC_JFM);
}

#[test]
fn binary_resources_show_accepts_jiraiya_uri_form() {
    let output = jiraiya_unlogged()
        .args(["resources", "show", "jiraiya://specs/jfm"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.as_ref(), jiraiya::resources::SPEC_JFM);
}

#[test]
fn binary_resources_list_includes_specs_jfm() {
    let output = jiraiya_unlogged()
        .args(["resources", "list"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.lines().any(|l| l == "specs/jfm"));
    assert!(stdout.lines().any(|l| l == "specs/ai-workflow"));
}

#[test]
fn binary_resources_show_unknown_id_fails() {
    let output = jiraiya_unlogged()
        .args(["resources", "show", "specs/does-not-exist"])
        .output()
        .expect("failed to run binary");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unknown resource"), "stderr: {stderr}");
    assert!(stderr.contains("specs/jfm"), "stderr: {stderr}");
}

#[test]
fn binary_help_all_succeeds() {
    let output = jiraiya_unlogged()
        .arg("help-all")
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("jiraiya jira"));
    assert!(stdout.contains("jiraiya confluence"));
}

#[test]
fn binary_completions_bash_succeeds() {
    let output = jiraiya_unlogged()
        .args(["completions", "bash"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("complete -F _jiraiya"),
        "missing bash completion marker; stdout: {stdout}"
    );
}

#[test]
fn binary_completions_zsh_succeeds() {
    let output = jiraiya_unlogged()
        .args(["completions", "zsh"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("#compdef jiraiya"),
        "missing zsh compdef marker; stdout: {stdout}"
    );
}

#[test]
fn binary_completions_fish_succeeds() {
    let output = jiraiya_unlogged()
        .args(["completions", "fish"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("complete -c jiraiya"),
        "missing fish completion marker; stdout: {stdout}"
    );
}

#[test]
fn binary_completions_powershell_succeeds() {
    let output = jiraiya_unlogged()
        .args(["completions", "powershell"])
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Register-ArgumentCompleter"),
        "missing PowerShell completion marker; stdout: {stdout}"
    );
}

/// A command whose reader has gone, as in `jiraiya ... | head -1`, stops
/// without a panic and exits as a process ended by `SIGPIPE` is reported.
#[test]
fn binary_stops_quietly_when_its_output_is_closed() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");
    // One command that writes with `print!`, and one that returns write errors.
    for args in [
        ["resources", "show", "specs/jfm"].as_slice(),
        &["help-all"],
        &["completions", "bash"],
    ] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let output = jiraiya_logging_to(&log)
            .args(args)
            .stdout(writer)
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
            .wait_with_output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(141), "{args:?}: {stderr}");
        assert_eq!(stderr, "", "{args:?}");

        let contents = fs::read_to_string(&log).unwrap();
        let last: serde_json::Value =
            serde_json::from_str(contents.lines().last().unwrap()).unwrap();
        assert_eq!(last["exit_code"], 141, "{args:?}");
    }
}

/// `jira create` names on standard error each document value a `--set-field`
/// replaces, whether it creates, previews, or previews without the site
/// (rust-works/jiraiya#507).
#[tokio::test(flavor = "multi_thread")]
async fn binary_create_warns_of_a_document_value_a_set_field_replaces() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/createmeta/PROJ/issuetypes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "startAt": 0, "maxResults": 100, "total": 1,
            "issueTypes": [{"id": "10001", "name": "Task", "subtask": false}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/createmeta/PROJ/issuetypes/10001"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "startAt": 0, "maxResults": 100, "total": 2,
            "fields": [
                {"fieldId": "labels", "name": "Labels",
                 "schema": {"type": "array", "items": "string", "system": "labels"}},
                {"fieldId": "customfield_10016", "name": "Story point estimate",
                 "schema": {"type": "number"}}
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/issue"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "id": "100", "key": "PROJ-100", "self": "https://example.com/rest/api/3/issue/100"
        })))
        .mount(&server)
        .await;

    let dir = TempDir::new().unwrap();
    let document = dir.path().join("issue.md");
    fs::write(
        &document,
        "---\ntype: jira\nproject: PROJ\nsummary: S\nlabels: [theirs]\ncustom_fields:\n  \
         Story point estimate: 2\n---\n\nBody\n",
    )
    .unwrap();
    let create = |site: Option<&str>, dry_run: bool| {
        let mut command = jiraiya_unlogged();
        command
            .args(["jira", "create"])
            .arg(&document)
            .args(["--set-field", "Story point estimate=5"])
            .args(["--set-field", "labels=mine"]);
        if let Some(site) = site {
            command
                .env("ATLASSIAN_EMAIL", "user@example.com")
                .env("ATLASSIAN_API_TOKEN", "token")
                .env("ATLASSIAN_INSTANCE_URL", site);
        }
        if dry_run {
            command.arg("--dry-run");
        }
        let output = command.output().expect("failed to run binary");
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{stderr}");
        (stdout, stderr)
    };
    let warnings = |first: &str, second: &str| {
        [first, second]
            .map(|name| {
                format!(
                    "warning: the document's `{name}` was not applied: an explicitly supplied \
                     value overrides it\n"
                )
            })
            .concat()
    };

    for dry_run in [true, false] {
        let (stdout, stderr) = create(Some(&server.uri()), dry_run);
        assert_eq!(
            stderr,
            warnings("labels", "Story point estimate"),
            "dry_run={dry_run}"
        );
        if dry_run {
            assert!(stdout.contains("\"customfield_10016\": 5"), "{stdout}");
            // The header does not show labels that are not sent.
            assert!(!stdout.contains("Labels:"), "{stdout}");
            assert!(!stdout.contains("theirs"), "{stdout}");
        } else {
            assert_eq!(stdout, "PROJ-100\n");
        }
    }
    let posts: Vec<serde_json::Value> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.method.as_str() == "POST")
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect();
    assert_eq!(posts.len(), 1, "the dry run creates nothing");
    assert_eq!(posts[0]["fields"]["customfield_10016"], 5);
    assert_eq!(posts[0]["fields"]["labels"], serde_json::json!(["mine"]));

    // Without credentials, names the same in both places are still reported,
    // and the preview shows the values that would win.
    let (stdout, stderr) = create(None, true);
    let (unread, replaced) = stderr.split_once('\n').unwrap();
    assert!(
        unread.starts_with("warning: the site was not read ("),
        "{stderr}"
    );
    assert_eq!(replaced, warnings("labels", "Story point estimate"));
    assert!(stdout.contains("Story point estimate: '5'"), "{stdout}");
    assert!(stdout.contains("labels: mine"), "{stdout}");
    assert!(!stdout.contains("Labels:"), "{stdout}");
    assert!(!stdout.contains("theirs"), "{stdout}");
}

/// A write skipped as unchanged says nothing of unlinking the media Confluence
/// cannot find, which it leaves as it is; one sent with `--allow-unchanged`
/// warns of it (rust-works/jiraiya#808).
#[tokio::test(flavor = "multi_thread")]
async fn binary_warns_of_unlinked_media_only_when_it_writes() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let body = serde_json::json!({"version": 1, "type": "doc", "content": [
        {"type": "paragraph", "content": [
            {"type": "mediaInline", "attrs": {"id": "UNKNOWN_MEDIA_ID", "collection": ""}}]}]});
    let dir = TempDir::new().unwrap();
    let document = dir.path().join("body.json");
    fs::write(&document, body.to_string()).unwrap();
    let warning = "warning: an inline file whose attachment Confluence cannot find is stored as \
                   `UNKNOWN_ATTACHMENT`, unlinking it for good\n";

    for (command, endpoint, noun) in [
        (&["confluence", "write"][..], "pages", "page"),
        (
            &["confluence", "blog", "write"][..],
            "blogposts",
            "blog post",
        ),
    ] {
        let server = MockServer::start().await;
        let content = format!("/wiki/api/v2/{endpoint}/12345");
        Mock::given(method("GET"))
            .and(path(content.as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345", "title": "Plan", "status": "current", "spaceId": "98765",
                "version": {"number": 3},
                "body": {"atlas_doc_format": {"value": body.to_string()}}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(content.as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        let write = |flags: &[&str]| {
            let output = jiraiya_unlogged()
                .args(command)
                .arg("12345")
                .arg(&document)
                .args(["--format", "adf", "--unlink-media", "--force"])
                .args(flags)
                .env("ATLASSIAN_EMAIL", "user@example.com")
                .env("ATLASSIAN_API_TOKEN", "token")
                .env("ATLASSIAN_INSTANCE_URL", server.uri())
                .output()
                .expect("failed to run binary");
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            assert!(output.status.success(), "{stderr}");
            (stdout, stderr)
        };

        for flags in [&[][..], &["--dry-run"]] {
            let (stdout, stderr) = write(flags);
            assert_eq!(stderr, "", "{command:?} {flags:?}");
            let verdict = if flags.is_empty() { "" } else { "no changes\n" };
            assert!(
                stdout.starts_with(&format!("{verdict}No changes detected: {noun} 12345 ")),
                "{stdout}"
            );
        }
        for flags in [
            &["--allow-unchanged", "--dry-run"][..],
            &["--allow-unchanged"],
        ] {
            let (_, stderr) = write(flags);
            assert_eq!(stderr, warning, "{command:?} {flags:?}");
        }
        let puts = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.method.as_str() == "PUT")
            .count();
        assert_eq!(puts, 1, "only the write that was not a dry run");
    }
}

/// `--no-notify` on `jira write`, `jira edit` and `jira comment edit` puts
/// `notifyUsers=false` on the edit and nothing else, and the prompt and dry
/// run of a write say what it asks (rust-works/jiraiya#761).
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn binary_asks_for_no_notification_only_with_no_notify() {
    use std::io::Write as _;
    use std::process::Stdio;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const ACCOUNT: &str = "123456:00000000-0000-0000-0000-000000000001";
    const LINE: &str = "Notification: Jira will be asked not to email watchers (--no-notify)";

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "key": "PROJ-1",
            "fields": {"summary": "Old summary", "description": null}
        })))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/rest/api/3/issue/PROJ-1"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/rest/api/3/issue/PROJ-1/comment/100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "100",
            "author": {"displayName": "Me"},
            "created": "2026-04-01T10:00:00.000+0000"
        })))
        .mount(&server)
        .await;

    let dir = TempDir::new().unwrap();
    let body = dir.path().join("comment.md");
    fs::write(&body, "hello\n").unwrap();
    let document = dir.path().join("issue.md");
    fs::write(
        &document,
        "---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: Newer\n---\n\nBody\n",
    )
    .unwrap();
    let unchanged = dir.path().join("unchanged.md");
    fs::write(
        &unchanged,
        "---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: Old summary\n---\n",
    )
    .unwrap();
    let empty = dir.path().join("empty.json");
    fs::write(&empty, r#"{"version":1,"type":"doc","content":[]}"#).unwrap();
    let unchanged = ["jira", "write", "PROJ-1", unchanged.to_str().unwrap()];
    let empty = [
        "jira",
        "write",
        "PROJ-1",
        empty.to_str().unwrap(),
        "--format",
        "adf",
    ];
    let run = |args: &[&str], stdin: &str| {
        let mut child = jiraiya_unlogged()
            .args(args)
            .env("JIRAIYA_EDITOR", "sed -i.bak s/Old/New/")
            // Where the editor's file, and `sed`'s copy of it, are made.
            .env("TMPDIR", dir.path())
            .env("ATLASSIAN_EMAIL", "user@example.com")
            .env("ATLASSIAN_API_TOKEN", "token")
            .env("ATLASSIAN_INSTANCE_URL", server.uri())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("failed to run binary");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{args:?}: {stderr}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let puts = || async {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "PUT")
            .map(|r| r.url.query().map(String::from))
            .collect::<Vec<_>>()
    };

    let write = ["jira", "write", "PROJ-1", "--assignee", ACCOUNT];
    let comment = [
        "jira",
        "comment",
        "edit",
        "PROJ-1",
        "100",
        body.to_str().unwrap(),
    ];
    let edit = ["jira", "edit", "PROJ-1"];

    for flags in [&[][..], &["--no-notify"]] {
        let asked = !flags.is_empty();
        let with = |args: &[&'static str]| [args, flags].concat();

        // Neither a dry run nor a declined write sends anything.
        let before = puts().await.len();
        let shown = run(&[&write[..], flags, &["--dry-run"]].concat(), "");
        assert_eq!(shown.contains(LINE), asked, "{shown}");
        let shown = run(&[&write[..], flags].concat(), "n\n");
        assert_eq!(shown.contains(LINE), asked, "{shown}");
        // The same of a document, which is written another way, and of its
        // dry run with no credentials to read the issue with.
        let document = ["jira", "write", "PROJ-1", document.to_str().unwrap()];
        for (more, stdin) in [(&["--dry-run"][..], ""), (&[], "n\n")] {
            let shown = run(&[&document[..], flags, more].concat(), stdin);
            assert_eq!(shown.contains(LINE), asked, "{shown}");
        }
        let offline = jiraiya_unlogged()
            .args([&document[..], flags, &["--dry-run"]].concat())
            .output()
            .expect("failed to run binary");
        let shown = String::from_utf8_lossy(&offline.stdout);
        assert!(offline.status.success(), "{offline:?}");
        assert_eq!(shown.contains(LINE), asked, "{shown}");
        assert_eq!(puts().await.len(), before);

        // Nor does a dry run that would send nothing say anything of it: the
        // issue's description is as empty as the document's.
        let shown = run(&[&unchanged[..], flags, &["--dry-run"]].concat(), "");
        assert!(!shown.contains(LINE), "{shown}");
        let shown = run(&[&empty[..], flags, &["--dry-run"]].concat(), "");
        assert!(!shown.contains(LINE), "{shown}");

        run(&[&write[..], flags, &["--force"]].concat(), "");
        run(&[&comment[..], flags].concat(), "");
        run(&with(&edit), "e\na\n");

        let query = asked.then(|| "notifyUsers=false".to_string());
        assert_eq!(puts().await[before..], vec![query; 3], "{flags:?}");
    }

    // No request but an edit carried it.
    for request in server.received_requests().await.unwrap() {
        let carried = request.url.as_str().contains("notifyUsers");
        assert!(
            !carried || request.method.as_str() == "PUT",
            "{}",
            request.url
        );
    }
}

/// A write skipped as unchanged omits write-only warnings such as overwriting a
/// newer version (`--ignore-version`) or applying a mismatched document
/// (`--allow-mismatch`), while `--allow-unchanged` sends the update and warns
/// as before (rust-works/jiraiya#815).
#[tokio::test(flavor = "multi_thread")]
async fn binary_omits_write_only_warnings_when_skipped_as_unchanged() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let body = serde_json::json!({"version": 1, "type": "doc", "content": [
        {"type": "paragraph", "content": [{"type": "text", "text": "Same body"}]}]});
    let dir = TempDir::new().unwrap();

    for (command, endpoint, noun, content_type_line) in [
        (&["confluence", "write"][..], "pages", "page", ""),
        (
            &["confluence", "blog", "write"][..],
            "blogposts",
            "blog post",
            "content_type: blogpost\n",
        ),
    ] {
        let server = MockServer::start().await;
        let content = format!("/wiki/api/v2/{endpoint}/12345");
        Mock::given(method("GET"))
            .and(path(content.as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345", "title": "Plan", "status": "current", "spaceId": "98765",
                "version": {"number": 3},
                "body": {"atlas_doc_format": {"value": body.to_string()}}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(content.as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;

        let stale_doc = dir.path().join(format!("stale-{endpoint}.md"));
        fs::write(
            &stale_doc,
            format!(
                "---\ntype: confluence\n{content_type_line}page_id: '12345'\ntitle: Plan\n\
                 space_key: ENG\nstatus: current\nversion: 1\n---\n\nSame body\n"
            ),
        )
        .unwrap();
        let mismatch_doc = dir.path().join(format!("mismatch-{endpoint}.md"));
        fs::write(
            &mismatch_doc,
            format!(
                "---\ntype: confluence\n{content_type_line}page_id: '999'\ntitle: Plan\n\
                 space_key: ENG\n---\n\nSame body\n"
            ),
        )
        .unwrap();

        let cases = [
            (
                &stale_doc,
                "--ignore-version",
                format!("overwriting version 3 of {noun} 12345 with a document based on version 1"),
            ),
            (
                &mismatch_doc,
                "--allow-mismatch",
                format!("writing a document that does not describe {noun} 12345"),
            ),
        ];

        for (doc, flag, expected_warning) in &cases {
            let run = |extra: &[&str]| {
                let output = jiraiya_unlogged()
                    .args(command)
                    .arg("12345")
                    .arg(doc)
                    .args([flag, "--force"])
                    .args(extra)
                    .env("ATLASSIAN_EMAIL", "user@example.com")
                    .env("ATLASSIAN_API_TOKEN", "token")
                    .env("ATLASSIAN_INSTANCE_URL", server.uri())
                    .output()
                    .expect("failed to run binary");
                let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                assert!(output.status.success(), "{stderr}");
                (stdout, stderr)
            };

            for extra in [&[][..], &["--dry-run"]] {
                let (stdout, stderr) = run(extra);
                assert_eq!(stderr, "", "{command:?} {flag} {extra:?}");
                let verdict = if extra.is_empty() { "" } else { "no changes\n" };
                assert!(
                    stdout.starts_with(&format!("{verdict}No changes detected: {noun} 12345 ")),
                    "{stdout}"
                );
            }
            for extra in [
                &["--allow-unchanged", "--dry-run"][..],
                &["--allow-unchanged"],
            ] {
                let (_, stderr) = run(extra);
                assert!(
                    stderr.contains(expected_warning),
                    "{command:?} {flag} {extra:?}: {stderr}"
                );
            }
        }
    }
}

/// Every request of a command is logged, not just the command.
#[tokio::test(flavor = "multi_thread")]
async fn issue_reads_and_writes_are_logged() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "key": "PROJ-1", "fields": {"summary": "Old"}
        })))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/rest/api/3/issue/PROJ-1"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");
    let document = dir.path().join("issue.md");
    fs::write(
        &document,
        "---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: New\n---\n\nBody\n",
    )
    .unwrap();
    for args in [
        vec!["jira", "read", "PROJ-1"],
        vec![
            "jira",
            "write",
            "PROJ-1",
            document.to_str().unwrap(),
            "--force",
        ],
    ] {
        let output = jiraiya_logging_to(&log)
            .args(&args)
            .env("ATLASSIAN_EMAIL", "user@test.com")
            .env("ATLASSIAN_API_TOKEN", "token")
            .env("ATLASSIAN_INSTANCE_URL", server.uri())
            .output()
            .expect("failed to run binary");
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let requests: Vec<(String, u64)> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|record| record["kind"] == "http")
        .map(|record| {
            assert!(
                record["url"].as_str().unwrap().contains("/issue/PROJ-1"),
                "{record}"
            );
            (
                record["method"].as_str().unwrap().to_string(),
                record["status_code"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        requests,
        [
            ("GET".to_string(), 200),
            ("GET".to_string(), 200),
            ("PUT".to_string(), 204)
        ]
    );
}

/// `JIRAIYA_LOG_HEADERS` and `JIRAIYA_LOG_BODIES` add each request's headers
/// and bodies to its record, with the credentials redacted; every record names
/// who sent it, never with the token (rust-works/jiraiya#150).
#[tokio::test(flavor = "multi_thread")]
async fn headers_and_bodies_are_logged_when_asked_and_never_the_token() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "key": "PROJ-1", "fields": {"summary": "Old"}
        })))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/rest/api/3/issue/PROJ-1"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    let dir = TempDir::new().unwrap();
    let document = dir.path().join("issue.md");
    fs::write(
        &document,
        "---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: New\n---\n\nBody\n",
    )
    .unwrap();
    let records = |asked: bool| -> Vec<serde_json::Value> {
        let log = dir.path().join(format!("log-{asked}.jsonl"));
        let mut command = jiraiya_logging_to(&log);
        command
            .args(["jira", "write", "PROJ-1"])
            .arg(&document)
            .arg("--force")
            .env("ATLASSIAN_EMAIL", "user@test.com")
            .env("ATLASSIAN_API_TOKEN", "token-secret")
            .env("ATLASSIAN_INSTANCE_URL", server.uri());
        if asked {
            command
                .env("JIRAIYA_LOG_HEADERS", "1")
                .env("JIRAIYA_LOG_BODIES", "1");
        }
        let output = command.output().expect("failed to run binary");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let contents = fs::read_to_string(&log).unwrap();
        // Neither the token nor the Basic credentials made of it.
        assert!(!contents.contains("token-secret"), "{contents}");
        assert!(
            !contents.contains("dXNlckB0ZXN0LmNvbTp0b2tlbi1zZWNyZXQ"),
            "{contents}"
        );
        contents
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|record| record["kind"] == "http")
            .collect()
    };

    let plain = records(false);
    assert_eq!(plain.len(), 2, "{plain:?}");
    for record in &plain {
        assert_eq!(record["auth_principal"], "user@test.com", "{record}");
        for field in [
            "request_headers",
            "response_headers",
            "request_body",
            "response_body",
        ] {
            assert!(record.get(field).is_none(), "{field}: {record}");
        }
    }

    let full = records(true);
    assert_eq!(full.len(), 2, "{full:?}");
    let read = &full[0];
    assert_eq!(read["method"], "GET");
    assert_eq!(read["auth_principal"], "user@test.com");
    assert_eq!(read["request_headers"]["authorization"], "REDACTED");
    assert_eq!(read["response_headers"]["content-type"], "application/json");
    assert!(read.get("request_body").is_none(), "{read}");
    let answer: serde_json::Value =
        serde_json::from_str(read["response_body"].as_str().unwrap()).unwrap();
    assert_eq!(answer["key"], "PROJ-1");

    let write = &full[1];
    assert_eq!(write["method"], "PUT");
    assert_eq!(write["status_code"], 204);
    assert_eq!(write["request_headers"]["authorization"], "REDACTED");
    assert_eq!(write["request_headers"]["content-type"], "application/json");
    let sent: serde_json::Value =
        serde_json::from_str(write["request_body"].as_str().unwrap()).unwrap();
    assert_eq!(sent["fields"]["summary"], "New");
    assert_eq!(write["response_body"], "");
}

/// A dry run shows the task ids a raw-ADF write fills in, as the write sends
/// them (rust-works/jiraiya#312), without credentials or a request.
#[test]
fn binary_adf_dry_run_shows_the_task_ids_a_write_fills_in() {
    let dir = TempDir::new().unwrap();
    let input = dir.path().join("issue.json");
    fs::write(
        &input,
        r#"{"version":1,"type":"doc","content":[{"type":"taskList","content":[{"type":"taskItem","attrs":{"state":"TODO","localId":null},"content":[{"type":"text","text":"t"}]}]}]}"#,
    )
    .unwrap();
    let output = jiraiya_unlogged()
        .args(["jira", "write", "PROJ-1", "--format", "adf", "--dry-run"])
        .arg(&input)
        .output()
        .expect("failed to run binary");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    let json = stdout
        .split("ADF output:\n")
        .nth(1)
        .and_then(|rest| rest.split("\n\nValidation: OK").next())
        .unwrap_or_else(|| panic!("no ADF output in: {stdout}"));
    let adf: serde_json::Value = serde_json::from_str(json).unwrap();
    assert_eq!(
        adf["content"][0],
        serde_json::json!({"type": "taskList", "attrs": {"localId": ""}, "content": [
            {"type": "taskItem", "attrs": {"state": "TODO", "localId": ""},
             "content": [{"type": "text", "text": "t"}]},
        ]})
    );
}

/// An unusable instance URL is refused, naming the fix, before any request is
/// sent: no scheme, a browser address on a Cloud site, and `http://` (#154).
#[test]
fn binary_refuses_an_invalid_instance_url_before_any_request() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");
    for (instance, opt_in, expected) in [
        (
            "example.atlassian.net",
            None,
            "use `https://example.atlassian.net`",
        ),
        (
            "https://example.atlassian.net/jira/software/projects/PROJ",
            None,
            "has a path (`/jira/software/projects/PROJ`)",
        ),
        ("http://jira.invalid", None, "JIRAIYA_ALLOW_INSECURE_HTTP=1"),
        ("http://example.atlassian.net", Some("1"), "unencrypted"),
    ] {
        let mut command = jiraiya_logging_to(&log);
        command
            .args(["jira", "--instance", instance, "read", "PROJ-1"])
            .env("ATLASSIAN_EMAIL", "user@test.com")
            .env("ATLASSIAN_API_TOKEN", "token");
        if let Some(value) = opt_in {
            command.env("JIRAIYA_ALLOW_INSECURE_HTTP", value);
        }
        let output = command.output().expect("failed to run binary");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{instance}");
        assert!(stderr.contains(expected), "{instance}: {stderr}");
    }
    let http_records = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .filter(|line| line.contains(r#""kind":"http""#))
        .count();
    assert_eq!(http_records, 0, "no request may be sent");
}

/// `jiraiya` signed in to `instance` with a made-up credential, for the
/// commands that open a browser (rust-works/jiraiya#446). `PATH` is `dir`,
/// which holds no program, and `SSH_CONNECTION` is set with no `DISPLAY`, so
/// there is no display on any system: nothing can open a browser.
fn jiraiya_headless(
    dir: &std::path::Path,
    instance: &str,
    credential: &str,
) -> std::process::Command {
    let mut command = jiraiya_logging_to(&dir.join("log.jsonl"));
    command
        .env("PATH", dir)
        .env("SSH_CONNECTION", "192.0.2.1 50000 192.0.2.2 22")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env("ATLASSIAN_INSTANCE_URL", instance);
    if credential == "ATLASSIAN_API_TOKEN" {
        command.env("ATLASSIAN_EMAIL", "user@example.com");
    }
    command.env(credential, "token");
    command
}

/// Each command that opens a browser prints the URL it would open, with
/// `--print`, `--no-browser`, or no display to open it on, and sends no
/// request.
#[test]
fn binary_prints_the_url_of_each_browser_command() {
    const CLOUD: (&str, &str) = ("https://example.atlassian.net", "ATLASSIAN_API_TOKEN");
    const SERVER: (&str, &str) = ("https://wiki.example.com/confluence", "ATLASSIAN_PAT");
    let dir = TempDir::new().unwrap();
    for ((instance, credential), args, path) in [
        (CLOUD, "jira open PROJ-1 --print", "/browse/PROJ-1"),
        (CLOUD, "jira open PROJ-1", "/browse/PROJ-1"),
        (
            CLOUD,
            "jira open https://example.atlassian.net/browse/PROJ-2 --no-browser",
            "/browse/PROJ-2",
        ),
        (
            CLOUD,
            "jira board open 3 --print",
            "/secure/RapidBoard.jspa?rapidView=3",
        ),
        (
            CLOUD,
            "jira board open https://example.atlassian.net/jira/software/c/projects/P/boards/42/backlog",
            "/secure/RapidBoard.jspa?rapidView=42",
        ),
        (CLOUD, "jira read PROJ-1 --web", "/browse/PROJ-1"),
        (
            CLOUD,
            "jira read PROJ-1,PROJ-2 PROJ-1 --web --print",
            "/issues/?jql=key%20in%20%28%22PROJ-1%22%2C%20%22PROJ-2%22%29",
        ),
        (
            CLOUD,
            "jira search --jql project=PROJ&x#y --web",
            "/issues/?jql=project%3DPROJ%26x%23y",
        ),
        (
            CLOUD,
            "jira search --project PROJ --web",
            "/issues/?jql=project%20%3D%20%22PROJ%22",
        ),
        (
            CLOUD,
            "jira search --filter 10000 --web --print",
            "/issues/?filter=10000",
        ),
        (
            CLOUD,
            "confluence open 123456",
            "/wiki/pages/viewpage.action?pageId=123456",
        ),
        (
            CLOUD,
            "confluence open https://example.atlassian.net/wiki/spaces/S/blog/2026/01/31/13/T",
            "/wiki/pages/viewpage.action?pageId=13",
        ),
        (
            CLOUD,
            "confluence read 123456 --web",
            "/wiki/pages/viewpage.action?pageId=123456",
        ),
        (
            CLOUD,
            "confluence blog read 123456 --web --print",
            "/wiki/pages/viewpage.action?pageId=123456",
        ),
        (
            CLOUD,
            "confluence search --cql type=page&x#y --web",
            "/wiki/search?cql=type%3Dpage%26x%23y",
        ),
        (
            SERVER,
            "confluence open 123456",
            "/pages/viewpage.action?pageId=123456",
        ),
        (
            SERVER,
            "confluence search --cql type=page --web",
            "/dosearchsite.action?cql=type%3Dpage",
        ),
        (SERVER, "jira read PROJ-1 --web", "/browse/PROJ-1"),
    ] {
        let output = jiraiya_headless(dir.path(), instance, credential)
            .args(args.split(' '))
            .output()
            .expect("failed to run binary");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args}: {stderr}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("{instance}{path}\n"),
            "{args}"
        );
        // No opener was tried (it would fail with a warning).
        assert_eq!(stderr, "", "{args}");
    }
    let log = fs::read_to_string(dir.path().join("log.jsonl")).unwrap();
    assert!(!log.contains(r#""kind":"http""#), "no request may be sent");
}

#[test]
fn binary_completions_unknown_shell_fails() {
    let output = jiraiya_unlogged()
        .args(["completions", "banana"])
        .output()
        .expect("failed to run binary");
    assert!(!output.status.success());
}

/// Runs the binary with `JIRAIYA_LOG_FILE` pointed at a temp file and the
/// given args, returning the spawned process output.
fn run_with_log(log_file: &std::path::Path, args: &[&str]) -> std::process::Output {
    jiraiya_logging_to(log_file)
        .args(args)
        .output()
        .expect("failed to run binary")
}

#[test]
fn invocation_appends_at_least_one_line() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");

    let output = run_with_log(&log, &["help-all"]);
    assert!(output.status.success());

    let contents = fs::read_to_string(&log).expect("log file should exist");
    let lines: Vec<&str> = contents.lines().filter(|l| !l.is_empty()).collect();
    assert!(!lines.is_empty(), "expected at least one log line");

    // The last line is this invocation, with the resolved command path.
    let rec: serde_json::Value = serde_json::from_str(lines.last().unwrap()).unwrap();
    assert_eq!(rec["kind"], "invocation");
    assert_eq!(rec["command"], serde_json::json!(["help-all"]));
    assert_eq!(rec["exit_code"], 0);
    assert_eq!(rec["source"], "cli");
}

#[test]
fn jiraiya_log_reads_back_records_byte_identically() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");

    // Populate the log with one invocation, then read it back as JSON.
    assert!(run_with_log(&log, &["help-all"]).status.success());

    let on_disk = fs::read_to_string(&log).unwrap();
    let output = run_with_log(&log, &["log", "-o", "json"]);
    assert!(output.status.success());
    let rendered = String::from_utf8(output.stdout).unwrap();

    // `jiraiya log -o json` reproduces the on-disk NDJSON verbatim,
    // except its own (later) invocation line, which is appended after the read.
    for line in on_disk.lines().filter(|l| !l.is_empty()) {
        assert!(
            rendered.contains(line),
            "json output should contain on-disk line verbatim:\n{line}"
        );
    }
}

#[test]
fn invocation_command_line_redacts_url_query_secrets() {
    // A secret carried in a URL query/fragment must not reach the log via the
    // invocation record's argv (#1162). The command fails before any network
    // call (there are no credentials), but the invocation record is written on
    // the error path too.
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");

    let output = jiraiya_logging_to(&log)
        .args([
            "jira",
            "read",
            "PROJ-1",
            "--instance",
            "https://example.invalid/?access_token=hunter2&sig=deadbeef&page=3",
        ])
        .output()
        .expect("failed to run binary");
    assert!(
        !output.status.success(),
        "no credentials, so the read fails"
    );

    let contents = fs::read_to_string(&log).expect("log file should exist");
    assert!(
        !contents.contains("hunter2") && !contents.contains("deadbeef"),
        "url query secrets must not appear anywhere in the log:\n{contents}"
    );
    // The redacted, still-greppable form is what lands on disk; benign params
    // survive so substring filtering keeps working.
    assert!(contents.contains("access_token=REDACTED"));
    assert!(contents.contains("sig=REDACTED"));
    assert!(contents.contains("page=3"));
}

#[test]
fn log_disable_appends_nothing() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");

    let output = jiraiya_logging_to(&log)
        .arg("help-all")
        .env("JIRAIYA_LOG_DISABLE", "1")
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());
    assert!(!log.exists(), "no log file should be written when disabled");
}

#[test]
fn log_write_failure_does_not_change_exit_code() {
    // A log path under a non-directory cannot be created; the command must
    // still succeed because logging is best-effort.
    let dir = TempDir::new().unwrap();
    let not_a_dir = dir.path().join("file");
    fs::write(&not_a_dir, b"x").unwrap();
    let unwritable = not_a_dir.join("nested").join("log.jsonl");

    let output = run_with_log(&unwritable, &["help-all"]);
    assert!(
        output.status.success(),
        "command must exit 0 even when the log cannot be written"
    );
}

#[test]
fn bodies_flag_creates_parent_and_writes_record() {
    // A nested path whose parent does not exist exercises directory creation,
    // and JIRAIYA_LOG_BODIES=1 routes the write through the advisory-locked
    // path. (A local command makes no HTTP, so only the invocation is logged.)
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("nested").join("log.jsonl");

    let output = jiraiya_logging_to(&log)
        .arg("help-all")
        .env("JIRAIYA_LOG_BODIES", "1")
        .output()
        .expect("failed to run binary");
    assert!(output.status.success());

    let contents = fs::read_to_string(&log).expect("nested log file should be created");
    assert!(contents
        .lines()
        .any(|l| l.contains(r#""kind":"invocation""#)));
}

// ── Log pruning + rotation (#1121) ──────────────────────────────────────

/// One `kind: "http"` NDJSON line with the given id and RFC3339 timestamp.
fn seed_line(id: &str, ts: &str) -> String {
    format!("{{\"id\":\"{id}\",\"kind\":\"http\",\"timestamp\":\"{ts}\"}}\n")
}

#[test]
fn log_prune_by_age_removes_old_records() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");
    // A record in the distant past and one in the distant future.
    fs::write(
        &log,
        format!(
            "{}{}",
            seed_line("old", "2000-01-01T00:00:00.000Z"),
            seed_line("keep", "2999-01-01T00:00:00.000Z"),
        ),
    )
    .unwrap();

    let output = run_with_log(&log, &["log", "prune", "--older-than", "1d"]);
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.starts_with("Removed 1 record(s); kept 1"),
        "unexpected summary: {stdout}"
    );

    let contents = fs::read_to_string(&log).unwrap();
    assert!(!contents.contains(r#""id":"old""#), "old record pruned");
    assert!(contents.contains(r#""id":"keep""#), "recent record kept");
}

#[test]
fn log_prune_dry_run_reports_without_removing() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");
    fs::write(
        &log,
        format!(
            "{}{}",
            seed_line("old", "2000-01-01T00:00:00.000Z"),
            seed_line("keep", "2999-01-01T00:00:00.000Z"),
        ),
    )
    .unwrap();

    let output = run_with_log(&log, &["log", "prune", "--older-than", "1d", "--dry-run"]);
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.starts_with("Would remove 1 record(s)"), "{stdout}");

    // A dry run leaves the old record in place.
    let contents = fs::read_to_string(&log).unwrap();
    assert!(contents.contains(r#""id":"old""#), "dry run keeps the file");
}

#[test]
fn log_prune_by_size_keeps_newest_within_budget() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");
    // Five future-dated records (so age never removes any); each ~55 bytes.
    let mut body = String::new();
    for i in 0..5 {
        body.push_str(&seed_line(&i.to_string(), "2999-01-01T00:00:00.000Z"));
    }
    fs::write(&log, &body).unwrap();

    // A budget that fits only the two newest records.
    let output = run_with_log(&log, &["log", "prune", "--max-size", "120b"]);
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.starts_with("Removed "), "{stdout}");

    let contents = fs::read_to_string(&log).unwrap();
    assert!(!contents.contains(r#""id":"0""#), "oldest dropped");
    assert!(contents.contains(r#""id":"4""#), "newest kept");
}

#[test]
fn log_prune_rejects_invalid_inputs() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");

    // No bound given.
    assert!(!run_with_log(&log, &["log", "prune"]).status.success());
    // Unparseable duration and size each fail.
    assert!(
        !run_with_log(&log, &["log", "prune", "--older-than", "nope"])
            .status
            .success()
    );
    assert!(!run_with_log(&log, &["log", "prune", "--max-size", "nope"])
        .status
        .success());
}

#[cfg(unix)]
#[test]
fn log_auto_rotates_at_size_cap() {
    let dir = TempDir::new().unwrap();
    let log = dir.path().join("log.jsonl");

    // A cap smaller than a single invocation record forces a rotation on
    // every write past the first; keep only two rotated files.
    for _ in 0..5 {
        let output = jiraiya_logging_to(&log)
            .arg("help-all")
            .env("JIRAIYA_LOG_MAX_SIZE", "100")
            .env("JIRAIYA_LOG_KEEP_FILES", "2")
            .output()
            .expect("failed to run binary");
        assert!(output.status.success());
    }

    let sibling = |suffix: &str| {
        let mut name = log.clone().into_os_string();
        name.push(suffix);
        std::path::PathBuf::from(name)
    };
    assert!(log.exists(), "live log present");
    assert!(sibling(".1").exists(), "one rotated file present");
    assert!(sibling(".2").exists(), "second rotated file present");
    assert!(
        !sibling(".3").exists(),
        "keep-files bound drops the oldest beyond 2"
    );
    assert!(sibling(".lock").exists(), "rotation lock file present");
}

// ── Log filter surface (#1122) ──────────────────────────────────────────

/// A pre-populated log with distinct records for exercising the new filter
/// surface (#1122): a failed `jira read` invocation, its slow Jira HTTP
/// request, and a fast Confluence request on a later day.
fn seeded_log(dir: &std::path::Path) -> std::path::PathBuf {
    let log = dir.join("log.jsonl");
    let lines = [
        r#"{"id":"0001","invocation_id":"inv-a","kind":"invocation","timestamp":"2026-07-01T00:00:00.000Z","command":["jira","read"],"exit_code":1,"duration_ms":100,"source":"cli"}"#,
        r#"{"id":"0002","invocation_id":"inv-a","kind":"http","timestamp":"2026-07-01T00:00:01.000Z","service":"jira","method":"GET","status_code":200,"elapsed_ms":2500,"url":"https://example.atlassian.net/rest/api/3/issue/PROJ-1"}"#,
        r#"{"id":"0003","invocation_id":"inv-b","kind":"http","timestamp":"2026-07-03T00:00:00.000Z","service":"confluence","method":"POST","status_code":200,"elapsed_ms":50,"url":"https://example.atlassian.net/wiki/api/v2/pages/1"}"#,
    ];
    fs::write(&log, format!("{}\n", lines.join("\n"))).unwrap();
    log
}

#[test]
fn log_filters_slow_requests_and_failed_runs() {
    let dir = TempDir::new().unwrap();
    let log = seeded_log(dir.path());

    // Slow requests: only the 2500ms Jira request, not the 50ms one.
    let out = run_with_log(&log, &["log", "--query", "elapsed:>1000", "-o", "json"]);
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains(r#""id":"0002""#),
        "slow request present:\n{stdout}"
    );
    assert!(!stdout.contains(r#""id":"0003""#), "fast request excluded");

    // Failed runs: the exit_code:1 invocation.
    let out = run_with_log(&log, &["log", "--query", "exit_code:>0", "-o", "json"]);
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains(r#""id":"0001""#),
        "failed run present:\n{stdout}"
    );
    assert!(!stdout.contains(r#""id":"0002""#));
}

#[test]
fn log_filters_by_service_and_bounded_window() {
    let dir = TempDir::new().unwrap();
    let log = seeded_log(dir.path());

    // The service tag is filterable.
    let out = run_with_log(&log, &["log", "--service", "jira", "-o", "json"]);
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains(r#""id":"0002""#),
        "jira record present:\n{stdout}"
    );
    assert!(
        !stdout.contains(r#""id":"0003""#),
        "confluence record excluded"
    );

    // A bounded window with absolute dates keeps only July 3rd's record.
    let out = run_with_log(
        &log,
        &[
            "log",
            "--since",
            "2026-07-02",
            "--until",
            "2026-07-04",
            "-o",
            "json",
        ],
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains(r#""id":"0003""#),
        "in-window record present:\n{stdout}"
    );
    assert!(
        !stdout.contains(r#""id":"0001""#),
        "before --since excluded"
    );
    assert!(
        !stdout.contains(r#""id":"0002""#),
        "before --since excluded"
    );
}

/// Text another user of the site could write: an escape sequence that retitles
/// the terminal and one that clears it, a second line, DEL, a C1 control and a
/// bidirectional override.
const HOSTILE: &str = "a\u{1b}]0;t\u{7}\u{1b}[2J\r\nb\u{7f}\u{9b}\u{202e}c";

/// No escape or control character from the site reaches the terminal in text a
/// person reads, while data output keeps it (rust-works/jiraiya#561).
#[tokio::test(flavor = "multi_thread")]
async fn text_from_the_site_is_sanitised_for_the_terminal_and_kept_as_data() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let issue = serde_json::json!({
        "id": "10001", "key": "PROJ-1",
        "fields": {"summary": HOSTILE, "status": {"name": HOSTILE}, "subtasks": []}
    });
    Mock::given(method("POST"))
        .and(path("/rest/api/3/jql/parse"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"queries": [{"errors": []}]})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/search/jql"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"issues": [issue], "isLast": true})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&issue))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-2"))
        // A body of the characters themselves, not JSON's escapes of them.
        .respond_with(ResponseTemplate::new(400).set_body_string(format!("refused: {HOSTILE}")))
        .mount(&server)
        .await;

    let run = |args: &[&str]| {
        let output = jiraiya_unlogged()
            .args(args)
            .env("ATLASSIAN_EMAIL", "user@test.com")
            .env("ATLASSIAN_API_TOKEN", "token")
            .env("ATLASSIAN_INSTANCE_URL", server.uri())
            .output()
            .expect("failed to run binary");
        (
            output.status.success(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };
    // Nothing a terminal acts on, besides tabs and newlines.
    let assert_safe = |text: &str| {
        let found: Vec<char> = text
            .chars()
            .filter(|c| (c.is_control() && !matches!(c, '\t' | '\n')) || *c == '\u{202e}')
            .collect();
        assert!(found.is_empty(), "{found:?} in {text:?}");
    };

    // A table keeps each cell on its row.
    let (ok, stdout, stderr) = run(&["jira", "search", "--jql", "project = PROJ"]);
    assert!(ok, "{stderr}");
    assert_safe(&stdout);
    assert_safe(&stderr);
    assert!(
        stdout
            .lines()
            .any(|line| line.starts_with("PROJ-1") && line.matches("a]0;t[2J bc").count() == 2),
        "{stdout}"
    );

    // A dry run names the issue on one line.
    let (ok, stdout, stderr) = run(&["jira", "delete", "PROJ-1", "--dry-run"]);
    assert!(ok, "{stderr}");
    assert_eq!(stdout, "Would delete PROJ-1 (a]0;t[2J bc).\n");

    // An error quotes the site's answer.
    let (ok, stdout, stderr) = run(&["jira", "read", "PROJ-2"]);
    assert!(!ok, "{stdout}");
    assert!(stderr.contains("refused: a]0;t[2J\nbc"), "{stderr}");
    assert_safe(&stderr);

    // Data is as the site holds it.
    let (ok, stdout, stderr) = run(&["jira", "search", "--jql", "project = PROJ", "-o", "json"]);
    assert!(ok, "{stderr}");
    let found: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(found["issues"][0]["summary"], HOSTILE, "{stdout}");
    let (ok, stdout, stderr) = run(&["jira", "read", "PROJ-1"]);
    assert!(ok, "{stderr}");
    let (_, frontmatter) = stdout.split_once("---\n").unwrap();
    let (frontmatter, _) = frontmatter.split_once("---\n").unwrap();
    let frontmatter: serde_norway::Value = serde_norway::from_str(frontmatter).unwrap();
    assert_eq!(frontmatter["summary"], HOSTILE, "{stdout}");
}

/// The questions a write and an edit ask show the site's text without its
/// control characters, and a "no" sends nothing (rust-works/jiraiya#561).
#[tokio::test(flavor = "multi_thread")]
async fn a_declined_write_shows_the_change_without_control_characters() {
    use std::io::Write;
    use std::process::Stdio;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let get = |route: &str, body: serde_json::Value| {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
    };
    get(
        "/rest/api/3/issue/PROJ-1",
        serde_json::json!({"id": "10001", "key": "PROJ-1", "fields": {"summary": HOSTILE}}),
    )
    .mount(&server)
    .await;
    get(
        "/wiki/api/v2/pages/12345",
        serde_json::json!({
            "id": "12345",
            "title": HOSTILE,
            "status": "current",
            "spaceId": "98765",
            "version": {"number": 1},
            "body": {"atlas_doc_format": {
                "value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"
            }}
        }),
    )
    .mount(&server)
    .await;
    get(
        "/wiki/api/v2/spaces/98765",
        serde_json::json!({"key": "ENG"}),
    )
    .mount(&server)
    .await;
    get(
        "/wiki/api/v2/spaces",
        serde_json::json!({"results": [{"id": "98765", "key": "ENG"}]}),
    )
    .mount(&server)
    .await;
    get(
        "/wiki/api/v2/spaces/98765/pages",
        serde_json::json!({"results": []}),
    )
    .mount(&server)
    .await;

    let dir = TempDir::new().unwrap();
    let issue = dir.path().join("issue.md");
    fs::write(
        &issue,
        "---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: New\n---\n\nBody\n",
    )
    .unwrap();
    let adf = dir.path().join("body.json");
    // A body that differs from the issue's, which has none, so it is asked
    // about.
    fs::write(
        &adf,
        r#"{"version":1,"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"x"}]}]}"#,
    )
    .unwrap();
    let page = dir.path().join("page.md");
    fs::write(
        &page,
        format!(
            "---\ntype: confluence\ninstance: {}\npage_id: '12345'\ntitle: New\n\
             space_key: ENG\n---\n\nBody\n",
            server.uri()
        ),
    )
    .unwrap();
    let run = |args: &[&str], answers: &str| {
        let mut child = jiraiya_unlogged()
            .args(args)
            // A program that fails, for the editor's menu.
            .env("JIRAIYA_EDITOR", "false")
            .env("TMPDIR", dir.path())
            .env("ATLASSIAN_EMAIL", "user@test.com")
            .env("ATLASSIAN_API_TOKEN", "token")
            .env("ATLASSIAN_INSTANCE_URL", server.uri())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("failed to run binary");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(answers.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{args:?}: {stdout}{stderr}");
        assert!(
            !stdout.contains(['\u{1b}', '\u{7}', '\u{9b}', '\u{202e}']),
            "{stdout:?}"
        );
        stdout
    };
    let file = |path: &std::path::Path| path.to_str().unwrap().to_string();

    // A document's field changes.
    let stdout = run(&["jira", "write", "PROJ-1", &file(&issue)], "n\n");
    assert!(stdout.contains("About to update PROJ-1:\n"), "{stdout}");
    // A field's value is quoted as JSON, which leaves DEL, C1 and the
    // bidirectional controls to be removed.
    let change = r#"  summary: "a\u001b]0;t\u0007\u001b[2J\r\nbc" -> "New""#;
    assert!(stdout.lines().any(|line| line == change), "{stdout}");

    // A description alone, as ADF.
    let args = ["jira", "write", "PROJ-1", "--format", "adf", &file(&adf)];
    let stdout = run(&args, "n\n");
    assert!(stdout.starts_with("About to update PROJ-1:\n"), "{stdout}");

    // Fields alone.
    let args = [
        "jira",
        "write",
        "PROJ-1",
        "--assignee",
        "123456789012345678901234",
    ];
    let stdout = run(&args, "n\n");
    assert!(stdout.starts_with("About to update PROJ-1:\n"), "{stdout}");

    // A page's title.
    let stdout = run(&["confluence", "write", "12345", &file(&page)], "n\n");
    assert!(
        stdout.contains("  Title: New (was: a]0;t[2J bc)\n"),
        "{stdout}"
    );

    // The editor's menu, left after an editor that fails.
    let stdout = run(&["jira", "edit", "PROJ-1"], "e\nq\n");
    assert!(stdout.starts_with("Fetching PROJ-1...\n"), "{stdout}");
    if cfg!(unix) {
        assert!(
            stdout.contains("Editor exited with non-zero status"),
            "{stdout}"
        );
    }

    let sent = server.received_requests().await.unwrap();
    assert!(
        sent.iter().all(|r| r.method == wiremock::http::Method::GET),
        "{sent:?}"
    );
}

#[test]
fn confluence_push_offline_dry_run_validates_tree_without_credentials() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("index.md"), "# Team Handbook\n\nWelcome.\n").unwrap();
    fs::create_dir_all(dir.path().join("sub")).unwrap();
    fs::write(
        dir.path().join("sub/index.md"),
        "# Architecture\n\nSee [Home](../index.md).\n",
    )
    .unwrap();

    let output = jiraiya_unlogged()
        .args(["confluence", "push"])
        .arg(dir.path())
        .args(["--space", "ENG", "--dry-run"])
        .output()
        .expect("failed to run binary");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stderr.contains("warning: the site was not read"),
        "{stderr}"
    );
    assert!(
        stdout.contains("[create]    index.md -> \"Team Handbook\""),
        "{stdout}"
    );
    assert!(
        stdout.contains("[create]    sub/index.md -> \"Architecture\""),
        "{stdout}"
    );
    assert!(
        stdout.contains("Plan: 2 to create, 0 to update, 0 unchanged."),
        "{stdout}"
    );
}

// ── What `cargo install` installs ───────────────────────────────

/// `cargo install` installs every binary whose required features are on, so a
/// maintainer tool that does not require `dev-tools` lands on the user's `PATH`
/// (rust-works/jiraiya#856). That includes a new file in `src/bin/`, which
/// cargo picks up without a `[[bin]]` entry.
#[test]
fn only_the_cli_and_the_mcp_server_install_without_dev_tools() -> Result<()> {
    let output = std::process::Command::new(env!("CARGO"))
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout)?;

    let mut installable: Vec<(String, Vec<String>)> = metadata["packages"][0]["targets"]
        .as_array()
        .expect("the package has targets")
        .iter()
        .filter(|target| target["kind"] == serde_json::json!(["bin"]))
        .map(|target| {
            let name = target["name"].as_str().expect("a target has a name");
            let required = target["required-features"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|feature| feature.as_str().map(str::to_owned))
                .collect::<Vec<_>>();
            (name.to_owned(), required)
        })
        .filter(|(_, required)| !required.iter().any(|feature| feature == "dev-tools"))
        .collect();
    installable.sort();

    assert_eq!(
        installable,
        [
            ("jiraiya".to_owned(), vec![]),
            ("jiraiya-mcp".to_owned(), vec!["mcp".to_owned()]),
        ]
    );
    Ok(())
}

/// Issues #889 and #891, on the binary: a successful upload prints a note and
/// no warning, declining the write is warned that the upload stays, and a
/// refused write uploads nothing.
#[tokio::test(flavor = "multi_thread")]
async fn jira_write_upload_images_reports_a_note_and_checks_before_uploading() {
    use std::io::Write as _;
    use std::process::Stdio;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let issue = "/rest/api/3/issue/PROJ-1";
    let ok = |body: serde_json::Value| ResponseTemplate::new(200).set_body_json(body);
    Mock::given(method("GET"))
        .and(path(issue))
        .and(query_param("fields", "attachment"))
        .respond_with(ok(serde_json::json!({"fields": {"attachment": []}})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(issue))
        .respond_with(ok(
            serde_json::json!({"key": "PROJ-1", "fields": {"summary": "T"}}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/issue/PROJ-1/attachments"))
        .respond_with(ok(serde_json::json!([{
            "id": "300", "filename": "shot.png", "mimeType": "image/png",
            "size": 3, "content": "https://x/300"
        }])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/attachment/content/300"))
        .respond_with(ResponseTemplate::new(303).insert_header(
            "Location",
            "https://api.media.atlassian.com/file/0f6c2a1e-1111-2222-3333-444455556666/binary",
        ))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(issue))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("shot.png"), b"png").unwrap();
    let body = dir.path().join("body.md");
    let document =
        "---\ntype: jira\ninstance: ''\nkey: PROJ-1\nsummary: T\n---\n\n![s](shot.png)\n";

    // Runs the write of `content`, answering with `input`; returns whether it
    // succeeded, stdout, stderr and the requests that changed the site.
    let run = |content: &'static str, flags: &'static [&'static str], input: &'static str| {
        fs::write(&body, content).unwrap();
        let mut command = jiraiya_unlogged();
        command
            .env("ATLASSIAN_INSTANCE_URL", server.uri())
            .env("ATLASSIAN_EMAIL", "user@test.com")
            .env("ATLASSIAN_API_TOKEN", "token")
            .args(["jira", "write", "PROJ-1"])
            .arg(&body)
            .arg("--upload-images")
            .args(flags)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let server = &server;
        async move {
            let before = server.received_requests().await.unwrap().len();
            let output = tokio::task::spawn_blocking(move || {
                let mut child = command.spawn().expect("failed to run binary");
                // A run that asks nothing may exit before this is written.
                let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
                child.wait_with_output().expect("failed to run binary")
            })
            .await
            .unwrap();
            let writes: Vec<String> = server.received_requests().await.unwrap()[before..]
                .iter()
                .filter(|r| r.method != wiremock::http::Method::GET)
                .map(|r| r.method.to_string())
                .collect();
            (
                output.status.success(),
                String::from_utf8_lossy(&output.stdout).into_owned(),
                String::from_utf8_lossy(&output.stderr).into_owned(),
                writes,
            )
        }
    };

    let (succeeded, _, stderr, writes) = run(document, &["--force"], "").await;
    assert!(succeeded, "{stderr}");
    assert_eq!(writes, ["POST", "PUT"], "{stderr}");
    assert!(
        stderr.contains("note: Uploaded 1 image(s) to PROJ-1: shot.png (id 300)"),
        "{stderr}"
    );
    // The one warning is of the hand-written document, which has no `digest`.
    let warnings: Vec<&str> = stderr
        .lines()
        .filter(|line| line.starts_with("warning:"))
        .collect();
    assert_eq!(warnings.len(), 1, "{stderr}");
    assert!(warnings[0].contains("has no `digest`"), "{stderr}");

    // Yes to the upload, no to the write.
    let (succeeded, stdout, stderr, writes) = run(document, &[], "y\nn\n").await;
    assert!(succeeded, "{stderr}");
    assert_eq!(writes, ["POST"], "{stdout}{stderr}");
    assert!(
        stdout.contains(
            "1 image(s) were already uploaded to PROJ-1 and will stay there if you answer no."
        ),
        "{stdout}"
    );

    // No frontmatter: refused before the upload is asked about.
    let (succeeded, stdout, stderr, writes) = run("![s](shot.png)\n", &[], "y\ny\n").await;
    assert!(!succeeded);
    assert!(stderr.contains("frontmatter"), "{stderr}");
    assert!(!stdout.contains("Upload them?"), "{stdout}");
    assert!(writes.is_empty(), "{writes:?}");
}

/// A page write dry run starts with a one-line verdict, and a write reports
/// the version it made only when Confluence names it (rust-works/jiraiya#999
/// and #1000).
#[tokio::test(flavor = "multi_thread")]
async fn binary_reports_the_outcome_of_a_page_write() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // Page 12345 at `version` in `status`, holding "Body", whose update is
    // answered with `answer`.
    async fn page(status: &str, version: u32, answer: serde_json::Value) -> MockServer {
        let body = serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Body"}]}
        ]});
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345", "title": "Plan", "status": status, "spaceId": "98765",
                "version": {"number": version},
                "body": {"atlas_doc_format": {"value": body.to_string()}}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .mount(&server)
            .await;
        server
    }

    const NEW: &str = "---\ntype: confluence\n---\n\nNew\n";
    const SAME: &str = "---\ntype: confluence\n---\n\nBody\n";

    let dir = TempDir::new().unwrap();
    let file = dir.path().join("page.md");
    let write = |site: Option<&str>, text: &str, args: &[&str]| {
        fs::write(&file, text).unwrap();
        let mut command = jiraiya_unlogged();
        command
            .args(["confluence", "write", "12345"])
            .arg(&file)
            .args(args);
        if let Some(site) = site {
            command
                .env("ATLASSIAN_EMAIL", "user@example.com")
                .env("ATLASSIAN_API_TOKEN", "token")
                .env("ATLASSIAN_INSTANCE_URL", site);
        }
        let output = command.output().expect("failed to run binary");
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    let first_line = |stdout: &str| stdout.lines().next().unwrap_or_default().to_string();

    let current = page("current", 6, serde_json::json!({"version": {"number": 7}})).await;
    let uri = current.uri();
    let (ok, stdout, stderr) = write(Some(&uri), NEW, &["--dry-run"]);
    assert!(ok, "{stderr}");
    assert_eq!(first_line(&stdout), "would update v6 -> v7", "{stdout}");

    let (ok, stdout, stderr) = write(Some(&uri), SAME, &["--dry-run"]);
    assert!(ok, "{stderr}");
    assert_eq!(first_line(&stdout), "no changes", "{stdout}");
    assert!(stdout.contains("No changes detected"), "{stdout}");

    let (ok, stdout, stderr) = write(Some(&uri), SAME, &["--dry-run", "--allow-unchanged"]);
    assert!(ok, "{stderr}");
    assert_eq!(
        first_line(&stdout),
        "would update v6 -> v7 (title and body unchanged: Confluence may make no new version)"
    );

    let invalid = r#"{"version":1,"type":"doc","content":[{"type":"text","text":"a"}]}"#;
    let (ok, stdout, _) = write(Some(&uri), invalid, &["--dry-run", "--format", "adf"]);
    assert!(!ok);
    assert_eq!(
        first_line(&stdout),
        "would fail: the document is not valid ADF",
        "{stdout}"
    );

    let (ok, stdout, stderr) = write(Some(&uri), SAME, &["--dry-run", "--message", "why"]);
    assert!(ok, "{stderr}");
    assert_eq!(
        first_line(&stdout),
        "would update v6 -> v7 (title and body unchanged: Confluence may make no new version)"
    );

    let (ok, stdout, _) = write(None, invalid, &["--dry-run", "--format", "adf"]);
    assert!(!ok);
    assert_eq!(
        first_line(&stdout),
        "would fail: the document is not valid ADF",
        "{stdout}"
    );

    let (ok, stdout, stderr) = write(None, NEW, &["--dry-run"]);
    assert!(ok, "{stderr}");
    assert_eq!(
        first_line(&stdout),
        "unknown (not read: cannot say what would change)",
        "{stdout}"
    );

    for extra in [&["--force"][..], &["--force", "--ignore-version"]] {
        let (ok, stdout, stderr) = write(Some(&uri), NEW, extra);
        assert!(ok, "{stderr}");
        assert_eq!(stdout, "Updated 12345 successfully (version 7).\n");
    }

    // An answer that names no version is not guessed at.
    let silent = page("current", 6, serde_json::json!({})).await;
    let (ok, stdout, stderr) = write(Some(&silent.uri()), NEW, &["--force"]);
    assert!(ok, "{stderr}");
    assert_eq!(stdout, "Updated 12345 successfully.\n");

    let patched = jiraiya_unlogged()
        .args(["confluence", "patch", "12345"])
        .args(["--find", "Body", "--replace", "New", "--force"])
        .env("ATLASSIAN_EMAIL", "user@example.com")
        .env("ATLASSIAN_API_TOKEN", "token")
        .env("ATLASSIAN_INSTANCE_URL", &uri)
        .output()
        .expect("failed to run binary");
    let stdout = String::from_utf8_lossy(&patched.stdout);
    assert!(
        stdout.ends_with("Updated page 12345 (version 7).\n"),
        "{stdout}{}",
        String::from_utf8_lossy(&patched.stderr)
    );

    let draft = page("draft", 1, serde_json::json!({"version": {"number": 1}})).await;
    let (ok, stdout, stderr) = write(Some(&draft.uri()), NEW, &["--dry-run"]);
    assert!(ok, "{stderr}");
    assert_eq!(
        first_line(&stdout),
        "would update draft (no new version)",
        "{stdout}"
    );
    let (ok, stdout, stderr) = write(Some(&draft.uri()), NEW, &["--force"]);
    assert!(ok, "{stderr}");
    assert_eq!(stdout, "Updated 12345 successfully.\n");
}

/// The dry run of a storage-format write starts with the same verdict, and the
/// write reports the version the server names (rust-works/jiraiya#999 and
/// #1000).
#[tokio::test(flavor = "multi_thread")]
async fn binary_reports_the_outcome_of_a_storage_write() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/content/12"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "12", "type": "page", "title": "Title",
            "version": {"number": 7, "when": "2026-01-02T03:04:05.000Z"},
            "body": {"storage": {"value": "<p>old</p>", "representation": "storage"}}
        })))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/rest/api/content/12"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"version": {"number": 8}})),
        )
        .mount(&server)
        .await;

    let dir = TempDir::new().unwrap();
    let file = dir.path().join("body.xml");
    let write = |body: &str, args: &[&str]| {
        fs::write(&file, body).unwrap();
        let output = jiraiya_unlogged()
            .args(["confluence", "write", "12", "--format", "storage"])
            .args(["--expected-version", "7"])
            .arg(&file)
            .args(args)
            .env("ATLASSIAN_PAT", "pat")
            .env("ATLASSIAN_INSTANCE_URL", server.uri())
            .output()
            .expect("failed to run binary");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{stderr}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };

    let stdout = write("<p>new</p>", &["--dry-run"]);
    assert!(stdout.starts_with("would update v7 -> v8\n"), "{stdout}");
    let stdout = write("<p>old</p>", &["--dry-run"]);
    assert!(stdout.starts_with("no changes\n"), "{stdout}");
    assert_eq!(
        write("<p>new</p>", &["--force"]),
        "Updated 12 successfully (version 8).\n"
    );
}

/// A blog post's dry run starts with the same verdict, and `edit` reports the
/// version it made (rust-works/jiraiya#999 and #1000).
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn binary_reports_the_outcome_of_a_blog_dry_run_and_an_edit() {
    use std::io::Write;
    use std::process::Stdio;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let body = serde_json::json!({"version": 1, "type": "doc", "content": [
        {"type": "paragraph", "content": [{"type": "text", "text": "Body"}]}
    ]});
    let server = MockServer::start().await;
    for collection in ["pages", "blogposts"] {
        Mock::given(method("GET"))
            .and(path(format!("/wiki/api/v2/{collection}/12345")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345", "title": "Plan", "status": "current", "spaceId": "98765",
                "version": {"number": 6},
                "body": {"atlas_doc_format": {"value": body.to_string()}}
            })))
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/spaces/98765"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "ENG"})))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/wiki/api/v2/pages/12345"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"version": {"number": 7}})),
        )
        .mount(&server)
        .await;

    let dir = TempDir::new().unwrap();
    let command = || {
        let mut command = jiraiya_unlogged();
        command
            .env("ATLASSIAN_EMAIL", "user@example.com")
            .env("ATLASSIAN_API_TOKEN", "token")
            .env("ATLASSIAN_INSTANCE_URL", server.uri());
        command
    };

    let file = dir.path().join("post.md");
    fs::write(
        &file,
        "---\ntype: confluence\ncontent_type: blogpost\n---\n\nNew\n",
    )
    .unwrap();
    let output = command()
        .args(["confluence", "blog", "write", "12345", "--dry-run"])
        .arg(&file)
        .output()
        .expect("failed to run binary");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.starts_with("would update v6 -> v7\n"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let editor = dir.path().join("editor.sh");
    fs::write(
        &editor,
        "sed 's/^Body$/New/' \"$1\" > \"$1.new\" && mv \"$1.new\" \"$1\"\n",
    )
    .unwrap();
    let mut child = command()
        .args(["confluence", "edit", "12345"])
        .env("JIRAIYA_EDITOR", format!("sh {}", editor.display()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run binary");
    child.stdin.take().unwrap().write_all(b"e\na\n").unwrap();
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Updated 12345 successfully (version 7)."),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
