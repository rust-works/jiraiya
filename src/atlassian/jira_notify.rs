//! Jira issue notifications: the email Jira sends when an issue is shared.
//!
//! `POST /rest/api/3/issue/{key}/notify` emails the issue's reporter,
//! assignee, watchers or voters, and named users and groups, without adding
//! anything to the issue. Jira queues the email and answers 204 with no body,
//! so there is no delivery result, and it skips recipients who may not see
//! the issue.
//!
//! The body is JFM. It is sent twice, both rendered from the ADF that JFM
//! converts to: as a plain-text body ([`adf_to_text`]) and as an HTML body
//! ([`adf_to_html`]), so a body that would not convert is refused before
//! anything is sent.
//!
//! Server and Data Center serve the same call at `/rest/api/2` with the same
//! body, except that they name users by user name (`{"name": ...}`) rather
//! than account ID (see [`crate::atlassian::jira_deployment`]).

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use crate::atlassian::adf::{AdfDocument, AdfMark, AdfNode};
use crate::atlassian::adf_validated::markdown_to_validated_adf;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::convert::epoch_ms_to_iso_date;
use crate::atlassian::document::markdown_body;
use crate::atlassian::error::AtlassianError;
use crate::atlassian::jira_deployment::JiraUserId;
use crate::atlassian::request_url::path_segment;
use crate::atlassian::unconfirmed_create::Create;

/// What Jira says about every notification, for the reply.
pub const NOTIFY_NOTE: &str = "Jira queues the email and reports no delivery result, and it \
                               skips recipients who may not see the issue.";

/// The people an issue names, who can be notified as a group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, schemars::JsonSchema, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum NotifyRole {
    /// The issue's reporter.
    Reporter,
    /// The issue's assignee.
    Assignee,
    /// The issue's watchers.
    Watchers,
    /// The users who voted for the issue.
    Voters,
}

/// Who a notification goes to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotifyRecipients {
    /// The issue's reporter.
    pub reporter: bool,
    /// The issue's assignee.
    pub assignee: bool,
    /// The issue's watchers.
    pub watchers: bool,
    /// The issue's voters.
    pub voters: bool,
    /// Users, by account ID, or by user name on Server and Data Center.
    pub users: Vec<String>,
    /// Groups, by name.
    pub groups: Vec<String>,
}

impl NotifyRecipients {
    /// The recipients `roles`, `users` and `groups` name. Users and groups
    /// are trimmed, empty ones dropped, and each kept once.
    #[must_use]
    pub fn new(roles: &[NotifyRole], users: &[String], groups: &[String]) -> Self {
        Self {
            reporter: roles.contains(&NotifyRole::Reporter),
            assignee: roles.contains(&NotifyRole::Assignee),
            watchers: roles.contains(&NotifyRole::Watchers),
            voters: roles.contains(&NotifyRole::Voters),
            users: distinct(users),
            groups: distinct(groups),
        }
    }

    /// Whether nobody is named.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        !(self.reporter || self.assignee || self.watchers || self.voters)
            && self.users.is_empty()
            && self.groups.is_empty()
    }

    /// The recipients in words, such as `the reporter, 2 users and 1 group`.
    #[must_use]
    pub fn describe(&self) -> String {
        let mut parts: Vec<String> = [
            (self.reporter, "the reporter"),
            (self.assignee, "the assignee"),
            (self.watchers, "the watchers"),
            (self.voters, "the voters"),
        ]
        .iter()
        .filter(|(named, _)| *named)
        .map(|(_, part)| (*part).to_string())
        .collect();
        for (count, noun) in [(self.users.len(), "user"), (self.groups.len(), "group")] {
            match count {
                0 => {}
                1 => parts.push(format!("1 {noun}")),
                n => parts.push(format!("{n} {noun}s")),
            }
        }
        match parts.split_last() {
            None => "nobody".to_string(),
            Some((last, [])) => last.clone(),
            Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
        }
    }

    /// The request's `to` object, naming only what is set, and each user as
    /// `users` says the site does.
    fn to_json(&self, users: JiraUserId) -> serde_json::Value {
        let mut to = serde_json::Map::new();
        for (named, key) in [
            (self.reporter, "reporter"),
            (self.assignee, "assignee"),
            (self.watchers, "watchers"),
            (self.voters, "voters"),
        ] {
            if named {
                to.insert(key.to_string(), serde_json::Value::Bool(true));
            }
        }
        if !self.users.is_empty() {
            let key = match users {
                JiraUserId::AccountId => "accountId",
                JiraUserId::UserName => "name",
            };
            let users = self
                .users
                .iter()
                .map(|id| serde_json::json!({ key: id }))
                .collect();
            to.insert("users".to_string(), serde_json::Value::Array(users));
        }
        if !self.groups.is_empty() {
            let groups = self
                .groups
                .iter()
                .map(|name| serde_json::json!({ "name": name }))
                .collect();
            to.insert("groups".to_string(), serde_json::Value::Array(groups));
        }
        serde_json::Value::Object(to)
    }
}

/// Each value of `values`, trimmed, without empty ones, once.
fn distinct(values: &[String]) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for value in values {
        let value = value.trim();
        if !value.is_empty() && !kept.iter().any(|k| k == value) {
            kept.push(value.to_string());
        }
    }
    kept
}

/// A notification about an issue, ready to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JiraNotification {
    /// The email's subject.
    pub subject: String,
    /// The body as plain text, rendered from the JFM.
    pub text_body: Option<String>,
    /// The body as HTML, rendered from the JFM.
    pub html_body: Option<String>,
    /// Who it goes to.
    pub to: NotifyRecipients,
}

impl JiraNotification {
    /// A notification with `subject` and the JFM `body`, to `to`.
    ///
    /// # Errors
    ///
    /// When the subject is empty, nobody is named, or the body is not valid
    /// JFM. An empty body is no body: the email then carries only the
    /// subject.
    pub fn from_jfm(subject: &str, body: &str, to: NotifyRecipients) -> Result<Self> {
        let subject = subject.trim();
        if subject.is_empty() {
            bail!("A notification needs a subject");
        }
        if to.is_empty() {
            bail!(
                "A notification needs at least one recipient: the reporter, assignee, watchers \
                 or voters, a user (by account ID) or a group"
            );
        }
        let body = markdown_body(body)?;
        // A blank line after the frontmatter is layout, not text.
        let body = body.trim_start_matches(['\n', '\r']).trim_end();
        let (text_body, html_body) = if body.trim().is_empty() {
            (None, None)
        } else {
            let adf = markdown_to_validated_adf(body)?;
            let text = adf_to_text(&adf);
            (
                Some(text).filter(|text| !text.is_empty()),
                Some(adf_to_html(&adf)),
            )
        };
        Ok(Self {
            subject: subject.to_string(),
            text_body,
            html_body,
            to,
        })
    }

    /// The request body Jira Cloud takes.
    #[must_use]
    pub fn body(&self) -> serde_json::Value {
        self.body_for(JiraUserId::AccountId)
    }

    /// The request body for a site that names users as `users` says.
    pub(crate) fn body_for(&self, users: JiraUserId) -> serde_json::Value {
        let mut body = serde_json::json!({ "subject": self.subject });
        if let Some(text) = &self.text_body {
            body["textBody"] = serde_json::Value::String(text.clone());
        }
        if let Some(html) = &self.html_body {
            body["htmlBody"] = serde_json::Value::String(html.clone());
        }
        body["to"] = self.to.to_json(users);
        body
    }
}

impl AtlassianClient {
    /// The path, relative to the instance, that `notification` about `key`
    /// is posted to.
    ///
    /// # Errors
    ///
    /// When the key is empty, or on Jira Cloud a user is not an account ID.
    pub fn notify_issue_path(&self, key: &str, notification: &JiraNotification) -> Result<String> {
        let key = path_segment("issue key", key)?;
        for id in &notification.to.users {
            self.require_account_id("The user", id)?;
        }
        Ok(self.jira_api_path(&format!("issue/{key}/notify")))
    }

    /// Sends `notification` about `key`. Jira queues the email and gives no
    /// delivery result.
    ///
    /// # Errors
    ///
    /// When [`Self::notify_issue_path`] refuses the notification, or Jira
    /// does (an unknown issue, user or group, or no recipients). A failure
    /// that may have left the email queued says so.
    pub async fn notify_issue(&self, key: &str, notification: &JiraNotification) -> Result<()> {
        let url = format!(
            "{}{}",
            self.instance_url(),
            self.notify_issue_path(key, notification)?
        );
        // Jira keeps no record of a notification, so only a recipient can
        // tell whether it went.
        let unconfirmed = Create::new(
            format!("The notification about {key} may have been sent"),
            "with one of its recipients whether the email arrived, allowing time for Jira's \
             mail queue: Jira adds nothing to the issue and leaves you out of your own \
             notification, so jiraiya cannot look it up",
        );
        let response = self
            .post_create(
                &url,
                &notification.body_for(self.jira_user_id()),
                &unconfirmed,
            )
            .await?;
        Self::ensure_created(response, &unconfirmed)
            .await
            .map_err(with_no_recipients_hint)?;
        Ok(())
    }
}

/// Jira's answer when, once it has left out the sender and the roles the
/// issue has nobody in, no recipient remains.
const NO_RECIPIENTS: &str = "No recipients were defined for notification.";

/// Explains Jira's "no recipients" refusal, whose own message does not say
/// why; other errors are returned unchanged.
fn with_no_recipients_hint(err: anyhow::Error) -> anyhow::Error {
    let no_recipients = matches!(
        err.downcast_ref::<AtlassianError>(),
        Some(AtlassianError::ApiRequestFailed { status: 400, body }) if body.contains(NO_RECIPIENTS)
    );
    if no_recipients {
        err.context(
            "Jira found nobody to notify. It leaves the sender out, so a notification to \
             yourself alone has no recipients, and neither has one to a role the issue has \
             nobody in (such as `assignee` on an unassigned issue)",
        )
    } else {
        err
    }
}

/// What a sent (or, for a dry run, unsent) notification reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NotifySent {
    /// Always `ok`.
    pub status: &'static str,
    /// The issue.
    pub key: String,
    /// Who it went to, in words.
    pub to: String,
    /// What Jira does with it.
    pub note: &'static str,
}

impl NotifySent {
    /// The report for `notification` about `key`.
    #[must_use]
    pub fn new(key: &str, notification: &JiraNotification) -> Self {
        Self {
            status: "ok",
            key: key.to_string(),
            to: notification.to.describe(),
            note: NOTIFY_NOTE,
        }
    }
}

/// Renders an ADF document as HTML for an email body.
///
/// Block and inline structure (paragraphs, headings, lists, quotes, code,
/// tables, rules, line breaks) and the common marks become their HTML
/// elements. A node with no HTML form is rendered through its text and its
/// children, so what was written is kept even where its form is lost. Media,
/// which an email cannot show, is left out, but for an image given by URL,
/// which is linked. All text and attributes are escaped, and a link keeps its
/// target only when it is `http`, `https` or `mailto`.
#[must_use]
pub fn adf_to_html(doc: &AdfDocument) -> String {
    let mut out = String::new();
    for node in &doc.content {
        render_node(node, &mut out);
    }
    out
}

/// Renders an ADF document as plain text for an email body.
///
/// Blocks are separated by blank lines. Lists keep their bullets, numbers and
/// task boxes, quotes their `>`, and table cells are separated by `|`. A
/// mention, emoji, status, date or card is its text or URL, and a link to an
/// `http`, `https` or `mailto` URL is followed by it. Other formatting is
/// left out, and so is media, which an email cannot show, but for the URL of
/// an image given by one.
#[must_use]
pub fn adf_to_text(doc: &AdfDocument) -> String {
    blocks_text(&doc.content, "\n\n")
}

/// The blocks among `nodes` that have text, joined by `separator`.
fn blocks_text(nodes: &[AdfNode], separator: &str) -> String {
    nodes
        .iter()
        .map(block_text)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(separator)
}

/// The text of one block.
fn block_text(node: &AdfNode) -> String {
    let children = node.content.as_deref().unwrap_or_default();
    match node.node_type.as_str() {
        "paragraph" | "heading" | "caption" => inline_text(children),
        "bulletList" | "decisionList" => list_text(children, |_| "- ".to_string()),
        "orderedList" => {
            let first = node
                .attrs
                .as_ref()
                .and_then(|a| a.get("order"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1);
            list_text(children, |index| {
                format!("{}. ", first.saturating_add(index))
            })
        }
        "taskList" => children
            .iter()
            .map(|item| {
                let marker = if attr(item, "state") == Some("DONE") {
                    "[x] "
                } else {
                    "[ ] "
                };
                match item.node_type.as_str() {
                    "taskItem" => hang(
                        marker,
                        &inline_text(item.content.as_deref().unwrap_or_default()),
                    ),
                    "blockTaskItem" => hang(
                        marker,
                        &blocks_text(item.content.as_deref().unwrap_or_default(), "\n"),
                    ),
                    // A list nested under the item before it.
                    _ => hang("  ", &block_text(item)),
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        "blockquote" => blocks_text(children, "\n\n")
            .split('\n')
            .map(|line| format!("> {line}").trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n"),
        "codeBlock" => children
            .iter()
            .filter_map(|child| child.text.as_deref())
            .collect(),
        "rule" => "---".to_string(),
        "table" => children
            .iter()
            .map(|row| {
                row.content
                    .iter()
                    .flatten()
                    .map(|cell| {
                        blocks_text(cell.content.as_deref().unwrap_or_default(), " ")
                            .replace('\n', " ")
                    })
                    .collect::<Vec<_>>()
                    .join(" | ")
            })
            .collect::<Vec<_>>()
            .join("\n"),
        "blockCard" | "embedCard" => card_url(node).unwrap_or_default().to_string(),
        "media" => match external_media(node) {
            Some((url, Some(alt))) => format!("{alt} ({url})"),
            Some((url, None)) => url.to_string(),
            None => String::new(),
        },
        _ if is_inline(node) => inline_text(std::slice::from_ref(node)),
        _ => {
            let title = attr(node, "title").unwrap_or_default();
            let body = if children.iter().all(is_inline) {
                let own = node.text.as_deref().unwrap_or_default();
                format!("{own}{}", inline_text(children))
            } else {
                blocks_text(children, "\n\n")
            };
            [title, body.as_str()]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n")
        }
    }
}

/// The items of a list, each after the marker `marker` gives for its place.
fn list_text(items: &[AdfNode], marker: impl Fn(u64) -> String) -> String {
    (0..)
        .zip(items)
        .map(|(index, item)| {
            let children = item.content.as_deref().unwrap_or_default();
            let body = if children.iter().all(is_inline) {
                inline_text(children)
            } else {
                blocks_text(children, "\n")
            };
            hang(&marker(index), &body)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `body` after `marker`, its further lines indented to match.
fn hang(marker: &str, body: &str) -> String {
    let indent = " ".repeat(marker.len());
    let mut lines = body.split('\n');
    let mut out = format!("{marker}{}", lines.next().unwrap_or_default());
    for line in lines {
        out.push('\n');
        if !line.is_empty() {
            out.push_str(&indent);
            out.push_str(line);
        }
    }
    out
}

/// Whether `node` is part of a line of text.
fn is_inline(node: &AdfNode) -> bool {
    matches!(
        node.node_type.as_str(),
        "text"
            | "hardBreak"
            | "mention"
            | "emoji"
            | "status"
            | "placeholder"
            | "date"
            | "inlineCard"
            | "inlineExtension"
            | "mediaInline"
    )
}

/// The text of a line made of the inline `nodes`. The target of a link follows
/// the last of the text nodes that share it, unless they are the target.
fn inline_text(nodes: &[AdfNode]) -> String {
    let mut out = String::new();
    let mut linked_from = 0;
    for (index, node) in nodes.iter().enumerate() {
        let href = link_href(node);
        if href.is_none() || index == 0 || link_href(&nodes[index - 1]) != href {
            linked_from = out.len();
        }
        match node.node_type.as_str() {
            "hardBreak" => out.push('\n'),
            "mention" => out.push_str(
                attr(node, "text")
                    .or_else(|| attr(node, "id"))
                    .unwrap_or_default(),
            ),
            "emoji" => out.push_str(
                attr(node, "text")
                    .or_else(|| attr(node, "shortName"))
                    .unwrap_or_default(),
            ),
            "status" | "placeholder" => out.push_str(attr(node, "text").unwrap_or_default()),
            "date" => out.push_str(&epoch_ms_to_iso_date(
                attr(node, "timestamp").unwrap_or_default(),
            )),
            "inlineCard" => out.push_str(card_url(node).unwrap_or_default()),
            _ => out.push_str(node.text.as_deref().unwrap_or_default()),
        }
        let ends = nodes.get(index + 1).and_then(link_href) != href;
        if let Some(href) = href.filter(|href| ends && is_sendable_link(href)) {
            let shown = &out[linked_from..];
            if shown != href && Some(shown) != href.strip_prefix("mailto:") {
                out.push_str(&format!(" ({href})"));
            }
        }
    }
    out
}

/// The target of `node`'s link mark.
fn link_href(node: &AdfNode) -> Option<&str> {
    node.marks
        .iter()
        .flatten()
        .find(|mark| mark.mark_type == "link")?
        .attrs
        .as_ref()?
        .get("href")?
        .as_str()
}

/// The URL of a card, given as such or in its `data`.
fn card_url(node: &AdfNode) -> Option<&str> {
    let data_url = || {
        node.attrs
            .as_ref()
            .and_then(|a| a.get("data")?.get("url")?.as_str())
    };
    attr(node, "url").or_else(data_url)
}

/// The URL, and the alternative text if any, of media that is an image given
/// by a URL an email keeps.
fn external_media(node: &AdfNode) -> Option<(&str, Option<&str>)> {
    let url = attr(node, "url")
        .filter(|url| attr(node, "type") == Some("external") && is_sendable_link(url))?;
    Some((url, attr(node, "alt").filter(|alt| !alt.is_empty())))
}

/// A string attribute of `node`.
fn attr<'a>(node: &'a AdfNode, name: &str) -> Option<&'a str> {
    node.attrs.as_ref()?.get(name)?.as_str()
}

/// Renders `node`'s children into `out`.
fn render_children(node: &AdfNode, out: &mut String) {
    for child in node.content.iter().flatten() {
        render_node(child, out);
    }
}

/// Renders `node`'s children inside `<tag>`.
fn wrap(tag: &str, node: &AdfNode, out: &mut String) {
    out.push_str(&format!("<{tag}>"));
    render_children(node, out);
    out.push_str(&format!("</{tag}>"));
}

/// Renders a table cell as `<tag>`, keeping a span of more than one column
/// or row.
fn cell(tag: &str, node: &AdfNode, out: &mut String) {
    out.push_str(&format!("<{tag}"));
    for span in ["colspan", "rowspan"] {
        let value = node
            .attrs
            .as_ref()
            .and_then(|a| a.get(span))
            .and_then(serde_json::Value::as_u64);
        if let Some(n) = value.filter(|n| *n > 1) {
            out.push_str(&format!(" {span}=\"{n}\""));
        }
    }
    out.push('>');
    render_children(node, out);
    out.push_str(&format!("</{tag}>"));
}

/// Renders one node into `out`.
fn render_node(node: &AdfNode, out: &mut String) {
    match node.node_type.as_str() {
        "text" => render_text(node, out),
        "hardBreak" => out.push_str("<br>"),
        "rule" => out.push_str("<hr>"),
        "paragraph" => wrap("p", node, out),
        "heading" => {
            let level = node
                .attrs
                .as_ref()
                .and_then(|a| a.get("level"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1)
                .clamp(1, 6);
            wrap(&format!("h{level}"), node, out);
        }
        "bulletList" | "taskList" | "decisionList" => wrap("ul", node, out),
        "orderedList" => wrap("ol", node, out),
        "listItem" | "decisionItem" => wrap("li", node, out),
        "taskItem" => {
            out.push_str("<li>");
            out.push_str(if attr(node, "state") == Some("DONE") {
                "[x] "
            } else {
                "[ ] "
            });
            render_children(node, out);
            out.push_str("</li>");
        }
        "blockquote" => wrap("blockquote", node, out),
        "codeBlock" => {
            out.push_str("<pre><code>");
            render_children(node, out);
            out.push_str("</code></pre>");
        }
        "table" => wrap("table", node, out),
        "tableRow" => wrap("tr", node, out),
        "tableHeader" => cell("th", node, out),
        "tableCell" => cell("td", node, out),
        "panel" | "expand" | "nestedExpand" => {
            out.push_str("<div>");
            if let Some(title) = attr(node, "title").filter(|t| !t.is_empty()) {
                out.push_str(&format!("<p><strong>{}</strong></p>", escape(title)));
            }
            render_children(node, out);
            out.push_str("</div>");
        }
        "mention" => {
            let text = attr(node, "text").or_else(|| attr(node, "id"));
            out.push_str(&escape(text.unwrap_or_default()));
        }
        "emoji" => {
            let text = attr(node, "text").or_else(|| attr(node, "shortName"));
            out.push_str(&escape(text.unwrap_or_default()));
        }
        "status" | "placeholder" => out.push_str(&escape(attr(node, "text").unwrap_or_default())),
        "date" => {
            let timestamp = attr(node, "timestamp").unwrap_or_default();
            out.push_str(&escape(&epoch_ms_to_iso_date(timestamp)));
        }
        "inlineCard" | "blockCard" | "embedCard" => {
            if let Some(url) = card_url(node) {
                push_link(url, &escape(url), out);
            }
        }
        "media" => {
            if let Some((url, alt)) = external_media(node) {
                out.push_str("<p>");
                push_link(url, &escape(alt.unwrap_or(url)), out);
                out.push_str("</p>");
            }
        }
        _ => {
            if let Some(text) = &node.text {
                out.push_str(&escape(text));
            }
            render_children(node, out);
        }
    }
}

/// Renders a text node with its marks.
fn render_text(node: &AdfNode, out: &mut String) {
    let mut html = escape(node.text.as_deref().unwrap_or_default());
    for mark in node.marks.iter().flatten() {
        html = apply_mark(mark, html);
    }
    out.push_str(&html);
}

/// Wraps `html` in the element for `mark`, or returns it as it is for a
/// mark with no HTML form (such as a colour).
fn apply_mark(mark: &AdfMark, html: String) -> String {
    let tag = match mark.mark_type.as_str() {
        "strong" => "strong",
        "em" => "em",
        "code" => "code",
        "strike" => "s",
        "underline" => "u",
        "subsup" => match mark.attrs.as_ref().and_then(|a| a.get("type")?.as_str()) {
            Some("sub") => "sub",
            Some("sup") => "sup",
            _ => return html,
        },
        "link" => {
            let href = mark.attrs.as_ref().and_then(|a| a.get("href")?.as_str());
            let mut out = String::new();
            push_link(href.unwrap_or_default(), &html, &mut out);
            return out;
        }
        _ => return html,
    };
    format!("<{tag}>{html}</{tag}>")
}

/// Whether an email keeps a link to `href`: an `http`, `https` or `mailto`
/// URL.
fn is_sendable_link(href: &str) -> bool {
    let scheme = href
        .split_once(':')
        .map(|(scheme, _)| scheme.to_ascii_lowercase());
    matches!(scheme.as_deref(), Some("http" | "https" | "mailto"))
}

/// Renders a link to `href` around `html`, or `html` alone when `href` is
/// not a link an email keeps.
fn push_link(href: &str, html: &str, out: &mut String) {
    if is_sendable_link(href) {
        out.push_str(&format!("<a href=\"{}\">{html}</a>", escape(href)));
    } else {
        out.push_str(html);
    }
}

/// Escapes `text` for HTML text and double- or single-quoted attributes.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::auth::AtlassianAuth;

    const ACCOUNT: &str = "123456:00000000-0000-0000-0000-000000000001";

    fn cloud(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap()
    }

    fn pat(server: &MockServer) -> AtlassianClient {
        AtlassianClient::with_auth(
            &server.uri(),
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    fn to_reporter() -> NotifyRecipients {
        NotifyRecipients::new(&[NotifyRole::Reporter], &[], &[])
    }

    fn html(jfm: &str) -> String {
        JiraNotification::from_jfm("s", jfm, to_reporter())
            .unwrap()
            .html_body
            .unwrap()
    }

    #[test]
    fn recipients_keep_each_user_and_group_once() {
        let to = NotifyRecipients::new(
            &[
                NotifyRole::Watchers,
                NotifyRole::Voters,
                NotifyRole::Watchers,
            ],
            &[" a1 ".into(), "a1".into(), String::new(), "b2".into()],
            &["devs".into(), " ".into(), "devs".into()],
        );
        assert_eq!(
            to,
            NotifyRecipients {
                reporter: false,
                assignee: false,
                watchers: true,
                voters: true,
                users: vec!["a1".into(), "b2".into()],
                groups: vec!["devs".into()],
            }
        );
        assert!(!to.is_empty());
        assert!(NotifyRecipients::new(&[], &[" ".into()], &[]).is_empty());
    }

    #[test]
    fn recipients_are_described_in_words() {
        let all = NotifyRecipients::new(
            &[
                NotifyRole::Reporter,
                NotifyRole::Assignee,
                NotifyRole::Watchers,
                NotifyRole::Voters,
            ],
            &["a1".into(), "b2".into()],
            &["devs".into()],
        );
        assert_eq!(
            all.describe(),
            "the reporter, the assignee, the watchers, the voters, 2 users and 1 group"
        );
        assert_eq!(to_reporter().describe(), "the reporter");
        assert_eq!(
            NotifyRecipients::new(&[], &["a1".into()], &["x".into(), "y".into()]).describe(),
            "1 user and 2 groups"
        );
        assert_eq!(NotifyRecipients::default().describe(), "nobody");
    }

    #[test]
    fn the_body_names_only_what_is_set() {
        let to = NotifyRecipients::new(
            &[NotifyRole::Reporter, NotifyRole::Assignee],
            &[ACCOUNT.into()],
            &["devs".into()],
        );
        let n =
            JiraNotification::from_jfm(" Release 1.2 ", "Ready for **review**.\n\n", to).unwrap();
        assert_eq!(
            n.body(),
            serde_json::json!({
                "subject": "Release 1.2",
                "textBody": "Ready for review.",
                "htmlBody": "<p>Ready for <strong>review</strong>.</p>",
                "to": {
                    "reporter": true,
                    "assignee": true,
                    "users": [{"accountId": ACCOUNT}],
                    "groups": [{"name": "devs"}],
                },
            })
        );

        let watchers = NotifyRecipients::new(&[NotifyRole::Watchers, NotifyRole::Voters], &[], &[]);
        let n = JiraNotification::from_jfm("S", "  \n", watchers).unwrap();
        assert_eq!(
            n.body(),
            serde_json::json!({"subject": "S", "to": {"watchers": true, "voters": true}})
        );
    }

    #[test]
    fn frontmatter_is_not_sent() {
        let n = JiraNotification::from_jfm(
            "S",
            "---\ntype: jira\ninstance: https://example.atlassian.net\nkey: PROJ-1\n---\nHello\n",
            to_reporter(),
        )
        .unwrap();
        assert_eq!(n.text_body.as_deref(), Some("Hello"));
        assert_eq!(n.html_body.as_deref(), Some("<p>Hello</p>"));

        let n = JiraNotification::from_jfm(
            "S",
            "---\ntype: jira\nkey: PROJ-1\n---\n\n    indented code\n",
            to_reporter(),
        )
        .unwrap();
        assert_eq!(n.text_body.as_deref(), Some("    indented code"));
    }

    #[test]
    fn a_notification_needs_a_subject_and_a_recipient() {
        let err = JiraNotification::from_jfm("  ", "b", to_reporter()).unwrap_err();
        assert_eq!(err.to_string(), "A notification needs a subject");
        let err = JiraNotification::from_jfm("s", "b", NotifyRecipients::default()).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("A notification needs at least one recipient"),
            "{err}"
        );
    }

    #[test]
    fn a_body_that_does_not_convert_is_refused() {
        let err = JiraNotification::from_jfm("s", "---\ntype: jira\nkey: [\n---\nx", to_reporter())
            .unwrap_err();
        assert!(format!("{err:#}").contains("frontmatter"), "{err:#}");
        let err =
            JiraNotification::from_jfm("s", "Due :date[tomorrow]", to_reporter()).unwrap_err();
        assert!(format!("{err:#}").contains("is not a date"), "{err:#}");
    }

    #[test]
    fn blocks_render_as_html() {
        assert_eq!(html("# Title\n\n### Sub"), "<h1>Title</h1><h3>Sub</h3>");
        assert_eq!(
            html("- one\n- two"),
            "<ul><li><p>one</p></li><li><p>two</p></li></ul>"
        );
        assert_eq!(html("1. one"), "<ol><li><p>one</p></li></ol>");
        assert_eq!(html("> quoted"), "<blockquote><p>quoted</p></blockquote>");
        assert_eq!(
            html("```rust\nlet a = 1 < 2;\n```"),
            "<pre><code>let a = 1 &lt; 2;</code></pre>"
        );
        assert_eq!(html("a\n\n---\n\nb"), "<p>a</p><hr><p>b</p>");
        assert_eq!(html("a  \nb"), "<p>a<br>b</p>");
        assert_eq!(
            html("| h |\n|---|\n| c |"),
            "<table><tr><th><p>h</p></th></tr><tr><td><p>c</p></td></tr></table>"
        );
    }

    fn text(jfm: &str) -> String {
        JiraNotification::from_jfm("s", jfm, to_reporter())
            .unwrap()
            .text_body
            .unwrap()
    }

    #[test]
    fn directives_are_sent_as_plain_text() {
        assert_eq!(
            text("Build :status[OK]{color=green} on :date[2026-03-01]"),
            "Build OK on 2026-03-01"
        );
        assert_eq!(
            text(":::panel{type=info}\nHeads **up**\n:::\n\n:::expand{title=\"More\"}\nbody\n:::"),
            "Heads up\n\nMore\n\nbody"
        );
    }

    #[test]
    fn blocks_render_as_plain_text() {
        assert_eq!(
            text("# Title\n\nOne *two*\nthree"),
            "Title\n\nOne two\nthree"
        );
        assert_eq!(text("- one\n- two\n  - nested"), "- one\n- two\n  - nested");
        assert_eq!(text("3. c\n4. d"), "3. c\n4. d");
        assert_eq!(text("- [x] done\n- [ ] todo"), "[x] done\n[ ] todo");
        assert_eq!(text("> a\n>\n> b"), "> a\n>\n> b");
        assert_eq!(
            text("```rust\nlet a = 1 < 2;\n  b();\n```"),
            "let a = 1 < 2;\n  b();"
        );
        assert_eq!(text("a\n\n---\n\nb"), "a\n\n---\n\nb");
        assert_eq!(text("a  \nb"), "a\nb");
        assert_eq!(text("| h | i |\n|---|---|\n| c | d |"), "h | i\nc | d");
    }

    #[test]
    fn an_image_given_by_url_is_linked() {
        let url = "https://example.com/c.png";
        assert_eq!(text(&format!("![chart]({url})")), format!("chart ({url})"));
        assert_eq!(text(&format!("![]({url})")), url);
        assert_eq!(
            html(&format!("![chart]({url})")),
            format!("<p><a href=\"{url}\">chart</a></p>")
        );
        assert_eq!(
            html(&format!("![]({url})")),
            format!("<p><a href=\"{url}\">{url}</a></p>")
        );
    }

    #[test]
    fn links_are_followed_by_their_targets() {
        assert_eq!(
            text("[the **site**](https://example.com/a) now"),
            "the site (https://example.com/a) now"
        );
        assert_eq!(text("<https://example.com/a>"), "https://example.com/a");
        assert_eq!(
            text("[a@example.com](mailto:a@example.com)"),
            "a@example.com"
        );
        assert_eq!(text("[here](#there)"), "here");
    }

    #[test]
    fn marks_render_as_html() {
        assert_eq!(
            html("**b** *i* `c` ~~s~~"),
            "<p><strong>b</strong> <em>i</em> <code>c</code> <s>s</s></p>"
        );
        assert_eq!(
            html("[site](https://example.com/?a=1&b=\"2\")"),
            "<p><a href=\"https://example.com/?a=1&amp;b=&quot;2&quot;\">site</a></p>"
        );
    }

    #[test]
    fn text_is_escaped() {
        assert_eq!(
            html("<script>alert('x')</script> & co"),
            "<p>&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt; &amp; co</p>"
        );
    }

    /// An ADF document from JSON, for nodes JFM writes as directives.
    fn render(content: serde_json::Value) -> String {
        let doc: AdfDocument = serde_json::from_value(
            serde_json::json!({"version": 1, "type": "doc", "content": content}),
        )
        .unwrap();
        adf_to_html(&doc)
    }

    #[test]
    fn inline_nodes_render_as_their_text() {
        assert_eq!(
            render(serde_json::json!([{"type": "paragraph", "content": [
                {"type": "mention", "attrs": {"id": "a1", "text": "@Ann <A>"}},
                {"type": "mention", "attrs": {"id": "b2"}},
                {"type": "emoji", "attrs": {"shortName": ":smile:", "text": "😄"}},
                {"type": "emoji", "attrs": {"shortName": ":x:"}},
                {"type": "status", "attrs": {"text": "DONE", "color": "green"}},
                {"type": "date", "attrs": {"timestamp": "1700000000000"}},
                {"type": "inlineCard", "attrs": {"url": "https://example.com/a"}},
                {"type": "inlineCard", "attrs": {"data": {}}},
                {"type": "blockCard", "attrs": {"data": {"url": "https://example.com/b"}}},
                {"type": "placeholder", "attrs": {"text": "Type here"}},
            ]}])),
            "<p>@Ann &lt;A&gt;b2😄:x:DONE2023-11-14\
             <a href=\"https://example.com/a\">https://example.com/a</a>\
             <a href=\"https://example.com/b\">https://example.com/b</a>Type here</p>"
        );
    }

    /// The plain text of an ADF document from JSON.
    fn plain(content: serde_json::Value) -> String {
        let doc: AdfDocument = serde_json::from_value(
            serde_json::json!({"version": 1, "type": "doc", "content": content}),
        )
        .unwrap();
        adf_to_text(&doc)
    }

    #[test]
    fn nodes_render_as_plain_text() {
        assert_eq!(
            plain(serde_json::json!([
                {"type": "paragraph", "content": [
                    {"type": "mention", "attrs": {"id": "a1", "text": "@Ann"}},
                    {"type": "mention", "attrs": {"id": "b2"}},
                    {"type": "emoji", "attrs": {"shortName": ":smile:", "text": "😄"}},
                    {"type": "emoji", "attrs": {"shortName": ":x:"}},
                    {"type": "placeholder", "attrs": {"text": "Type"}},
                    {"type": "inlineCard", "attrs": {"url": "https://example.com/a"}},
                    {"type": "mediaInline", "attrs": {"id": "m"}},
                ]},
                {"type": "blockCard", "attrs": {"data": {"url": "https://example.com/b"}}},
                {"type": "embedCard", "attrs": {}},
                {"type": "mediaSingle", "content": [
                    {"type": "media", "attrs": {"id": "m", "type": "file"}},
                    {"type": "caption", "content": [{"type": "text", "text": "A chart"}]}]},
                {"type": "decisionList", "attrs": {"localId": ""}, "content": [
                    {"type": "decisionItem", "attrs": {"localId": ""},
                     "content": [{"type": "text", "text": "d"}]}]},
                {"type": "taskList", "attrs": {"localId": ""}, "content": [
                    {"type": "blockTaskItem", "attrs": {"localId": "", "state": "DONE"},
                     "content": [
                        {"type": "paragraph", "content": [{"type": "text", "text": "one"}]},
                        {"type": "paragraph", "content": [{"type": "text", "text": "two"}]}]},
                    {"type": "taskList", "attrs": {"localId": ""}, "content": [
                        {"type": "taskItem", "attrs": {"localId": "", "state": "TODO"},
                         "content": [{"type": "text", "text": "sub"}]}]}]},
                {"type": "unknownBlock", "text": "raw", "content": [
                    {"type": "text", "text": "!"}]},
                {"type": "text", "text": "loose"},
                {"type": "paragraph"},
            ])),
            "@Annb2😄:x:Typehttps://example.com/a\n\n\
             https://example.com/b\n\n\
             A chart\n\n\
             - d\n\n\
             [x] one\n    two\n  [ ] sub\n\n\
             raw!\n\n\
             loose"
        );
    }

    #[test]
    fn blank_lines_in_an_item_stay_blank_and_a_bare_link_mark_adds_nothing() {
        assert_eq!(
            plain(serde_json::json!([
                {"type": "bulletList", "content": [{"type": "listItem", "content": [
                    {"type": "codeBlock", "content": [{"type": "text", "text": "a\n\nb"}]}]}]},
                {"type": "paragraph", "content": [
                    {"type": "text", "text": "bare", "marks": [{"type": "link"}]}]},
            ])),
            "- a\n\n  b\n\nbare"
        );
    }

    #[test]
    fn container_nodes_render_their_content() {
        assert_eq!(
            render(serde_json::json!([
                {"type": "panel", "attrs": {"panelType": "info"}, "content": [
                    {"type": "paragraph", "content": [{"type": "text", "text": "p"}]}]},
                {"type": "expand", "attrs": {"title": "More <info>"}, "content": [
                    {"type": "paragraph", "content": [{"type": "text", "text": "e"}]}]},
                {"type": "taskList", "attrs": {"localId": ""}, "content": [
                    {"type": "taskItem", "attrs": {"localId": "", "state": "DONE"},
                     "content": [{"type": "text", "text": "done"}]},
                    {"type": "taskItem", "attrs": {"localId": "", "state": "TODO"},
                     "content": [{"type": "text", "text": "todo"}]}]},
                {"type": "decisionList", "attrs": {"localId": ""}, "content": [
                    {"type": "decisionItem", "attrs": {"localId": "", "state": "DECIDED"},
                     "content": [{"type": "text", "text": "d"}]}]},
                {"type": "heading", "attrs": {"level": 9}, "content": [
                    {"type": "text", "text": "h"}]},
                {"type": "mediaSingle", "content": [
                    {"type": "media", "attrs": {"id": "m", "type": "file"}}]},
                {"type": "unknownBlock", "text": "raw", "content": [
                    {"type": "text", "text": "!"}]},
            ])),
            "<div><p>p</p></div>\
             <div><p><strong>More &lt;info&gt;</strong></p><p>e</p></div>\
             <ul><li>[x] done</li><li>[ ] todo</li></ul>\
             <ul><li>d</li></ul>\
             <h6>h</h6>raw!"
        );
    }

    #[test]
    fn merged_cells_keep_their_span() {
        assert_eq!(
            render(serde_json::json!([{"type": "table", "content": [
                {"type": "tableRow", "content": [
                    {"type": "tableHeader", "attrs": {"colspan": 2, "rowspan": 1}, "content": [
                        {"type": "paragraph", "content": [{"type": "text", "text": "h"}]}]}]},
                {"type": "tableRow", "content": [
                    {"type": "tableCell", "attrs": {"rowspan": 3}, "content": []},
                    {"type": "tableCell", "content": []}]},
            ]}])),
            "<table><tr><th colspan=\"2\"><p>h</p></th></tr>\
             <tr><td rowspan=\"3\"></td><td></td></tr></table>"
        );
    }

    #[test]
    fn marks_without_an_element_keep_the_text() {
        assert_eq!(
            render(serde_json::json!([{"type": "paragraph", "content": [
                {"type": "text", "text": "u", "marks": [{"type": "underline"}]},
                {"type": "text", "text": "2", "marks": [{"type": "subsup", "attrs": {"type": "sub"}}]},
                {"type": "text", "text": "3", "marks": [{"type": "subsup", "attrs": {"type": "sup"}}]},
                {"type": "text", "text": "?", "marks": [{"type": "subsup"}]},
                {"type": "text", "text": "red", "marks": [{"type": "textColor", "attrs": {"color": "#ff0000"}}]},
                {"type": "text", "text": "js", "marks": [{"type": "link", "attrs": {"href": "javascript:alert(1)"}}]},
                {"type": "text", "text": "mail", "marks": [{"type": "link", "attrs": {"href": "MAILTO:a@example.com"}}]},
                {"type": "text", "text": "none", "marks": [{"type": "link"}]},
            ]}])),
            "<p><u>u</u><sub>2</sub><sup>3</sup>?redjs\
             <a href=\"MAILTO:a@example.com\">mail</a>none</p>"
        );
    }

    #[tokio::test]
    async fn notify_posts_the_body_and_accepts_204() {
        let server = MockServer::start().await;
        let to = NotifyRecipients::new(&[NotifyRole::Assignee], &[ACCOUNT.into()], &[]);
        let n = JiraNotification::from_jfm("Heads up", "Hi", to).unwrap();
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/PROJ-1/notify"))
            .and(body_json(serde_json::json!({
                "subject": "Heads up",
                "textBody": "Hi",
                "htmlBody": "<p>Hi</p>",
                "to": {"assignee": true, "users": [{"accountId": ACCOUNT}]},
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        cloud(&server).notify_issue("PROJ-1", &n).await.unwrap();
    }

    #[tokio::test]
    async fn jiras_refusal_is_reported() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errorMessages": ["Groups nobody could not be found."], "errors": {}
            })))
            .mount(&server)
            .await;
        let to = NotifyRecipients::new(&[], &[], &["nobody".into()]);
        let n = JiraNotification::from_jfm("s", "", to).unwrap();
        let err = cloud(&server).notify_issue("PROJ-1", &n).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("Groups nobody could not be found."),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn no_recipients_is_explained() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errorMessages": [NO_RECIPIENTS], "errors": {}
            })))
            .mount(&server)
            .await;
        let n = JiraNotification::from_jfm("s", "", to_reporter()).unwrap();
        let err = cloud(&server).notify_issue("PROJ-1", &n).await.unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.starts_with("Jira found nobody to notify. It leaves the sender out"),
            "{message}"
        );
        assert!(message.contains(NO_RECIPIENTS), "{message}");
    }

    #[tokio::test]
    async fn a_user_that_is_not_an_account_id_is_refused_before_sending() {
        let server = MockServer::start().await;
        let to = NotifyRecipients::new(&[], &["Ann Example".into()], &[]);
        let n = JiraNotification::from_jfm("s", "", to).unwrap();
        let err = cloud(&server).notify_issue("PROJ-1", &n).await.unwrap_err();
        assert!(
            err.to_string()
                .starts_with("The user \"Ann Example\" is not an account ID: "),
            "{err}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_empty_key_is_refused() {
        let server = MockServer::start().await;
        let n = JiraNotification::from_jfm("s", "", to_reporter()).unwrap();
        assert!(cloud(&server).notify_issue_path("", &n).is_err());
    }

    #[tokio::test]
    async fn a_pat_routes_a_notification_without_users_to_v2() {
        let server = MockServer::start().await;
        let to = NotifyRecipients::new(&[NotifyRole::Reporter], &[], &["devs".into()]);
        let n = JiraNotification::from_jfm("s", "b", to).unwrap();
        assert_eq!(
            pat(&server).notify_issue_path("PROJ-1", &n).unwrap(),
            "/rest/api/2/issue/PROJ-1/notify"
        );
    }

    #[tokio::test]
    async fn a_pat_names_a_notifications_users_by_user_name() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/notify"))
            .and(body_json(serde_json::json!({
                "subject": "s",
                "to": {"users": [{"name": "ann"}, {"name": "John Smith"}]},
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        // Named twice, once with spaces around it: sent once.
        let users = ["ann".into(), " ann ".into(), "John Smith".into()];
        let to = NotifyRecipients::new(&[], &users, &[]);
        let n = JiraNotification::from_jfm("s", "", to).unwrap();
        pat(&server).notify_issue("PROJ-1", &n).await.unwrap();
        // The public body is Jira Cloud's.
        assert_eq!(
            n.body()["to"]["users"][0],
            serde_json::json!({"accountId": "ann"})
        );
    }

    #[test]
    fn the_report_names_the_recipients_and_the_caveat() {
        let n = JiraNotification::from_jfm("s", "", to_reporter()).unwrap();
        assert_eq!(
            NotifySent::new("PROJ-1", &n),
            NotifySent {
                status: "ok",
                key: "PROJ-1".into(),
                to: "the reporter".into(),
                note: NOTIFY_NOTE,
            }
        );
    }
}
