//! Error types for Atlassian operations.

use std::borrow::Cow;

use thiserror::Error;

use crate::atlassian::adf_schema::AdfSchemaViolation;
use crate::atlassian::adf_validated::AdfValidationError;
use crate::atlassian::confluence_types::ConfluenceContentType;
use crate::utils::settings::EnvValueSource;
use crate::utils::terminal;

/// Errors that can occur during Atlassian operations.
#[derive(Error, Debug)]
pub enum AtlassianError {
    /// Atlassian credentials are missing or incomplete.
    ///
    /// The message names the missing variables (never a value), where they
    /// were looked for, and the `auth login` command for the active profile.
    #[error(
        "Atlassian credentials {}. Missing: {}. Looked in {}.{} Run `{}`",
        if *nothing_set { "not configured" } else { "are incomplete" },
        missing.join("; "),
        looked_in(profile.as_deref()),
        ignored_note(ignored, profile.as_deref()),
        login_command(profile.as_deref())
    )]
    CredentialsNotFound {
        /// Each missing value, named by the variables that would supply it.
        missing: Vec<String>,
        /// The selected profile, whose `env` map alone was read: a profile
        /// reads its credentials from nothing else (rust-works/jiraiya#405,
        /// rust-works/jiraiya#415). `None` for the process environment and
        /// the base `env` map.
        profile: Option<String>,
        /// Whether no credential value was set at all.
        nothing_set: bool,
        /// Variables that would supply a missing value but are set in the
        /// process environment, which the selected profile ignores; named so
        /// a configuration that relied on them says how to move them.
        ignored: Vec<String>,
    },

    /// An Atlassian API request failed.
    ///
    /// The message shortens the body (an HTML page is only named), and adds
    /// what to check when the address or the credentials look wrong.
    #[error(
        "Atlassian API request failed: HTTP {status}: {}{}",
        summarize_body(body),
        failure_hint(*status, body)
    )]
    ApiRequestFailed {
        /// HTTP status code.
        status: u16,
        /// Response body text, in full.
        body: String,
    },

    /// Jira did not accept the credentials. It then answers as it would an
    /// anonymous user, often with an empty result or "does not exist", so the
    /// response is not used.
    #[error(
        "Atlassian authentication failed: the credentials were rejected (HTTP {status}, \
         {reason}). {}",
        rejected_hint(*oauth)
    )]
    CredentialsRejected {
        /// HTTP status code.
        status: u16,
        /// The login failure Jira reported.
        reason: String,
        /// Whether the request was signed with an OAuth login, which is
        /// renewed with `jiraiya login` and not with an API token.
        oauth: bool,
    },

    /// Atlassian refused an operation with HTTP 401 because the OAuth token's
    /// scopes do not cover it. The message says which scopes the operation
    /// needs, and that the app and the login both need them.
    #[error("{0}")]
    OAuthScopeMismatch(String),

    /// A refresh found that the OAuth login in `settings.json` is no longer
    /// the one the client was made with: another site's tokens would be sent
    /// to this one.
    #[error(
        "the Atlassian OAuth login in settings.json changed to another site or cloud ID while \
         this one was in use, so its tokens are not used here; run the command again, which reads \
         the new login"
    )]
    OAuthLoginChanged,

    /// The OAuth tokens changed while requests had to be made as one account
    /// (`AtlassianClient::require_account`), and
    /// the new ones are not known to be its. The message says why. The request
    /// was not carried out.
    #[error(
        "the Atlassian login changed while sending, and is not verified to be the account that \
         was checked ({0}), so nothing was sent with it; run the command again"
    )]
    OAuthAccountUnverified(String),

    /// Atlassian issued new OAuth tokens and they could not be saved, so the
    /// refresh token in `settings.json` is spent. The message says why, and to
    /// log in again.
    #[error("{0}")]
    OAuthTokensNotSaved(String),

    /// A Confluence page or blog post changed after the version an update was
    /// based on, so nothing was written.
    #[error(
        "Version conflict: {content_type} {page_id} changed after version {based_on}, which this \
         write is based on{}. Nothing was written: read the {content_type} again and reapply your \
         change",
        current.map(|v| format!(" (it is now at version {v})")).unwrap_or_default()
    )]
    VersionConflict {
        /// Whether it is a page or a blog post.
        content_type: ConfluenceContentType,
        /// Page or blog post ID.
        page_id: String,
        /// Version the rejected update was based on.
        based_on: u32,
        /// The page's version, when known.
        current: Option<u32>,
    },

    /// A write was addressed to a page or blog post that is neither current
    /// nor a draft. Confluence answers an update of a trashed page by restoring
    /// it and discarding the new content, so none is sent.
    #[error(
        "{} {page_id} is {status}, so nothing was written: only current and draft {content_type}s \
         can be written. {}, then read it again and reapply your change",
        content_type.capitalized(),
        restore_advice(*content_type, page_id, status)
    )]
    PageNotWritable {
        /// Whether it is a page or a blog post.
        content_type: ConfluenceContentType,
        /// Page or blog post ID.
        page_id: String,
        /// The page's status.
        status: String,
    },

    /// A Confluence write/update/create returned HTTP 500 and the submitted ADF
    /// payload contains a known schema violation that is the likely cause.
    ///
    /// Multi-line `Display` matches the format requested in issue #715: a header
    /// line, a `Diagnosis:` line naming the offending nesting or arity error,
    /// and an optional `Hint:` line. The raw response body is intentionally
    /// omitted from the user-facing message — it is already logged at `debug!`
    /// by the call site.
    #[error("{}", format_diagnosis(diagnosis, hint.as_deref()))]
    ApiRequestFailedWithDiagnosis {
        /// Raw response body (kept for callers that want to log it).
        body: String,
        /// The first ADF schema violation found in the submitted document.
        diagnosis: AdfSchemaViolation,
        /// Optional human-readable suggestion for resolving the violation.
        hint: Option<String>,
    },

    /// The JFM document is invalid or malformed.
    #[error("Invalid JFM document: {0}")]
    InvalidDocument(String),

    /// An error occurred during ADF conversion.
    #[error("ADF conversion error: {0}")]
    ConversionError(String),

    /// The converted ADF document violates Confluence's nesting constraints.
    #[error("{0}")]
    InvalidAdfNesting(#[from] AdfValidationError),

    /// A JIRA write returned HTTP 400 because one or more fields require
    /// rich-text content in ADF format (e.g. `customfield_10088`) but the
    /// caller submitted a plain string. The multi-line `Display` matches the
    /// format requested in issue #867: a header line naming the offending
    /// field(s), a `To fix:` line pointing at JFM / raw-ADF inputs, and an
    /// `Original API error:` line preserving JIRA's verbatim wording.
    #[error("{}", format_jira_adf_field_required(fields, original_message))]
    JiraAdfFieldRequired {
        /// Stable JIRA field IDs (e.g. `customfield_10088`) whose error
        /// message indicated they require an ADF document.
        fields: Vec<String>,
        /// Verbatim message from JIRA's `errors.<field>` entry — preserved
        /// so the `Original API error:` line shows what JIRA actually said
        /// (and we degrade gracefully if Atlassian changes the wording).
        original_message: String,
        /// Raw response body (kept for callers that want to log it).
        body: String,
    },

    /// A JIRA write or create returned HTTP 400 because the reporter cannot
    /// be set. Jira gives one message whether the caller lacks the Modify
    /// Reporter permission or the Reporter field is missing from the issue's
    /// screen, so both are named.
    #[error(
        "Jira refused to set the reporter: changing it needs the Modify Reporter project \
         permission and the Reporter field on the issue's screen. Ask a Jira administrator for \
         them, or leave the reporter unchanged (remove the `reporter_account_id` change, or the \
         `--reporter` flag or `reporter` parameter).\n\nOriginal API error: \"{original_message}\""
    )]
    JiraReporterRefused {
        /// Verbatim message from JIRA's `errors.reporter` entry.
        original_message: String,
        /// Raw response body (kept for callers that want to log it).
        body: String,
    },
}

/// Explains a failed issue delete that Jira may have refused because the
/// issue has sub-tasks.
///
/// Jira answers HTTP 400 when an issue with sub-tasks is deleted without
/// `deleteSubtasks=true`, in its own API terms. `option` names how the caller
/// asks for them to be deleted too (`--delete-subtasks` on the command line,
/// `delete_subtasks: true` over MCP). Other errors are returned unchanged.
pub fn with_subtask_delete_hint(err: anyhow::Error, key: &str, option: &str) -> anyhow::Error {
    let refused = matches!(
        err.downcast_ref::<AtlassianError>(),
        Some(AtlassianError::ApiRequestFailed { status: 400, .. })
    );
    if refused {
        err.context(format!(
            "Jira refused to delete {key}. If it has sub-tasks, pass {option} to delete them with it"
        ))
    } else {
        err
    }
}

/// The most characters of a response body that an error message quotes.
const MAX_BODY_CHARS: usize = 2000;

/// The most characters of an HTML page's title that an error message quotes.
const MAX_TITLE_CHARS: usize = 200;

/// The settings `env` map credentials are read from: the active profile's,
/// which replaces the base map, or the base map.
fn looked_in(profile: Option<&str>) -> String {
    match profile {
        Some(name) => format!(
            "{} only (a selected profile reads its credentials from nothing else)",
            EnvValueSource::SettingsProfile(name.to_string())
        ),
        None => format!(
            "the process environment and {}",
            EnvValueSource::SettingsEnv
        ),
    }
}

/// Names the process-environment variables a selected profile ignored, and
/// where to put them instead; empty when there are none.
fn ignored_note(ignored: &[String], profile: Option<&str>) -> String {
    let (Some(name), Some((last, rest))) = (profile, ignored.split_last()) else {
        return String::new();
    };
    let (list, verb, pronoun) = if rest.is_empty() {
        (last.clone(), "is", "it")
    } else {
        (format!("{} and {last}", rest.join(", ")), "are", "them")
    };
    format!(
        " {list} {verb} set in the process environment but ignored, because profile \
         '{}' is selected: put {pronoun} in that profile's env map (a token may use its \
         _FILE, _COMMAND or _ENV form there; an _ENV names a variable of your own, such as \
         WORK_ATLASSIAN_TOKEN, that holds it).",
        terminal::line(name)
    )
}

/// The `auth login` command that writes to the `env` map credentials are
/// read from.
fn login_command(profile: Option<&str>) -> String {
    match profile {
        Some(name) => format!("jiraiya {} auth login", profile_flag(name)),
        None => "jiraiya auth login".to_string(),
    }
}

/// `--profile NAME`, for a command a message tells the caller to run. A
/// profile name that is not a plain word is quoted for a POSIX shell and
/// attached with `=`, so one starting with `-` is not read as a flag.
pub(crate) fn profile_flag(name: &str) -> String {
    let plain = name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if plain {
        format!("--profile {name}")
    } else {
        format!(
            "--profile='{}'",
            terminal::line(name).replace('\'', r"'\''")
        )
    }
}

/// Shortens a response body for an error message.
///
/// An HTML page is named by its title and size, since its markup says nothing
/// more; any other body is quoted up to a bound.
pub(crate) fn summarize_body(body: &str) -> Cow<'_, str> {
    let text = body.trim();
    if text.is_empty() {
        return Cow::Borrowed("(empty response body)");
    }
    if is_html(text) {
        let size = body.len();
        return Cow::Owned(match html_title(text) {
            Some(title) => format!("an HTML page titled \"{title}\" ({size} bytes)"),
            None => format!("an HTML page ({size} bytes)"),
        });
    }
    match text.char_indices().nth(MAX_BODY_CHARS) {
        Some((end, _)) => Cow::Owned(format!(
            "{}... ({} bytes in total)",
            &text[..end],
            body.len()
        )),
        None => Cow::Borrowed(text),
    }
}

/// How to restore a trashed or archived page or blog post before writing
/// to it again: a trashed page with `confluence restore`, a trashed blog post
/// with `confluence blog restore`, and archived content in Confluence, as
/// Atlassian publishes no API that unarchives it.
fn restore_advice(content_type: ConfluenceContentType, id: &str, status: &str) -> String {
    if status == "archived" {
        return format!(
            "Restore the {} in Confluence (jiraiya cannot unarchive it)",
            content_type.noun()
        );
    }
    match content_type {
        ConfluenceContentType::Page => {
            format!(
                "Restore the page (`jiraiya confluence restore {id}`, MCP: `confluence_restore`, \
                 restores a trashed page)"
            )
        }
        ConfluenceContentType::BlogPost => format!(
            "Restore the blog post (`jiraiya confluence blog restore {id}`, MCP: \
             `confluence_blog_restore`, restores a trashed blog post)"
        ),
    }
}

/// Whether a response body is an HTML page.
fn is_html(body: &str) -> bool {
    let start = body.trim_start();
    ["<!doctype html", "<html", "<head", "<body"]
        .iter()
        .any(|tag| {
            start
                .get(..tag.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(tag))
        })
}

/// The text of an HTML page's `<title>`, on one line and bounded.
fn html_title(html: &str) -> Option<String> {
    // ASCII lowercasing keeps every byte offset.
    let lower = html.to_ascii_lowercase();
    let open = lower.find("<title")?;
    let start = open + lower[open..].find('>')? + 1;
    let end = start + lower[start..].find("</title")?;
    let words = html[start..end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let title = words
        .replace("&#39;", "'")
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    let title: String = title.chars().take(MAX_TITLE_CHARS).collect();
    (!title.is_empty()).then_some(title)
}

/// What to check after a failed request whose cause the response does not make
/// plain; empty otherwise.
/// Whether `body` is Atlassian Cloud's answer for an address that serves no
/// site, which comes as a 404 or a 503.
pub(crate) fn is_site_unavailable_page(body: &str) -> bool {
    body.contains("Site temporarily unavailable")
        || (is_html(body)
            && html_title(body).is_some_and(|title| title.contains("Page Unavailable")))
}

/// Whether a 404 `body` says that no Atlassian site or API answers at the
/// address, rather than that the item the request named does not exist:
/// Atlassian Cloud's page for an unknown site, another web page, or the REST
/// layer's answer for a path nothing serves.
pub(crate) fn is_no_api_page(body: &str) -> bool {
    is_site_unavailable_page(body) || is_html(body) || body.contains("null for uri:")
}

/// Whether a 404 `body` is Confluence's bare "Not Found", its answer to a read
/// with credentials it does not accept. A page that does not exist names its
/// ID instead ("Cannot find a page with id").
fn is_bare_confluence_not_found(body: &str) -> bool {
    body.contains("\"code\":\"NOT_FOUND\"") && body.contains("\"title\":\"Not Found\"")
}

/// Whether a failed request's `status` and `body` say that the item it named
/// does not exist: a 404 that is neither an answer for an address with no
/// Atlassian API nor Confluence's bare "Not Found", which credentials it does
/// not accept get too. The MCP resource reads use it.
#[cfg(any(feature = "mcp", test))]
pub(crate) fn is_missing_item(status: u16, body: &str) -> bool {
    status == 404 && !is_no_api_page(body) && !is_bare_confluence_not_found(body)
}

/// What to do about rejected credentials.
fn rejected_hint(oauth: bool) -> &'static str {
    if oauth {
        "The OAuth login may have been revoked or may no longer cover this site: run \
         `jiraiya login` again"
    } else {
        "Check ATLASSIAN_EMAIL and ATLASSIAN_API_TOKEN, or ATLASSIAN_PAT"
    }
}

fn failure_hint(status: u16, body: &str) -> &'static str {
    let unavailable = is_site_unavailable_page(body);
    match status {
        404 | 503 if unavailable => {
            "\nThe site was not found or is not available: check the instance URL"
        }
        // A web page, or the REST layer saying nothing serves the path.
        404 if is_no_api_page(body) => {
            "\nNo Atlassian API answered at this address: check the instance URL, and that the \
             site has this product"
        }
        404 if is_bare_confluence_not_found(body) => {
            "\nConfluence also answers this way when it does not accept the credentials: check \
             them with `jiraiya auth status --service confluence` (MCP: \
             `atlassian_auth_status` shows only which are configured, not whether Confluence \
             accepts them)"
        }
        401 => "\nCheck the credentials, and that the account has access to this product",
        // Confluence's answers to credentials it does not accept.
        403 if body.contains("cannot access Confluence")
            || body.contains("not permitted to use Confluence") =>
        {
            "\nCheck the credentials, and that the account has access to Confluence on this site"
        }
        _ => "",
    }
}

fn format_diagnosis(diagnosis: &AdfSchemaViolation, hint: Option<&str>) -> String {
    let header = "Confluence API returned HTTP 500 (Internal Server Error)";
    let diag_line = match diagnosis {
        AdfSchemaViolation::DisallowedChild {
            child_type,
            parent_type,
            ..
        } => format!(
            "Diagnosis: the submitted ADF contains `{child_type}` nested inside `{parent_type}` \
             (not allowed by Confluence's content model)."
        ),
        AdfSchemaViolation::Arity { .. } => {
            format!("Diagnosis: the submitted ADF has an arity violation — {diagnosis}.")
        }
        AdfSchemaViolation::MissingText { .. } => {
            "Diagnosis: the submitted ADF has a `text` node with no `text`.".to_string()
        }
        AdfSchemaViolation::MissingAttr {
            node_type,
            attr_name,
            ..
        } => format!(
            "Diagnosis: the submitted ADF's `{node_type}` is missing required attribute `{attr_name}`."
        ),
        AdfSchemaViolation::InvalidAttr {
            node_type,
            attr_name,
            problem,
            ..
        } => format!(
            "Diagnosis: the submitted ADF's `{node_type}.{attr_name}` is invalid — {problem}."
        ),
        AdfSchemaViolation::DisallowedMark {
            mark_type,
            parent_type,
            ..
        } => format!(
            "Diagnosis: the submitted ADF carries a `{mark_type}` mark on `{parent_type}` which is not permitted in that context."
        ),
        AdfSchemaViolation::InvalidMarkAttr {
            mark_type,
            attr_name,
            problem,
            ..
        } => format!(
            "Diagnosis: the submitted ADF's `{mark_type}` mark has invalid `{attr_name}` — {problem}."
        ),
        AdfSchemaViolation::ForbiddenMarkCombination {
            mark_type,
            conflicts_with,
            ..
        } => format!(
            "Diagnosis: the submitted ADF combines the `{mark_type}` and `{conflicts_with}` marks on one node, which ADF does not allow."
        ),
        AdfSchemaViolation::RepeatedMark { mark_type, .. } => format!(
            "Diagnosis: the submitted ADF carries the `{mark_type}` mark more than once on one node."
        ),
    };
    let mut out = format!("{header}\n{diag_line}");
    if let Some(hint) = hint {
        out.push_str("\nHint: ");
        out.push_str(hint);
    }
    out
}

fn format_jira_adf_field_required(fields: &[String], original_message: &str) -> String {
    let header = match fields {
        [] => "JIRA fields require rich-text content in ADF format.".to_string(),
        [one] => format!("Field `{one}` requires rich-text content in ADF format."),
        many => {
            let joined = many
                .iter()
                .map(|f| format!("`{f}`"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("Fields {joined} require rich-text content in ADF format.")
        }
    };
    let hint = "\n\nTo fix: pass the value as a JFM markdown string \
                (it will be auto-converted to ADF), or pass a raw ADF \
                document object. See `jiraiya://specs/jfm` for JFM syntax.";
    let original = if original_message.is_empty() {
        String::new()
    } else {
        format!("\n\nOriginal API error: \"{original_message}\"")
    };
    format!("{header}{hint}{original}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atlassian::adf_schema::Quantifier;

    #[test]
    fn an_unwritable_item_names_the_cli_command_and_the_mcp_tool_that_restore_it() {
        let message = |content_type| {
            AtlassianError::PageNotWritable {
                content_type,
                page_id: "777".to_string(),
                status: "trashed".to_string(),
            }
            .to_string()
        };
        assert_eq!(
            message(ConfluenceContentType::Page),
            "Page 777 is trashed, so nothing was written: only current and draft pages can be \
             written. Restore the page (`jiraiya confluence restore 777`, MCP: \
             `confluence_restore`, restores a trashed page), then read it again and reapply your \
             change"
        );
        assert_eq!(
            message(ConfluenceContentType::BlogPost),
            "Blog post 777 is trashed, so nothing was written: only current and draft blog \
             posts can be written. Restore the blog post (`jiraiya confluence blog restore 777`, \
             MCP: `confluence_blog_restore`, restores a trashed blog post), then read it again \
             and reapply your change"
        );
    }

    #[test]
    fn an_archived_item_is_restored_in_confluence() {
        for (content_type, noun) in [
            (ConfluenceContentType::Page, "page"),
            (ConfluenceContentType::BlogPost, "blog post"),
        ] {
            let message = AtlassianError::PageNotWritable {
                content_type,
                page_id: "777".to_string(),
                status: "archived".to_string(),
            }
            .to_string();
            assert!(
                message.ends_with(&format!(
                    "Restore the {noun} in Confluence (jiraiya cannot unarchive it), then read it \
                     again and reapply your change"
                )),
                "{message}"
            );
            assert!(!message.contains("confluence restore"), "{message}");
        }
    }

    #[test]
    fn subtask_delete_hint_explains_a_400() {
        let err = anyhow::Error::from(AtlassianError::ApiRequestFailed {
            status: 400,
            body: "An issue cannot be deleted if it has one or more subtasks.".to_string(),
        });
        let msg = format!(
            "{:#}",
            with_subtask_delete_hint(err, "PROJ-1", "--delete-subtasks")
        );
        assert!(msg.starts_with(
            "Jira refused to delete PROJ-1. If it has sub-tasks, pass --delete-subtasks"
        ));
        assert!(msg.contains("HTTP 400"));
    }

    #[test]
    fn subtask_delete_hint_leaves_other_errors_alone() {
        let err = anyhow::Error::from(AtlassianError::ApiRequestFailed {
            status: 403,
            body: "Forbidden".to_string(),
        });
        let msg = format!(
            "{:#}",
            with_subtask_delete_hint(err, "PROJ-1", "--delete-subtasks")
        );
        assert!(!msg.contains("sub-tasks"));
        let other = with_subtask_delete_hint(anyhow::anyhow!("boom"), "PROJ-1", "x");
        assert_eq!(other.to_string(), "boom");
    }

    fn failed(status: u16, body: &str) -> String {
        AtlassianError::ApiRequestFailed {
            status,
            body: body.to_string(),
        }
        .to_string()
    }

    #[test]
    fn an_html_error_page_is_named_by_its_title_and_size() {
        let page = format!(
            "    \n<!DOCTYPE html><html><head><title>\n  Oops, you&#39;ve found a dead link. - JIRA\n</title></head><body>{}</body></html>",
            "<div></div>".repeat(5000)
        );
        assert_eq!(
            failed(403, &page),
            format!(
                "Atlassian API request failed: HTTP 403: an HTML page titled \"Oops, you've \
                 found a dead link. - JIRA\" ({} bytes)",
                page.len()
            )
        );
    }

    #[test]
    fn an_html_page_without_a_title_is_named_by_its_size() {
        for page in [
            "<html><body>x</body></html>",
            "<HTML><title></title></HTML>",
        ] {
            assert_eq!(
                summarize_body(page),
                format!("an HTML page ({} bytes)", page.len())
            );
        }
        let long = format!("<html><title>{}</title></html>", "t".repeat(1000));
        assert!(summarize_body(&long).len() < 300);
    }

    #[test]
    fn a_long_body_is_cut_at_a_character_boundary() {
        let body = "é".repeat(MAX_BODY_CHARS + 1);
        assert_eq!(
            summarize_body(&body),
            format!(
                "{}... ({} bytes in total)",
                "é".repeat(MAX_BODY_CHARS),
                body.len()
            )
        );
        let fits = "é".repeat(MAX_BODY_CHARS);
        assert_eq!(summarize_body(&fits), fits);
    }

    #[test]
    fn a_short_body_is_quoted_and_an_empty_one_named() {
        assert_eq!(
            failed(400, " {\"errorMessages\":[\"bad\"]}\n"),
            "Atlassian API request failed: HTTP 400: {\"errorMessages\":[\"bad\"]}"
        );
        assert_eq!(summarize_body("  \n"), "(empty response body)");
        // Text that only mentions markup is not a page.
        assert_eq!(summarize_body("expected <html>"), "expected <html>");
    }

    #[test]
    fn an_unavailable_site_says_to_check_the_address() {
        for body in [
            r#"{"errorMessage": "Site temporarily unavailable", "errorCode": "OTHER"}"#,
            "<!DOCTYPE html><html><head><title>Atlassian Cloud Notifications - Page Unavailable</title></head></html>",
        ] {
            let message = failed(404, body);
            assert!(
                message.ends_with(
                    "\nThe site was not found or is not available: check the instance URL"
                ),
                "{message}"
            );
        }
    }

    #[test]
    fn a_missing_api_and_a_refused_login_say_what_to_check() {
        let missing = failed(404, "<html><title>Not found</title></html>");
        assert!(
            missing.contains("No Atlassian API answered at this address"),
            "{missing}"
        );
        let refused = failed(401, "Client must be authenticated to access this resource.");
        assert!(refused.contains("Check the credentials"), "{refused}");
        for body in [
            r#"{"statusCode":403,"message":"Request rejected because caller cannot access Confluence"}"#,
            r#"{"message":"Current user not permitted to use Confluence","statusCode":403}"#,
        ] {
            let refused = failed(403, body);
            assert!(refused.contains("access to Confluence"), "{refused}");
        }
        assert_eq!(failed(403, "no permission").lines().count(), 1);
        let unserved = failed(
            404,
            r#"{"message":"null for uri: https://x","status-code":404}"#,
        );
        assert!(unserved.contains("No Atlassian API answered"), "{unserved}");
        // A resource that does not exist needs no advice.
        assert_eq!(
            failed(404, "{\"errorMessages\":[\"Issue does not exist\"]}")
                .lines()
                .count(),
            1
        );
    }

    #[test]
    fn only_a_404_naming_the_item_is_a_missing_item() {
        for body in [
            r#"{"errorMessages":["Issue does not exist or you do not have permission to see it."]}"#,
            r#"{"errors":[{"status":404,"code":"NOT_FOUND","title":"Cannot find a page with id [1]","detail":null}]}"#,
            "not found",
            "",
        ] {
            assert!(is_missing_item(404, body), "{body}");
        }
        for body in [
            "<!DOCTYPE html><html><title>Page Unavailable</title></html>",
            "Site temporarily unavailable",
            "<html><title>Not found</title></html>",
            r#"{"message":"null for uri: https://x","status-code":404}"#,
            // Confluence's answer to credentials it does not accept.
            r#"{"errors":[{"status":404,"code":"NOT_FOUND","title":"Not Found","detail":null}]}"#,
        ] {
            assert!(!is_missing_item(404, body), "{body}");
        }
        assert!(!is_missing_item(410, "gone"));
        assert!(!is_missing_item(401, "not found"));
    }

    #[test]
    fn a_confluence_404_without_a_page_id_points_at_the_credentials() {
        // Issue #88: with rejected credentials Confluence answers a page read
        // with a bare 404, which read like a missing page.
        let rejected = failed(
            404,
            r#"{"errors":[{"status":404,"code":"NOT_FOUND","title":"Not Found","detail":null}]}"#,
        );
        assert!(
            rejected.ends_with(
                "\nConfluence also answers this way when it does not accept the credentials: \
                 check them with `jiraiya auth status --service confluence` (MCP: \
                 `atlassian_auth_status` shows only which are configured, not whether \
                 Confluence accepts them)"
            ),
            "{rejected}"
        );
        let missing = failed(
            404,
            r#"{"errors":[{"status":404,"code":"NOT_FOUND","title":"Cannot find a page with id [1]","detail":null}]}"#,
        );
        assert!(!missing.contains("auth status"), "{missing}");
    }

    #[test]
    fn credentials_not_found_display() {
        let err = AtlassianError::CredentialsNotFound {
            missing: vec!["ATLASSIAN_INSTANCE_URL".into(), "ATLASSIAN_EMAIL".into()],
            profile: None,
            nothing_set: true,
            ignored: Vec::new(),
        };
        assert_eq!(
            err.to_string(),
            "Atlassian credentials not configured. Missing: ATLASSIAN_INSTANCE_URL; \
             ATLASSIAN_EMAIL. Looked in the process environment and the env map in \
             $HOME/.jiraiya/settings.json. Run `jiraiya auth login`"
        );

        let err = AtlassianError::CredentialsNotFound {
            missing: vec!["ATLASSIAN_EMAIL".into()],
            profile: Some("work".into()),
            nothing_set: false,
            ignored: Vec::new(),
        };
        assert_eq!(
            err.to_string(),
            "Atlassian credentials are incomplete. Missing: ATLASSIAN_EMAIL. Looked in the \
             profile 'work' env map in $HOME/.jiraiya/settings.json only (a selected \
             profile reads its credentials from nothing else). Run \
             `jiraiya --profile work auth login`"
        );

        // A variable the profile ignores is named, with where it belongs.
        let ignored = |names: &[&str]| AtlassianError::CredentialsNotFound {
            missing: vec!["ATLASSIAN_API_TOKEN".into()],
            profile: Some("work".into()),
            nothing_set: false,
            ignored: names.iter().map(|n| (*n).to_string()).collect(),
        };
        assert_eq!(
            ignored(&["ATLASSIAN_API_TOKEN"]).to_string(),
            "Atlassian credentials are incomplete. Missing: ATLASSIAN_API_TOKEN. Looked in \
             the profile 'work' env map in $HOME/.jiraiya/settings.json only (a selected \
             profile reads its credentials from nothing else). ATLASSIAN_API_TOKEN is set \
             in the process environment but ignored, because profile 'work' is selected: \
             put it in that profile's env map (a token may use its _FILE, _COMMAND or _ENV \
             form there; an _ENV names a variable of your own, such as WORK_ATLASSIAN_TOKEN, \
             that holds it). Run `jiraiya --profile work auth login`"
        );
        let msg = ignored(&["ATLASSIAN_EMAIL", "ATLASSIAN_API_TOKEN", "ATLASSIAN_PAT"]).to_string();
        assert!(
            msg.contains(
                " ATLASSIAN_EMAIL, ATLASSIAN_API_TOKEN and ATLASSIAN_PAT are set in the process \
                 environment but ignored, because profile 'work' is selected: put them in"
            ),
            "{msg}"
        );
        // Without a profile nothing is ignored, so nothing is named.
        assert_eq!(ignored_note(&["X".to_string()], None), "");
    }

    #[test]
    fn login_command_quotes_a_profile_name_that_is_not_a_plain_word() {
        assert_eq!(login_command(None), "jiraiya auth login");
        assert_eq!(
            login_command(Some("dc-2.prod_eu")),
            "jiraiya --profile dc-2.prod_eu auth login"
        );
        assert_eq!(
            login_command(Some("my team's")),
            r"jiraiya --profile='my team'\''s' auth login"
        );
        assert_eq!(
            login_command(Some("-staging")),
            "jiraiya --profile='-staging' auth login"
        );
        assert_eq!(login_command(Some("")), "jiraiya --profile='' auth login");
    }

    #[test]
    fn api_request_failed_display() {
        let err = AtlassianError::ApiRequestFailed {
            status: 404,
            body: "Not Found".to_string(),
        };
        let msg = err.to_string();
        assert!(msg.contains("404"));
        assert!(msg.contains("Not Found"));
    }

    #[test]
    fn invalid_document_display() {
        let err = AtlassianError::InvalidDocument("bad format".to_string());
        assert!(err.to_string().contains("bad format"));
    }

    #[test]
    fn conversion_error_display() {
        let err = AtlassianError::ConversionError("oops".to_string());
        assert!(err.to_string().contains("oops"));
    }

    #[test]
    fn api_request_failed_with_diagnosis_display_with_hint() {
        let err = AtlassianError::ApiRequestFailedWithDiagnosis {
            body: "{}".to_string(),
            diagnosis: AdfSchemaViolation::DisallowedChild {
                child_type: "expand".to_string(),
                parent_type: "panel".to_string(),
                path: vec![0, 0],
            },
            hint: Some(
                "invert the nesting (panel inside expand) or make them siblings".to_string(),
            ),
        };
        let msg = err.to_string();
        assert!(msg.contains("Confluence API returned HTTP 500 (Internal Server Error)"));
        assert!(msg.contains("Diagnosis:"));
        assert!(msg.contains("`expand`"));
        assert!(msg.contains("`panel`"));
        assert!(msg.contains("Hint: invert the nesting"));
    }

    #[test]
    fn api_request_failed_with_diagnosis_display_without_hint() {
        let err = AtlassianError::ApiRequestFailedWithDiagnosis {
            body: String::new(),
            diagnosis: AdfSchemaViolation::DisallowedChild {
                child_type: "table".to_string(),
                parent_type: "nestedExpand".to_string(),
                path: vec![1],
            },
            hint: None,
        };
        let msg = err.to_string();
        assert!(msg.contains("`table`"));
        assert!(msg.contains("`nestedExpand`"));
        assert!(!msg.contains("Hint:"));
    }

    #[test]
    fn invalid_adf_nesting_display_includes_violations() {
        let err = AtlassianError::InvalidAdfNesting(AdfValidationError::new(vec![
            AdfSchemaViolation::DisallowedChild {
                parent_type: "panel".to_string(),
                child_type: "expand".to_string(),
                path: vec![0, 0],
            },
        ]));
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF nesting"));
        assert!(msg.contains("`expand` cannot be a child of `panel`"));
        assert!(msg.contains("hint: invert the nesting"));
    }

    #[test]
    fn api_request_failed_with_diagnosis_display_for_arity() {
        let err = AtlassianError::ApiRequestFailedWithDiagnosis {
            body: String::new(),
            diagnosis: AdfSchemaViolation::Arity {
                parent_type: "bulletList".to_string(),
                atoms: vec!["listItem"],
                expected: Quantifier::OneOrMore,
                actual: 0,
                path: vec![1],
            },
            hint: Some("a list must contain at least one item".to_string()),
        };
        let msg = err.to_string();
        assert!(msg.contains("Confluence API returned HTTP 500 (Internal Server Error)"));
        assert!(msg.contains("arity violation"), "got: {msg}");
        assert!(msg.contains("'bulletList'"), "got: {msg}");
        assert!(msg.contains("at least one"), "got: {msg}");
        assert!(msg.contains("Hint: a list must contain"), "got: {msg}");
    }

    #[test]
    fn api_request_failed_with_diagnosis_display_for_missing_attr() {
        let err = AtlassianError::ApiRequestFailedWithDiagnosis {
            body: String::new(),
            diagnosis: AdfSchemaViolation::MissingAttr {
                node_type: "panel".to_string(),
                attr_name: "panelType".to_string(),
                path: vec![0],
            },
            hint: None,
        };
        let msg = err.to_string();
        assert!(msg.contains("`panel`"), "got: {msg}");
        assert!(msg.contains("missing required attribute"), "got: {msg}");
        assert!(msg.contains("`panelType`"), "got: {msg}");
    }

    #[test]
    fn api_request_failed_with_diagnosis_display_for_missing_text() {
        let diagnosis = AdfSchemaViolation::MissingText { path: vec![0, 0] };
        let err = AtlassianError::ApiRequestFailedWithDiagnosis {
            body: String::new(),
            hint: crate::atlassian::adf_hints::hint_for(&diagnosis).map(str::to_string),
            diagnosis,
        };
        let msg = err.to_string();
        assert!(msg.contains("a `text` node with no `text`"), "got: {msg}");
        assert!(msg.contains("Hint: give the node its `text`"), "got: {msg}");
    }

    #[test]
    fn api_request_failed_with_diagnosis_display_for_invalid_attr() {
        use crate::atlassian::adf_attr_schema::AttrProblem;
        let err = AtlassianError::ApiRequestFailedWithDiagnosis {
            body: String::new(),
            diagnosis: AdfSchemaViolation::InvalidAttr {
                node_type: "heading".to_string(),
                attr_name: "level".to_string(),
                problem: AttrProblem::OutOfRange {
                    lo: 1,
                    hi: 6,
                    actual: 7,
                },
                path: vec![0],
            },
            hint: None,
        };
        let msg = err.to_string();
        assert!(msg.contains("`heading.level`"), "got: {msg}");
        assert!(msg.contains("invalid"), "got: {msg}");
        assert!(msg.contains("[1, 6]"), "got: {msg}");
    }

    #[test]
    fn api_request_failed_with_diagnosis_display_for_disallowed_mark() {
        let err = AtlassianError::ApiRequestFailedWithDiagnosis {
            body: String::new(),
            diagnosis: AdfSchemaViolation::DisallowedMark {
                mark_type: "strong".to_string(),
                parent_type: "mention".to_string(),
                inline_index: Some(0),
                path: vec![0],
            },
            hint: None,
        };
        let msg = err.to_string();
        assert!(msg.contains("`strong` mark"), "got: {msg}");
        assert!(msg.contains("`mention`"), "got: {msg}");
        assert!(msg.contains("not permitted"), "got: {msg}");
    }

    #[test]
    fn api_request_failed_with_diagnosis_display_for_invalid_mark_attr() {
        use crate::atlassian::adf_attr_schema::AttrProblem;
        let err = AtlassianError::ApiRequestFailedWithDiagnosis {
            body: String::new(),
            diagnosis: AdfSchemaViolation::InvalidMarkAttr {
                mark_type: "link".to_string(),
                attr_name: "href".to_string(),
                problem: AttrProblem::BadFormat {
                    reason: "not a valid URL",
                },
                inline_index: Some(0),
                path: vec![0],
            },
            hint: None,
        };
        let msg = err.to_string();
        assert!(msg.contains("`link` mark"), "got: {msg}");
        assert!(msg.contains("`href`"), "got: {msg}");
        assert!(msg.contains("not a valid URL"), "got: {msg}");
    }

    #[test]
    fn api_request_failed_with_diagnosis_display_for_forbidden_mark_combination() {
        let err = AtlassianError::ApiRequestFailedWithDiagnosis {
            body: String::new(),
            diagnosis: AdfSchemaViolation::ForbiddenMarkCombination {
                mark_type: "strong".to_string(),
                conflicts_with: "code".to_string(),
                parent_type: "paragraph".to_string(),
                inline_index: Some(0),
                path: vec![0, 0],
            },
            hint: None,
        };
        let msg = err.to_string();
        assert!(msg.contains("`strong`"), "got: {msg}");
        assert!(msg.contains("`code`"), "got: {msg}");
        assert!(msg.contains("does not allow"), "got: {msg}");
    }

    #[test]
    fn api_request_failed_with_diagnosis_display_for_repeated_mark() {
        let err = AtlassianError::ApiRequestFailedWithDiagnosis {
            body: String::new(),
            diagnosis: AdfSchemaViolation::RepeatedMark {
                mark_type: "alignment".to_string(),
                parent_type: "paragraph".to_string(),
                inline_index: None,
                path: vec![0],
            },
            hint: None,
        };
        let msg = err.to_string();
        assert!(
            msg.contains("carries the `alignment` mark more than once on one node"),
            "got: {msg}"
        );
    }

    #[test]
    fn jira_adf_field_required_display_single_field() {
        let err = AtlassianError::JiraAdfFieldRequired {
            fields: vec!["customfield_10088".to_string()],
            original_message:
                "Operation value must be an Atlassian Document (see the Atlassian Document Format)"
                    .to_string(),
            body: "{}".to_string(),
        };
        let msg = err.to_string();
        assert!(msg.contains("Field `customfield_10088`"), "got: {msg}");
        assert!(
            msg.contains("requires rich-text content in ADF format"),
            "got: {msg}"
        );
        assert!(msg.contains("To fix:"), "got: {msg}");
        assert!(msg.contains("JFM markdown"), "got: {msg}");
        assert!(msg.contains("jiraiya://specs/jfm"), "got: {msg}");
        assert!(msg.contains("Original API error:"), "got: {msg}");
        assert!(
            msg.contains("Operation value must be an Atlassian Document"),
            "got: {msg}"
        );
    }

    #[test]
    fn jira_adf_field_required_display_multiple_fields() {
        let err = AtlassianError::JiraAdfFieldRequired {
            fields: vec![
                "customfield_10088".to_string(),
                "customfield_42000".to_string(),
            ],
            original_message: "Operation value must be an Atlassian Document".to_string(),
            body: String::new(),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("Fields `customfield_10088`, `customfield_42000`"),
            "got: {msg}"
        );
        assert!(msg.contains("require rich-text content"), "got: {msg}");
    }

    #[test]
    fn jira_adf_field_required_display_no_fields_uses_generic_header() {
        // The `jira_write_error` helper never constructs the variant with an
        // empty `fields` vec, but the defensive `[]` arm of the formatter is
        // public surface — direct construction must still render sensibly.
        let err = AtlassianError::JiraAdfFieldRequired {
            fields: vec![],
            original_message: "Operation value must be an Atlassian Document".to_string(),
            body: String::new(),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("JIRA fields require rich-text content in ADF format."),
            "got: {msg}"
        );
        assert!(!msg.contains("Field `"), "got: {msg}");
    }

    #[test]
    fn jira_adf_field_required_display_omits_original_when_empty() {
        let err = AtlassianError::JiraAdfFieldRequired {
            fields: vec!["customfield_10088".to_string()],
            original_message: String::new(),
            body: String::new(),
        };
        let msg = err.to_string();
        assert!(!msg.contains("Original API error:"), "got: {msg}");
    }
}
