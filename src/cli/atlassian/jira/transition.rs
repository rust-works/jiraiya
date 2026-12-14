//! CLI commands for listing and executing JIRA issue transitions.

use std::io::{self, Write};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde::Serialize;
use serde_json::Value;

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_validated::{body_to_validated_adf, ValidatedAdfDocument};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::comment_body::check_comment_body;
use crate::atlassian::convert::adf_to_plain_text;
use crate::atlassian::custom_fields::parse_set_fields;
use crate::atlassian::error::AtlassianError;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_marks::check_marks;
use crate::atlassian::jira_named_ids::{check_unlisted_ids, WriteTarget};
use crate::atlassian::jira_team::offer_teams;
use crate::atlassian::jira_types::{
    JiraAuthoredComment, JiraComment, JiraTransition, JiraVisibility,
};
use crate::atlassian::transition_fields::{
    resolve_transition_fields_for, ResolvedTransitionFields,
};
use crate::atlassian::unconfirmed_create::is_unconfirmed;
use crate::cli::atlassian::format::{write_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::jira::comment::comment_added_message;
use crate::cli::atlassian::jira::comment_audience::{check_public_comment, AddedBy};
use crate::cli::atlassian::jira::project::allowed_values_cell;
use crate::cli::atlassian::jira::visibility::{self, Caller, VisibilityArgs};
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal::{self, safe_print, safe_writeln};

/// Lists or executes workflow transitions on a JIRA issue.
#[derive(Parser)]
pub struct TransitionCommand {
    /// The transition subcommand to execute.
    #[command(subcommand)]
    pub command: TransitionSubcommands,
}

/// Transition subcommands.
#[derive(Subcommand)]
pub enum TransitionSubcommands {
    /// Lists workflow transitions available from the issue's current status (mirrors the `jira_transition_list` MCP tool).
    List(ListCommand),
    /// Executes a workflow transition on a JIRA issue (mirrors the `jira_transition` MCP tool).
    Execute(ExecuteCommand),
}

impl TransitionCommand {
    /// Executes the transition command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            TransitionSubcommands::List(cmd) => cmd.execute().await,
            TransitionSubcommands::Execute(cmd) => cmd.execute().await,
        }
    }
}

/// Lists available workflow transitions for a JIRA issue.
#[derive(Parser)]
pub struct ListCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Include each transition's screen fields, required flags, and allowed
    /// values (`expand=transitions.fields`).
    #[arg(long)]
    pub include_fields: bool,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Fetches and displays available transitions.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result so tests can exercise dispatch
    /// and client-creation errors without touching process-global env.
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        run_list_transitions(
            &client,
            &self.key,
            self.include_fields,
            &self.output,
            &mut io::stdout(),
        )
        .await
    }
}

/// Executes a transition on a JIRA issue.
#[derive(Parser)]
#[command(
    mut_arg("visibility_type", |arg| {
        visibility::type_help("comment")(arg).requires("comment")
    })
)]
pub struct ExecuteCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Transition name or ID to execute.
    pub transition: String,

    /// Set a transition-screen field inline: `--set-field "NAME=VALUE"`. Can
    /// be used multiple times. VALUE is text, read by the field's type (a
    /// number field takes a number, a user-valued custom field an account
    /// ID, or on Server/Data Center a user name, a version picker a version's name or ID, time tracking
    /// `{originalEstimate: 2h, remainingEstimate: 1h}`, a cascading select a
    /// parent value or `{value: Parent, child: Child}`, a sprint a numeric
    /// sprint ID, and a team its ID, or its whole name unless Jira may have
    /// cut off its list of teams for it, which can miss one created minutes
    /// ago). Array fields accept
    /// comma-separated values (`Labels=a,b,c`) or a list (`Labels=[a, b]`);
    /// components and versions are named or given by ID. A user name holding a
    /// comma goes in a list, quoted (`Reviewers=["Doe, John"]`).
    /// Names resolve against the transition's screen fields.
    #[arg(long = "set-field", value_name = "NAME=VALUE")]
    pub set_fields: Vec<String>,

    /// Set the resolution on the transition, e.g. `--resolution Fixed`. Sent as
    /// `{"name": "..."}`; the transition screen must accept a resolution.
    #[arg(long, value_name = "NAME")]
    pub resolution: Option<String>,

    /// Add a comment (JFM markdown) with the transition. Sent in the
    /// transition request when the transition has a screen, so both apply or
    /// neither does; otherwise posted as a separate comment. On an issue of a
    /// Jira Service Management project it is public, which is warned of; use
    /// `jira comment add --internal` for a note to the team.
    #[arg(long, value_name = "JFM")]
    pub comment: Option<String>,

    /// Restricts the `--comment` to a group or project role.
    #[command(flatten)]
    pub visibility: VisibilityArgs,

    /// Prints the requests that would transition the issue without sending
    /// them. Reads Jira as the command does, and warns as it would of a comment
    /// that customers may see.
    #[arg(long)]
    pub dry_run: bool,
}

impl ExecuteCommand {
    /// Executes the transition.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        self.execute_with_client(&client, &mut io::stdout()).await
    }

    /// Runs the transition against an explicit client. Split out so tests can
    /// inject a wiremock-backed client without env-configured credentials, and
    /// capture what a dry run writes to `preview`.
    async fn execute_with_client(
        self,
        client: &AtlassianClient,
        preview: &mut (dyn Write + Send),
    ) -> Result<()> {
        let visibility = self.visibility.into_visibility("comment")?;
        let comment = TransitionComment::new(self.comment.as_deref(), visibility, Caller::Cli)?;
        if self.dry_run {
            return run_preview_transition(
                client,
                &self.key,
                &self.transition,
                &self.set_fields,
                self.resolution.as_deref(),
                comment.as_ref(),
                preview,
            )
            .await;
        }
        let report = run_execute_transition(
            client,
            &self.key,
            &self.transition,
            &self.set_fields,
            self.resolution.as_deref(),
            comment.as_ref(),
        )
        .await?;
        safe_print!("{report}");
        Ok(())
    }
}

/// Lists transitions for an issue and writes them to `writer`.
async fn run_list_transitions(
    client: &AtlassianClient,
    key: &str,
    include_fields: bool,
    output: &OutputFormat,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let transitions = if include_fields {
        client.get_transitions_with_screen_fields(key).await?
    } else {
        client.get_transitions(key).await?
    };
    write_listing(&transitions, output, writer, || {
        if include_fields {
            transitions_fields_listing(&transitions)
        } else {
            transitions_listing(&transitions)
        }
    })
}

/// The transition `transition` names among those of `key`, with `set_fields`
/// and `resolution` resolved against its screen. Only reads.
async fn resolve_execute_transition(
    client: &AtlassianClient,
    key: &str,
    transition: &str,
    set_fields: &[String],
    resolution: Option<&str>,
) -> Result<(JiraTransition, ResolvedTransitionFields)> {
    // Read first, so that a malformed or repeated one is refused before any
    // request.
    let scalars = parse_set_fields(set_fields)?;
    let (transitions, metas) = client.get_transitions_with_fields(key).await?;
    let matched = resolve_transition(transition, &transitions)?;

    // Resolve `--set-field` / `--resolution` against this transition's screen.
    let screen = match metas.get(&matched.id) {
        Some(screen) => Some(offer_teams(client, &scalars, screen).await?),
        None => None,
    };
    let resolved = resolve_transition_fields_for(
        &scalars,
        resolution,
        matched,
        screen.as_deref(),
        "`jira write --set-field`",
        client.jira_user_id(),
    )?;
    if let Some(screen) = metas.get(&matched.id) {
        check_unlisted_ids(
            client,
            WriteTarget::Transition(key),
            screen,
            &resolved.fields,
        )
        .await?;
    }
    Ok((matched.clone(), resolved))
}

/// Writes what [`run_execute_transition`] would send, after the reads and
/// checks it makes first, and sends no write.
async fn run_preview_transition(
    client: &AtlassianClient,
    key: &str,
    transition: &str,
    set_fields: &[String],
    resolution: Option<&str>,
    comment: Option<&TransitionComment>,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let (matched, resolved) =
        resolve_execute_transition(client, key, transition, set_fields, resolution).await?;
    let preview = TransitionPreview::new(client, key, &matched, &resolved, comment).await?;
    safe_writeln!(writer, "{}", terminal::line(&preview.outcome))?;
    for request in &preview.requests {
        let body =
            serde_json::to_string_pretty(&request.body).context("Failed to render the request")?;
        safe_writeln!(
            writer,
            "\n{} {}\n{}",
            request.method,
            terminal::line(&request.path),
            terminal::json(&body)
        )?;
    }
    let not_checked: Vec<String> = preview
        .not_checked
        .iter()
        .map(|what| format!("Not checked: {}", terminal::indented(what, 13)))
        .collect();
    safe_writeln!(writer, "\n{}", not_checked.join("\n"))?;
    Ok(())
}

/// What a dry run of a transition shows.
#[derive(Debug)]
pub(crate) struct TransitionPreview {
    /// What the call would do, naming the issue and the transition.
    pub(crate) outcome: String,
    /// The writes it would send, in order.
    pub(crate) requests: Vec<PlannedRequest>,
    /// What Jira may still refuse the call for, which only sending it tells.
    pub(crate) not_checked: Vec<String>,
}

/// One write of a [`TransitionPreview`].
#[derive(Debug, Serialize)]
pub(crate) struct PlannedRequest {
    /// The HTTP method.
    pub(crate) method: &'static str,
    /// The path, relative to the instance URL.
    pub(crate) path: String,
    /// The request body.
    pub(crate) body: Value,
}

impl PlannedRequest {
    fn post(client: &AtlassianClient, (url, body): (String, Value)) -> Self {
        Self {
            method: "POST",
            path: client.path_of(&url),
            body,
        }
    }
}

impl TransitionPreview {
    /// The preview of the transition `matched` of `key` with `resolved` fields
    /// and `comment`. Makes the reads the transition makes before its first
    /// write, and warns of a comment that customers may see.
    pub(crate) async fn new(
        client: &AtlassianClient,
        key: &str,
        matched: &JiraTransition,
        resolved: &ResolvedTransitionFields,
        comment: Option<&TransitionComment>,
    ) -> Result<Self> {
        let on_screen = resolved.comment_on_screen;
        if let Some(comment) = comment {
            comment.check(client, key).await?;
            // Read and dropped: a failure here stops the transition too.
            if on_screen && comment.visibility.is_some() {
                TransitionComment::baseline(client, key).await?;
            }
        }
        let (in_body, in_body_visibility) = TransitionComment::in_transition(comment, on_screen);
        let transition = PlannedRequest::post(
            client,
            client.transition_request(
                key,
                &matched.id,
                &resolved.fields,
                in_body,
                in_body_visibility,
            )?,
        );
        let mut requests = vec![transition];
        let mut outcome = format!(
            "{key} would be transitioned to \"{}\" (id: {}).",
            matched.name, matched.id
        );
        let mut not_checked = vec![
            "whether Jira accepts the transition: the workflow may require a field or refuse it"
                .to_string(),
        ];
        if let Some(comment) = comment {
            let visibility = comment.visibility.as_ref();
            let restricted = visibility
                .map(|v| format!(", restricted to {v},"))
                .unwrap_or_default();
            if on_screen {
                outcome.push_str(&format!(
                    " Its comment{restricted} would be sent in the transition request."
                ));
            } else {
                let request = PlannedRequest::post(
                    client,
                    client.add_comment_request(key, &comment.adf, visibility)?,
                );
                // As `before` and `finish` order them.
                let (at, when) = if visibility.is_some() {
                    (0, "before")
                } else {
                    (requests.len(), "after")
                };
                requests.insert(at, request);
                outcome.push_str(&format!(
                    " The transition has no screen, so its comment{restricted} would be added \
                     separately, {when} it."
                ));
            }
            not_checked.push(match visibility {
                Some(_) => "whether you may add the comment, and whether Jira accepts its \
                            restriction"
                    .to_string(),
                None => "whether you may add the comment".to_string(),
            });
        }
        Ok(Self {
            outcome,
            requests,
            not_checked,
        })
    }
}

/// Resolves and executes a transition on an issue, optionally setting
/// transition-screen fields, a resolution, and a comment. Returns the lines
/// reporting it.
async fn run_execute_transition(
    client: &AtlassianClient,
    key: &str,
    transition: &str,
    set_fields: &[String],
    resolution: Option<&str>,
    comment: Option<&TransitionComment>,
) -> Result<String> {
    let (matched, resolved) =
        resolve_execute_transition(client, key, transition, set_fields, resolution).await?;
    let matched_id = matched.id;
    let matched_name = matched.name;

    // The comment rides in the transition when it has a screen, else it is
    // posted separately (a restricted one before the transition).
    let on_screen = resolved.comment_on_screen;
    let before = TransitionComment::before(comment, client, key, on_screen).await?;
    let (in_body, in_body_visibility) = TransitionComment::in_transition(comment, on_screen);

    client
        .do_transition_with_fields(
            key,
            &matched_id,
            &resolved.fields,
            in_body,
            in_body_visibility,
        )
        .await
        .map_err(|err| {
            TransitionComment::transition_failed(comment, on_screen, &before, key, err)
        })?;

    let report = TransitionComment::finish(comment, client, key, on_screen, before)
        .await
        .with_context(|| {
            format!("Transitioned {key} to \"{matched_name}\", but its comment needs attention")
        })?;

    let to = terminal::line(&matched_name);
    let mut text = format!("Transitioned {key} to \"{to}\".\n");
    if let Some(report) = report {
        text.push_str(&report);
        text.push('\n');
    }
    Ok(text)
}

/// How many of the issue's newest comments are searched for the one a
/// transition added.
const READ_BACK_COMMENTS: u32 = 100;

/// A comment posted with a transition (`transition execute --comment`, MCP
/// `jira_transition` `comment`), restricted to a group or project role when
/// asked. It rides in the transition request when the transition has a
/// screen (see
/// [`ResolvedTransitionFields::comment_on_screen`](crate::atlassian::transition_fields::ResolvedTransitionFields::comment_on_screen)),
/// so the two apply together or not at all; otherwise it is posted as a
/// separate comment: after the transition, or before it when restricted, so
/// that a restriction Jira refuses (an unknown role, one the caller is not
/// in) fails before the issue changes.
///
/// Jira answers a transition with no body, so a restricted comment that rode
/// in it is found afterwards among the issue's newest comments (newer than
/// the newest before, by the caller, with the same text) to report the
/// restriction Jira applied. Errors about the comment name the commands or
/// tools of the caller that asked for it.
#[derive(Debug)]
pub(crate) struct TransitionComment {
    adf: ValidatedAdfDocument,
    visibility: Option<JiraVisibility>,
    caller: Caller,
}

/// What a transition's comment did or read before the transition.
#[derive(Debug)]
pub(crate) enum CommentBefore {
    /// Nothing: no comment, or one posted or sent without a read-back.
    Nothing,
    /// A restricted comment riding in the transition: the issue's newest
    /// comment before it and the caller's account ID, to find it afterwards.
    Baseline {
        newest_id: Option<String>,
        account_id: String,
    },
    /// A restricted comment for a transition without a screen, already
    /// posted: its ID and the line reporting it.
    Posted { id: String, report: String },
}

impl CommentBefore {
    /// `err`, from a transition that failed, saying that its comment was
    /// already posted when it was, and how `caller` deletes it.
    fn transition_failed(&self, key: &str, caller: Caller, err: anyhow::Error) -> anyhow::Error {
        match self {
            Self::Posted { id, .. } => err.context(format!(
                "Comment {id} was added to {key} for the transition, but the transition \
                 failed; remove it with {delete} if it should not stay",
                delete = caller.either("`jira comment delete`", "`jira_comment_delete`")
            )),
            _ => err,
        }
    }
}

impl TransitionComment {
    /// The comment to post with a transition (JFM), restricted to
    /// `visibility`, for `caller`; `None` when there is no comment, as an
    /// empty `text` gives none. Any other blank comment (see
    /// [`check_comment_body`]) is refused, and so is a restriction without a
    /// comment, before any request.
    pub(crate) fn new(
        text: Option<&str>,
        visibility: Option<JiraVisibility>,
        caller: Caller,
    ) -> Result<Option<Self>> {
        let adf = text
            .filter(|s| !s.is_empty())
            .map(body_to_validated_adf)
            .transpose()?;
        if let Some(adf) = &adf {
            check_comment_body(adf, caller.either("`--comment`", "`comment`"))?;
            check_marks(adf)?;
        }
        match (adf, visibility) {
            (Some(adf), visibility) => Ok(Some(Self {
                adf,
                visibility,
                caller,
            })),
            (None, None) => Ok(None),
            (None, Some(_)) => anyhow::bail!(
                "a visibility restriction applies to the transition's comment; give the comment \
                 too ({})",
                caller.either("`--comment`", "`comment`")
            ),
        }
    }

    /// `err`, from a transition that failed, saying what became of its
    /// comment: refused with it when it rode in the transition, or already
    /// added when it was posted first.
    pub(crate) fn transition_failed(
        comment: Option<&Self>,
        on_screen: bool,
        before: &CommentBefore,
        key: &str,
        err: anyhow::Error,
    ) -> anyhow::Error {
        // Without a comment, nothing was posted before the transition.
        let Some(comment) = comment else {
            return err;
        };
        if on_screen {
            // Jira answered with a refusal (a 4xx, rejected credentials), so
            // the request changed nothing. Without an answer, or after a
            // server error, it may have been applied.
            let refused = err
                .chain()
                .find_map(|e| e.downcast_ref::<AtlassianError>())
                .is_some_and(|e| match e {
                    AtlassianError::ApiRequestFailed { status, .. } => (400..500).contains(status),
                    AtlassianError::CredentialsRejected { .. } => true,
                    _ => false,
                });
            return err.context(if refused {
                format!(
                    "the transition carried its comment, so Jira refused both: {key} was not \
                     transitioned and the comment was not added"
                )
            } else {
                format!(
                    "the transition carried its comment, and Jira did not confirm it: check \
                     {key}'s status and comments before trying again, since both may have \
                     been applied"
                )
            });
        }
        before.transition_failed(key, comment.caller, err)
    }

    /// What rides in the transition request: the comment and its restriction
    /// when the transition has a screen.
    pub(crate) fn in_transition(
        comment: Option<&Self>,
        on_screen: bool,
    ) -> (Option<&ValidatedAdfDocument>, Option<&JiraVisibility>) {
        match comment {
            Some(c) if on_screen => (Some(&c.adf), c.visibility.as_ref()),
            _ => (None, None),
        }
    }

    /// What is checked of the comment before anything is sent, by the
    /// transition and by its dry run: warns when the issue's customers will see
    /// it, and fails when its project type cannot be read (see
    /// [`check_public_comment`]).
    async fn check(&self, client: &AtlassianClient, key: &str) -> Result<()> {
        // Refused before anything is sent: a screenless transition would
        // otherwise run and only then fail to post its comment.
        client.require_jira_cloud("A transition comment", ServerDcGap::RichText)?;
        check_public_comment(
            client,
            key,
            self.visibility.as_ref(),
            AddedBy::Transition,
            self.caller,
        )
        .await
        .context("the issue was not transitioned and the comment was not added")
    }

    /// Before the transition: checks any comment (see [`Self::check`]). Then,
    /// for a restricted comment, posts it when the transition has no screen,
    /// or reads what is needed to find it afterwards when it rides in the
    /// transition.
    pub(crate) async fn before(
        comment: Option<&Self>,
        client: &AtlassianClient,
        key: &str,
        on_screen: bool,
    ) -> Result<CommentBefore> {
        let Some(comment) = comment else {
            return Ok(CommentBefore::Nothing);
        };
        comment.check(client, key).await?;
        let Some(requested) = comment.visibility.as_ref() else {
            return Ok(CommentBefore::Nothing);
        };
        if !on_screen {
            let created = client
                .add_comment(key, &comment.adf, Some(requested))
                .await
                .map_err(|error| {
                    let outcome = if is_unconfirmed(&error) {
                        "may or may not have been added"
                    } else {
                        "failed"
                    };
                    error.context(format!(
                        "the transition's comment, added first, {outcome}, so the issue was not \
                         transitioned"
                    ))
                })?;
            // The comment exists now, just not restricted as asked.
            let report = comment_added_message(key, &created, Some(requested), comment.caller)
                .with_context(|| {
                    format!(
                    "the transition's comment {id} was added first but not restricted as asked, \
                     so the issue was not transitioned; fix the comment's restriction or delete \
                     it",
                    id = created.id
                )
                })?;
            return Ok(CommentBefore::Posted {
                id: created.id,
                report,
            });
        }
        Self::baseline(client, key).await
    }

    /// What a restricted comment that rides in the transition is found by
    /// afterwards, read before it: the caller and the issue's newest comment.
    async fn baseline(client: &AtlassianClient, key: &str) -> Result<CommentBefore> {
        let account_id = client.get_myself().await?.account_id;
        let newest_id = client
            .get_newest_comments(key, 1)
            .await?
            .into_iter()
            .next()
            .map(|c| c.comment.id);
        Ok(CommentBefore::Baseline {
            newest_id,
            account_id,
        })
    }

    /// After the transition: posts an unrestricted comment for a transition
    /// without a screen, or finds a restricted one that rode in the transition, and
    /// returns the line reporting the comment with the restriction Jira
    /// applied. An unrestricted comment that rode in the transition is not
    /// read back, so it has no line. A restriction missing from, or different
    /// in, Jira's answer is an error naming the comment.
    pub(crate) async fn finish(
        comment: Option<&Self>,
        client: &AtlassianClient,
        key: &str,
        on_screen: bool,
        before: CommentBefore,
    ) -> Result<Option<String>> {
        let Some(comment) = comment else {
            return Ok(None);
        };
        match (before, comment.visibility.as_ref()) {
            (CommentBefore::Posted { report, .. }, _) => Ok(Some(report)),
            (
                CommentBefore::Baseline {
                    newest_id,
                    account_id,
                },
                Some(requested),
            ) => {
                let newest = client.get_newest_comments(key, READ_BACK_COMMENTS).await?;
                let found = comment
                    .find_added(&newest, newest_id.as_deref(), &account_id)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "the comment the transition added was not among the issue's \
                             {READ_BACK_COMMENTS} newest comments, so its restriction to \
                             {requested} could not be confirmed; check it with {list}",
                            list = comment
                                .caller
                                .either("`jira comment list`", "`jira_comment` (`action: list`)")
                        )
                    })?;
                comment_added_message(key, found, Some(requested), comment.caller).map(Some)
            }
            (CommentBefore::Nothing, _) if !on_screen => {
                let created = client.add_comment(key, &comment.adf, None).await?;
                comment_added_message(key, &created, None, comment.caller).map(Some)
            }
            _ => Ok(None),
        }
    }

    /// The comment the transition added: newer than `newest_before`, by
    /// `account_id`, with this comment's text.
    fn find_added<'a>(
        &self,
        newest: &'a [JiraAuthoredComment],
        newest_before: Option<&str>,
        account_id: &str,
    ) -> Option<&'a JiraComment> {
        let text = adf_to_plain_text(&self.adf);
        newest
            .iter()
            .take_while(|c| Some(c.comment.id.as_str()) != newest_before)
            .find(|c| {
                c.author_account_id.as_deref() == Some(account_id)
                    && comment_text(&c.comment).as_deref() == Some(text.as_str())
            })
            .map(|c| &c.comment)
    }
}
/// A comment's plain text, or `None` when its body is missing or unreadable.
fn comment_text(comment: &JiraComment) -> Option<String> {
    let body = comment.body_adf.clone()?;
    let doc: AdfDocument = serde_json::from_value(body).ok()?;
    Some(adf_to_plain_text(&doc))
}

/// Resolves a transition by exact ID or case-insensitive name match.
fn resolve_transition<'a>(
    target: &str,
    transitions: &'a [JiraTransition],
) -> Result<&'a JiraTransition> {
    // Try exact ID match first
    if let Some(t) = transitions.iter().find(|t| t.id == target) {
        return Ok(t);
    }

    // Try case-insensitive name match
    let target_lower = target.to_lowercase();
    let matches: Vec<_> = transitions
        .iter()
        .filter(|t| t.name.to_lowercase() == target_lower)
        .collect();

    match matches.len() {
        0 => {
            let available: Vec<_> = transitions
                .iter()
                .map(|t| format!("\"{}\" (id: {})", t.name, t.id))
                .collect();
            anyhow::bail!(
                "No transition matching \"{target}\" found.\nAvailable transitions: {}",
                if available.is_empty() {
                    "none".to_string()
                } else {
                    available.join(", ")
                }
            )
        }
        1 => Ok(matches[0]),
        _ => {
            let dupes: Vec<_> = matches
                .iter()
                .map(|t| format!("\"{}\" (id: {})", t.name, t.id))
                .collect();
            anyhow::bail!(
                "Ambiguous transition \"{target}\". Matches: {}. Use the transition ID instead.",
                dupes.join(", ")
            )
        }
    }
}

/// The transitions as a listing.
fn transitions_listing(transitions: &[JiraTransition]) -> Listing {
    let columns = [
        Column::new("ID"),
        Column::new("NAME"),
        Column::new("TO STATUS"),
        Column::new("CATEGORY"),
    ];
    let rows = transitions.iter().map(|t| {
        let to_name = t.to_status.as_ref().map_or("", |s| s.name.as_str());
        let category = t
            .to_status
            .as_ref()
            .and_then(|s| s.category.as_deref())
            .unwrap_or("");
        vec![
            Cell::new(&t.id),
            Cell::new(&t.name),
            Cell::new(to_name),
            Cell::new(category),
        ]
    });
    Listing::new(Table::new(columns).rows(rows)).empty_text("No transitions available.")
}

/// The transitions and their screen fields as a flat tabular listing.
///
/// Each field on a transition's screen gets its own row; transitions without
/// screen fields emit one row with empty field cells so every available
/// transition remains visible.
fn transitions_fields_listing(transitions: &[JiraTransition]) -> Listing {
    let columns = [
        Column::new("ID"),
        Column::new("TRANSITION"),
        Column::new("REQUIRED"),
        Column::new("FIELD ID"),
        Column::new("TYPE"),
        Column::new("NAME"),
        Column::new("ALLOWED"),
    ];
    let mut rows = Vec::new();
    for t in transitions {
        if t.fields.is_empty() {
            rows.push(vec![
                Cell::new(&t.id),
                Cell::new(&t.name),
                Cell::optional(None::<String>),
                Cell::optional(None::<String>),
                Cell::optional(None::<String>),
                Cell::optional(None::<String>),
                Cell::optional(None::<String>),
            ]);
        } else {
            for field in &t.fields {
                rows.push(vec![
                    Cell::new(&t.id),
                    Cell::new(&t.name),
                    Cell::mark(field.required),
                    Cell::new(&field.field_id),
                    Cell::new(&field.schema_type),
                    Cell::new(&field.name),
                    allowed_values_cell(&field.allowed_values),
                ]);
            }
        }
    }
    Listing::new(Table::new(columns).rows(rows)).empty_text("No transitions available.")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_comment_audience::mount_project_type;
    use crate::atlassian::warnings;

    fn sample_transitions() -> Vec<JiraTransition> {
        vec![
            JiraTransition {
                id: "11".to_string(),
                name: "In Progress".to_string(),
                to_status: None,
                has_screen: None,
                fields: vec![],
            },
            JiraTransition {
                id: "21".to_string(),
                name: "Done".to_string(),
                to_status: None,
                has_screen: None,
                fields: vec![],
            },
            JiraTransition {
                id: "31".to_string(),
                name: "Won't Do".to_string(),
                to_status: None,
                has_screen: None,
                fields: vec![],
            },
        ]
    }

    // ── resolve_transition ─────────────────────────────────────────

    #[test]
    fn a_transition_comment_with_a_mark_jira_refuses_is_refused() {
        // Before the transition, which a comment posted after it would follow.
        let err = TransitionComment::new(Some("***\n{breakout=wide}\n"), None, Caller::Cli)
            .expect_err("the comment was taken");
        assert!(err.to_string().contains("`breakout` on a `rule`"), "{err}");
    }

    #[test]
    fn resolve_by_exact_id() {
        let transitions = sample_transitions();
        let result = resolve_transition("21", &transitions).unwrap();
        assert_eq!(result.name, "Done");
    }

    #[test]
    fn resolve_by_name_case_insensitive() {
        let transitions = sample_transitions();
        let result = resolve_transition("in progress", &transitions).unwrap();
        assert_eq!(result.id, "11");
    }

    #[test]
    fn resolve_by_name_exact_case() {
        let transitions = sample_transitions();
        let result = resolve_transition("Done", &transitions).unwrap();
        assert_eq!(result.id, "21");
    }

    #[test]
    fn resolve_not_found() {
        let transitions = sample_transitions();
        let err = resolve_transition("Cancelled", &transitions).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("No transition matching"));
        assert!(msg.contains("In Progress"));
        assert!(msg.contains("Done"));
    }

    #[test]
    fn resolve_not_found_empty_list() {
        let err = resolve_transition("Done", &[]).unwrap_err();
        assert!(err.to_string().contains("none"));
    }

    #[test]
    fn resolve_ambiguous() {
        let transitions = vec![
            JiraTransition {
                id: "11".to_string(),
                name: "Done".to_string(),
                to_status: None,
                has_screen: None,
                fields: vec![],
            },
            JiraTransition {
                id: "21".to_string(),
                name: "Done".to_string(),
                to_status: None,
                has_screen: None,
                fields: vec![],
            },
        ];
        let err = resolve_transition("Done", &transitions).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Ambiguous"));
        assert!(msg.contains("id: 11"));
        assert!(msg.contains("id: 21"));
    }

    #[test]
    fn resolve_id_takes_priority_over_name() {
        // If a transition ID matches exactly, use it even if name also matches
        let transitions = vec![
            JiraTransition {
                id: "Done".to_string(),
                name: "Something Else".to_string(),
                to_status: None,
                has_screen: None,
                fields: vec![],
            },
            JiraTransition {
                id: "99".to_string(),
                name: "Done".to_string(),
                to_status: None,
                has_screen: None,
                fields: vec![],
            },
        ];
        let result = resolve_transition("Done", &transitions).unwrap();
        assert_eq!(result.name, "Something Else"); // matched by ID
    }

    // ── print_transitions ──────────────────────────────────────────

    #[test]
    fn transitions_listing_with_items() {
        assert_eq!(
            transitions_listing(&sample_transitions()).plain_view(),
            "11\tIn Progress\t\t\n21\tDone\t\t\n31\tWon't Do\t\t\n"
        );
    }

    #[test]
    fn transitions_listing_without_transitions() {
        assert_eq!(
            transitions_listing(&[]).table_view(),
            "No transitions available.\n"
        );
    }

    #[test]
    fn transitions_listing_orders_its_columns() {
        let transitions = vec![
            JiraTransition {
                id: "21".to_string(),
                name: "In Progress".to_string(),
                to_status: Some(crate::atlassian::jira_types::JiraTransitionToStatus {
                    id: "3".to_string(),
                    name: "In Progress".to_string(),
                    category: Some("indeterminate".to_string()),
                }),
                has_screen: Some(false),
                fields: vec![],
            },
            JiraTransition {
                id: "31".to_string(),
                name: "Done".to_string(),
                to_status: Some(crate::atlassian::jira_types::JiraTransitionToStatus {
                    id: "10000".to_string(),
                    name: "Done".to_string(),
                    category: Some("done".to_string()),
                }),
                has_screen: Some(true),
                fields: vec![],
            },
        ];
        assert_eq!(
            transitions_listing(&transitions).csv_view(),
            "\"ID\",NAME,TO STATUS,CATEGORY\r\n21,In Progress,In Progress,indeterminate\r\n\
             31,Done,Done,done\r\n"
        );
    }

    #[test]
    fn transitions_fields_listing_empty() {
        assert_eq!(
            transitions_fields_listing(&[]).table_view(),
            "No transitions available.\n"
        );
    }

    #[test]
    fn transitions_fields_listing_shows_screenless_and_truncates_allowed_in_table_only() {
        use crate::atlassian::jira_types::{CreateMetaAllowedValue, IssueEditMetaField};

        let allowed = |v: &str| CreateMetaAllowedValue {
            id: Some("1".to_string()),
            value: Some(v.to_string()),
            children: vec![],
        };
        let transitions = vec![
            JiraTransition {
                id: "11".to_string(),
                name: "In Progress".to_string(),
                to_status: None,
                has_screen: Some(false),
                fields: vec![],
            },
            JiraTransition {
                id: "21".to_string(),
                name: "Done".to_string(),
                to_status: None,
                has_screen: Some(true),
                fields: vec![
                    IssueEditMetaField {
                        field_id: "resolution".to_string(),
                        name: "Resolution".to_string(),
                        required: true,
                        schema_type: "resolution".to_string(),
                        items: None,
                        custom: None,
                        operations: vec!["set".to_string()],
                        allowed_values: vec![
                            allowed("Done"),
                            allowed("Won't Do"),
                            allowed("Duplicate"),
                            allowed("Cannot Reproduce"),
                        ],
                        default_value: None,
                    },
                    IssueEditMetaField {
                        field_id: "comment".to_string(),
                        name: "Comment".to_string(),
                        required: false,
                        schema_type: "comment".to_string(),
                        items: None,
                        custom: None,
                        operations: vec!["add".to_string()],
                        allowed_values: vec![],
                        default_value: None,
                    },
                ],
            },
        ];

        let listing = transitions_fields_listing(&transitions);
        let table = listing.table_view();
        assert!(table.contains("In Progress"), "{table}");
        assert!(
            table.contains("Done, Won't Do, Duplicate (+1 more)"),
            "{table}"
        );
        assert_eq!(
            listing.csv_view(),
            "\"ID\",TRANSITION,REQUIRED,FIELD ID,TYPE,NAME,ALLOWED\r\n\
             11,In Progress,,,,,\r\n\
             21,Done,yes,resolution,resolution,Resolution,\"Done, Won't Do, Duplicate, Cannot Reproduce\"\r\n\
             21,Done,no,comment,comment,Comment,\r\n"
        );
        assert!(listing
            .plain_view()
            .contains("Done, Won't Do, Duplicate, Cannot Reproduce"));
    }

    // ── run_list_transitions / run_execute_transition (wiremock) ───

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    /// A transition comment of `text`, restricted to `visibility`.
    fn comment(text: &str, visibility: Option<JiraVisibility>) -> Option<TransitionComment> {
        TransitionComment::new(Some(text), visibility, Caller::Cli).unwrap()
    }

    #[tokio::test]
    async fn run_list_transitions_table() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "transitions": [
                        {"id": "11", "name": "In Progress"},
                        {"id": "21", "name": "Done"}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let mut out = Vec::new();
        run_list_transitions(&client, "PROJ-1", false, &OutputFormat::Table, &mut out)
            .await
            .unwrap();
        let table = String::from_utf8(out).unwrap();
        assert!(table.contains("In Progress"), "{table}");
        assert!(table.contains("Done"), "{table}");
    }

    #[tokio::test]
    async fn run_list_transitions_yaml() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "transitions": [{"id": "11", "name": "In Progress"}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let mut out = Vec::new();
        run_list_transitions(&client, "PROJ-1", false, &OutputFormat::Yaml, &mut out)
            .await
            .unwrap();
        let yaml = String::from_utf8(out).unwrap();
        assert!(yaml.contains("In Progress"), "{yaml}");
        assert!(!yaml.contains("fields:"), "{yaml}");
    }

    #[tokio::test]
    async fn run_list_transitions_include_fields_all_formats() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .and(wiremock::matchers::query_param(
                "expand",
                "transitions.fields",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "transitions": [
                        {
                            "id": "11",
                            "name": "In Progress",
                            "hasScreen": false
                        },
                        {
                            "id": "21",
                            "name": "Done",
                            "hasScreen": true,
                            "fields": {
                                "resolution": {
                                    "name": "Resolution",
                                    "required": true,
                                    "schema": {"type": "resolution"},
                                    "operations": ["set"],
                                    "allowedValues": [
                                        {"id": "10000", "name": "Done"},
                                        {"id": "10001", "name": "Won't Do"}
                                    ]
                                }
                            }
                        }
                    ]
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());

        let mut table_out = Vec::new();
        run_list_transitions(
            &client,
            "PROJ-1",
            true,
            &OutputFormat::Table,
            &mut table_out,
        )
        .await
        .unwrap();
        let table = String::from_utf8(table_out).unwrap();
        assert!(table.contains("TRANSITION"), "{table}");
        assert!(table.contains("REQUIRED"), "{table}");
        assert!(table.contains("Resolution"), "{table}");
        assert!(table.contains("Done, Won't Do"), "{table}");

        let mut json_out = Vec::new();
        run_list_transitions(&client, "PROJ-1", true, &OutputFormat::Json, &mut json_out)
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&json_out).unwrap();
        assert!(parsed[0].get("fields").is_none());
        assert_eq!(parsed[1]["fields"][0]["field_id"], "resolution");
        assert_eq!(parsed[1]["fields"][0]["required"], true);
        assert_eq!(parsed[1]["fields"][0]["allowed_values"][0]["value"], "Done");

        let mut yaml_out = Vec::new();
        run_list_transitions(&client, "PROJ-1", true, &OutputFormat::Yaml, &mut yaml_out)
            .await
            .unwrap();
        let yaml = String::from_utf8(yaml_out).unwrap();
        assert!(yaml.contains("field_id: resolution"), "{yaml}");
        assert!(yaml.contains("required: true"), "{yaml}");

        let mut jsonl_out = Vec::new();
        run_list_transitions(
            &client,
            "PROJ-1",
            true,
            &OutputFormat::Jsonl,
            &mut jsonl_out,
        )
        .await
        .unwrap();
        let jsonl = String::from_utf8(jsonl_out).unwrap();
        assert_eq!(jsonl.lines().count(), 2);
        let second: serde_json::Value =
            serde_json::from_str(jsonl.lines().nth(1).unwrap()).unwrap();
        assert_eq!(second["fields"][0]["field_id"], "resolution");
    }

    #[tokio::test]
    async fn run_list_transitions_include_fields_reads_v2_on_server_dc() {
        use crate::atlassian::auth::AtlassianAuth;

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/2/issue/PROJ-1/transitions",
            ))
            .and(wiremock::matchers::query_param(
                "expand",
                "transitions.fields",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "transitions": [
                        {
                            "id": "21",
                            "name": "Resolve",
                            "hasScreen": true,
                            "fields": {
                                "resolution": {
                                    "name": "Resolution",
                                    "required": true,
                                    "schema": {"type": "resolution"}
                                }
                            }
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::with_auth(
            &server.uri(),
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        let mut out = Vec::new();
        run_list_transitions(&client, "PROJ-1", true, &OutputFormat::Json, &mut out)
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed[0]["fields"][0]["field_id"], "resolution");
    }

    #[tokio::test]
    async fn run_list_transitions_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/NOPE-1/transitions",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let mut out = Vec::new();
        let err = run_list_transitions(&client, "NOPE-1", false, &OutputFormat::Table, &mut out)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"));
    }

    #[tokio::test]
    async fn list_command_execute_with_dispatches_and_propagates_client_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .and(wiremock::matchers::query_param(
                "expand",
                "transitions.fields",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "transitions": [{"id": "11", "name": "In Progress"}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let cmd = ListCommand {
            key: "PROJ-1".to_string(),
            include_fields: true,
            output: OutputFormat::Json,
        };
        let client = mock_client(&server.uri());
        cmd.execute_with(Ok((client, server.uri()))).await.unwrap();

        let err_cmd = ListCommand {
            key: "PROJ-1".to_string(),
            include_fields: false,
            output: OutputFormat::Table,
        };
        let err = err_cmd
            .execute_with(Err(anyhow::anyhow!("missing credentials")))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("missing credentials"), "{err}");
    }

    #[test]
    fn list_command_parses_include_fields_flag() {
        let cmd = ListCommand::try_parse_from(["list", "PROJ-1", "--include-fields", "-o", "yaml"])
            .unwrap();
        assert_eq!(cmd.key, "PROJ-1");
        assert!(cmd.include_fields);
        assert!(matches!(cmd.output, OutputFormat::Yaml));
    }

    #[tokio::test]
    async fn run_execute_transition_by_name() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "transitions": [
                        {"id": "11", "name": "In Progress"},
                        {"id": "21", "name": "Done"}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(
            run_execute_transition(&client, "PROJ-1", "Done", &[], None, None)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_execute_transition_resolve_not_found() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "transitions": [{"id": "11", "name": "In Progress"}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_execute_transition(&client, "PROJ-1", "Nonexistent", &[], None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("No transition matching"));
    }

    /// Mounts an expanded-transitions GET whose "Resolve" transition (id 21)
    /// carries the given screen fields, and PROJ-1's project as a software
    /// one, which a transition comment reads. A mock for that read mounted
    /// first takes its place.
    async fn mount_expanded_transitions(server: &wiremock::MockServer, fields: serde_json::Value) {
        mount_project_type(server, "PROJ-1", "software").await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .and(wiremock::matchers::query_param(
                "expand",
                "transitions.fields",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "transitions": [
                        {"id": "11", "name": "In Progress"},
                        {"id": "21", "name": "Resolve", "hasScreen": true, "fields": fields}
                    ]
                })),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    /// Mounts an expanded-transitions GET whose "Resolve" transition (id 21)
    /// has no screen, and PROJ-1's project as a software one, as
    /// [`mount_expanded_transitions`] does.
    async fn mount_screenless_transitions(server: &wiremock::MockServer) {
        mount_project_type(server, "PROJ-1", "software").await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .and(wiremock::matchers::query_param(
                "expand",
                "transitions.fields",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "transitions": [
                        {"id": "21", "name": "Resolve", "hasScreen": false, "fields": {}}
                    ]
                })),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    /// A screen field as Jira Cloud lists it. Cloud never lists `comment`.
    fn assignee_field() -> serde_json::Value {
        serde_json::json!({
            "assignee": {"name": "Assignee", "schema": {"type": "user", "system": "assignee"}}
        })
    }

    #[tokio::test]
    async fn run_execute_transition_refuses_a_set_field_name_given_twice() {
        // Issue #628: before any request.
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let set_fields = vec!["Severity=High".to_string(), "Severity=Low".to_string()];
        let err = run_execute_transition(&client, "PROJ-1", "Resolve", &set_fields, None, None)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("gives `Severity` more than once"),
            "{err}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_execute_transition_sends_resolution_and_set_field() {
        let server = wiremock::MockServer::start().await;
        mount_expanded_transitions(
            &server,
            serde_json::json!({
                "resolution": {"name": "Resolution", "schema": {"type": "resolution"}},
                "customfield_100": {
                    "name": "Severity",
                    "schema": {"type": "option"},
                    "allowedValues": [{"value": "High"}]
                }
            }),
        )
        .await;
        // The transition POST must carry both resolved fields.
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "transition": {"id": "21"},
                "fields": {
                    "resolution": {"name": "Fixed"},
                    "customfield_100": {"value": "High"}
                }
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let set_fields = vec!["Severity=High".to_string()];
        assert!(run_execute_transition(
            &client,
            "PROJ-1",
            "Resolve",
            &set_fields,
            Some("Fixed"),
            None
        )
        .await
        .is_ok());
    }

    #[tokio::test]
    async fn run_execute_transition_clears_a_select_with_an_empty_value() {
        // Issue #414: `Severity=` was refused before the request.
        let server = wiremock::MockServer::start().await;
        mount_expanded_transitions(
            &server,
            serde_json::json!({
                "customfield_100": {"name": "Severity", "schema": {"type": "option",
                    "custom": "com.atlassian.jira.plugin.system.customfieldtypes:select"},
                    "allowedValues": [{"value": "High"}]}
            }),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "transition": {"id": "21"},
                "fields": {"customfield_100": null}
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let set_fields = vec!["Severity=".to_string()];
        run_execute_transition(&client, "PROJ-1", "Resolve", &set_fields, None, None)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_execute_transition_sets_a_user_field_by_account_id() {
        // Issue #374. The account ID is invented.
        let id = "123456:00000000-0000-0000-0000-00000000000d";
        let server = wiremock::MockServer::start().await;
        mount_expanded_transitions(
            &server,
            serde_json::json!({
                "customfield_20": {"name": "Reviewer", "schema": {"type": "user",
                    "custom": "com.atlassian.jira.plugin.system.customfieldtypes:userpicker"}}
            }),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "transition": {"id": "21"},
                "fields": {"customfield_20": {"accountId": id}}
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let set_fields = vec![format!("Reviewer={id}")];
        run_execute_transition(&client, "PROJ-1", "Resolve", &set_fields, None, None)
            .await
            .unwrap();
    }

    /// Mounts the v2 transitions of `PROJ-1`, as Server and Data Center list
    /// them: one with a user picker, a multi-user picker and a text field.
    async fn mount_server_dc_user_screen(server: &wiremock::MockServer) {
        let types = "com.atlassian.jira.plugin.system.customfieldtypes";
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/2/issue/PROJ-1/transitions",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "transitions": [{"id": "21", "name": "Resolve", "hasScreen": true,
                        "fields": {
                            "customfield_20": {"name": "Reviewer", "schema": {
                                "type": "user", "custom": format!("{types}:userpicker")}},
                            "customfield_21": {"name": "Approvers", "schema": {
                                "type": "array", "items": "user",
                                "custom": format!("{types}:multiuserpicker")}},
                            "customfield_30": {"name": "Raw", "schema": {
                                "type": "string", "custom": format!("{types}:textfield")}}
                        }}]
                })),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_pat_transition_sets_user_fields_by_user_name() {
        let server = wiremock::MockServer::start().await;
        mount_server_dc_user_screen(&server).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/2/issue/PROJ-1/transitions",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "transition": {"id": "21"},
                "fields": {
                    "customfield_20": {"name": "jsmith"},
                    "customfield_21": [{"name": "ann"}, {"name": "bob"}]
                }
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = crate::test_support::pat_client(&server.uri());
        let set_fields = vec![
            "Reviewer=jsmith".to_string(),
            "Approvers=ann,bob".to_string(),
        ];

        let mut out = Vec::new();
        run_preview_transition(
            &client,
            "PROJ-1",
            "Resolve",
            &set_fields,
            None,
            None,
            &mut out,
        )
        .await
        .unwrap();
        let shown = String::from_utf8(out).unwrap();
        assert!(
            shown.contains("POST /rest/api/2/issue/PROJ-1/transitions"),
            "{shown}"
        );
        assert!(shown.contains("\"name\": \"jsmith\""), "{shown}");
        assert!(!shown.contains("accountId"), "{shown}");

        run_execute_transition(&client, "PROJ-1", "Resolve", &set_fields, None, None)
            .await
            .unwrap();
    }

    /// A ready-made object in a field that is not a user field is sent as it
    /// is, so one that names a user by account ID is still refused.
    #[tokio::test]
    async fn a_pat_transition_refuses_a_ready_made_account_id() {
        use crate::atlassian::jira_deployment::{ServerDcUnsupported, TRANSITION_USER_FIELD};
        let server = wiremock::MockServer::start().await;
        mount_server_dc_user_screen(&server).await;
        let client = crate::test_support::pat_client(&server.uri());
        let fields = std::collections::BTreeMap::from([(
            "customfield_30".to_string(),
            serde_json::json!({"accountId": "a1"}),
        )]);
        let err = client
            .do_transition_with_fields("PROJ-1", "21", &fields, None, None)
            .await
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<ServerDcUnsupported>(),
            Some(&ServerDcUnsupported {
                what: TRANSITION_USER_FIELD,
                gap: ServerDcGap::AccountIds
            }),
            "{err:#}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// A comment on a transition with a screen rides in the transition, with
    /// no separate comment POST, whatever fields the screen lists: the
    /// screens Jira Cloud lists never include `comment`.
    #[tokio::test]
    async fn run_execute_transition_comment_in_body_when_the_transition_has_a_screen() {
        for fields in [assignee_field(), serde_json::json!({})] {
            let server = wiremock::MockServer::start().await;
            mount_expanded_transitions(&server, fields).await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path(
                    "/rest/api/3/issue/PROJ-1/transitions",
                ))
                .and(wiremock::matchers::body_json(serde_json::json!({
                    "transition": {"id": "21"},
                    "update": {"comment": [{"add": {"body": {
                        "type": "doc",
                        "version": 1,
                        "content": [{"type": "paragraph", "content": [
                            {"type": "text", "text": "all done"}
                        ]}]
                    }}}]}
                })))
                .respond_with(wiremock::ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;
            refuse_comment_post(&server).await;

            let client = mock_client(&server.uri());
            let out = run_execute_transition(
                &client,
                "PROJ-1",
                "Resolve",
                &[],
                None,
                comment("all done", None).as_ref(),
            )
            .await
            .unwrap();
            assert_eq!(out, "Transitioned PROJ-1 to \"Resolve\".\n");
        }
    }

    /// Mounts a comment POST that must not be sent.
    async fn refuse_comment_post(server: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(wiremock::ResponseTemplate::new(201))
            .expect(0)
            .mount(server)
            .await;
    }

    /// Runs a transition carrying an unrestricted comment that Jira answers
    /// with `response`, and returns the error chain. No separate comment is
    /// posted.
    async fn failed_transition_with_comment(response: wiremock::ResponseTemplate) -> String {
        let server = wiremock::MockServer::start().await;
        mount_expanded_transitions(&server, assignee_field()).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "update": {"comment": [{"add": {"body": {"type": "doc"}}}]}
            })))
            .respond_with(response)
            .mount(&server)
            .await;
        refuse_comment_post(&server).await;

        let client = mock_client(&server.uri());
        let err = run_execute_transition(
            &client,
            "PROJ-1",
            "Resolve",
            &[],
            None,
            comment("note", None).as_ref(),
        )
        .await
        .unwrap_err();
        format!("{err:#}")
    }

    const REFUSED_BOTH: &str = "the transition carried its comment, so Jira refused both: PROJ-1 \
                                was not transitioned and the comment was not added: ";

    /// A transition Jira refused with its comment in it leaves both undone,
    /// and says so.
    #[tokio::test]
    async fn a_refused_transition_carrying_its_comment_says_neither_applied() {
        let err = failed_transition_with_comment(
            wiremock::ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errorMessages": [],
                "errors": {"comment": "Invalid role level specified"}
            })),
        )
        .await;
        assert!(err.starts_with(REFUSED_BOTH), "{err}");
        assert!(err.contains("Invalid role level specified"), "{err}");

        // Rejected credentials change nothing either.
        let err = failed_transition_with_comment(
            wiremock::ResponseTemplate::new(401)
                .insert_header("X-Seraph-LoginReason", "AUTHENTICATED_FAILED"),
        )
        .await;
        assert!(err.starts_with(REFUSED_BOTH), "{err}");
    }

    /// A transition with its comment that Jira did not answer with a refusal
    /// may have been applied, so the error does not say it was not.
    #[tokio::test]
    async fn a_transition_carrying_its_comment_without_a_refusal_may_have_applied() {
        let err = failed_transition_with_comment(
            wiremock::ResponseTemplate::new(500).set_body_string("boom"),
        )
        .await;
        assert!(
            err.starts_with(
                "the transition carried its comment, and Jira did not confirm it: check PROJ-1's \
                 status and comments before trying again, since both may have been applied: "
            ),
            "{err}"
        );
    }

    /// A screenless transition that fails before its unrestricted comment is
    /// posted, or with no comment at all, keeps the error as it is.
    #[test]
    fn a_failed_screenless_transition_without_a_posted_comment_keeps_the_error() {
        let comment = comment("note", None);
        for comment in [comment.as_ref(), None] {
            let err = TransitionComment::transition_failed(
                comment,
                false,
                &CommentBefore::Nothing,
                "PROJ-1",
                anyhow::anyhow!("HTTP 400"),
            );
            assert_eq!(format!("{err:#}"), "HTTP 400");
        }
    }

    /// An error that is not Jira's answer to the transition does not say
    /// that Jira refused it.
    #[test]
    fn an_error_other_than_a_refusal_does_not_say_jira_refused() {
        let comment = comment("note", None);
        for err in [
            anyhow::anyhow!("connection reset"),
            AtlassianError::CredentialsNotFound {
                missing: Vec::new(),
                profile: None,
                nothing_set: true,
                ignored: Vec::new(),
            }
            .into(),
        ] {
            let err = TransitionComment::transition_failed(
                comment.as_ref(),
                true,
                &CommentBefore::Nothing,
                "PROJ-1",
                err,
            );
            assert!(
                err.to_string()
                    .contains("Jira did not confirm it: check PROJ-1's status"),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn run_execute_transition_comment_posted_separately_when_screenless() {
        let server = wiremock::MockServer::start().await;
        // No screen → the comment must fall back to a separate POST.
        mount_screenless_transitions(&server).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "transition": {"id": "21"}
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "c1"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(run_execute_transition(
            &client,
            "PROJ-1",
            "Resolve",
            &[],
            None,
            comment("note", None).as_ref()
        )
        .await
        .is_ok());
    }

    /// Issue rust-works/jiraiya#757: a transition comment on a Service
    /// Management project is public, and is warned of whether it rides in the
    /// transition or is posted on its own.
    #[tokio::test]
    async fn a_transition_comment_on_a_service_project_is_warned_of() {
        for on_screen in [true, false] {
            let server = wiremock::MockServer::start().await;
            mount_project_type(&server, "PROJ-1", "service_desk").await;
            if on_screen {
                mount_expanded_transitions(&server, assignee_field()).await;
            } else {
                mount_screenless_transitions(&server).await;
            }
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path(
                    "/rest/api/3/issue/PROJ-1/transitions",
                ))
                .respond_with(wiremock::ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
                .respond_with(
                    wiremock::ResponseTemplate::new(201)
                        .set_body_json(serde_json::json!({"id": "c1"})),
                )
                .expect(u64::from(!on_screen))
                .mount(&server)
                .await;

            let client = mock_client(&server.uri());
            let comment = comment("note", None);
            let (result, warned) = warnings::collect(run_execute_transition(
                &client,
                "PROJ-1",
                "Resolve",
                &[],
                None,
                comment.as_ref(),
            ))
            .await;
            result.unwrap();
            let [warning] = warned.as_slice() else {
                panic!("{warned:?}")
            };
            assert!(
                warning.contains("PROJ-1 is in a Jira Service Management project"),
                "{warning}"
            );
            assert!(
                warning.contains("run the transition without `--comment`"),
                "{warning}"
            );
        }
    }

    /// When the project type cannot be read, neither the transition nor its
    /// comment is sent. A transition with no comment does not read it.
    #[tokio::test]
    async fn an_unread_project_type_stops_a_transition_with_a_comment() {
        for on_screen in [true, false] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
                .respond_with(wiremock::ResponseTemplate::new(500))
                .mount(&server)
                .await;
            if on_screen {
                mount_expanded_transitions(&server, assignee_field()).await;
            } else {
                mount_screenless_transitions(&server).await;
            }
            refuse_transition_post(&server).await;
            refuse_comment_post(&server).await;

            let client = mock_client(&server.uri());
            let err = run_execute_transition(
                &client,
                "PROJ-1",
                "Resolve",
                &[],
                None,
                comment("note", None).as_ref(),
            )
            .await
            .unwrap_err();
            let err = format!("{err:#}");
            assert!(
                err.starts_with("the issue was not transitioned and the comment was not added: "),
                "{err}"
            );
            assert!(err.contains("could not tell whether PROJ-1"), "{err}");
        }
    }

    #[tokio::test]
    async fn execute_with_client_forwards_all_flags() {
        // Drives the `ExecuteCommand::execute` seam (the delegation covered by
        // no other test) with an injected client, exercising the full
        // set-field + resolution + comment path.
        let server = wiremock::MockServer::start().await;
        mount_expanded_transitions(
            &server,
            serde_json::json!({
                "resolution": {"name": "Resolution", "schema": {"type": "resolution"}}
            }),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "transition": {"id": "21"},
                "fields": {"resolution": {"name": "Fixed"}},
                "update": {"comment": [{"add": {"body": {"type": "doc"}}}]}
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let cmd = ExecuteCommand {
            key: "PROJ-1".to_string(),
            transition: "Resolve".to_string(),
            set_fields: vec![],
            resolution: Some("Fixed".to_string()),
            comment: Some("all done".to_string()),
            visibility: VisibilityArgs::default(),
            dry_run: false,
        };
        let client = mock_client(&server.uri());
        assert!(cmd
            .execute_with_client(&client, &mut Vec::new())
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn run_execute_transition_resolution_collision_errors() {
        let server = wiremock::MockServer::start().await;
        mount_expanded_transitions(
            &server,
            serde_json::json!({
                "resolution": {"name": "Resolution", "schema": {"type": "option"}}
            }),
        )
        .await;
        // No POST mock: resolution must fail before any request is sent.
        let client = mock_client(&server.uri());
        let set_fields = vec!["resolution=Done".to_string()];
        let err = run_execute_transition(
            &client,
            "PROJ-1",
            "Resolve",
            &set_fields,
            Some("Fixed"),
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("collides"));
    }

    /// Mounts a transition POST that must not be sent.
    async fn refuse_transition_post(server: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(0)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn run_execute_transition_screenless_refuses_a_field() {
        let server = wiremock::MockServer::start().await;
        mount_expanded_transitions(&server, serde_json::json!({})).await;
        refuse_transition_post(&server).await;

        let client = mock_client(&server.uri());
        let set_fields = vec!["Story point estimate=3".to_string()];
        let err = run_execute_transition(&client, "PROJ-1", "in progress", &set_fields, None, None)
            .await
            .unwrap_err();
        assert!(
            err.to_string().starts_with(
                "Transition \"In Progress\" has no screen, so it cannot set fields or a resolution"
            ),
            "{err}"
        );
    }

    #[tokio::test]
    async fn run_execute_transition_refuses_a_resolution_the_screen_lacks() {
        let server = wiremock::MockServer::start().await;
        mount_expanded_transitions(&server, assignee_field()).await;
        refuse_transition_post(&server).await;

        let client = mock_client(&server.uri());
        let err = run_execute_transition(&client, "PROJ-1", "Resolve", &[], Some("Done"), None)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Transition \"Resolve\" cannot set a resolution: its screen has no Resolution field"
        );
    }

    #[tokio::test]
    async fn run_execute_transition_checks_the_resolution_against_the_screen() {
        let server = wiremock::MockServer::start().await;
        mount_expanded_transitions(
            &server,
            serde_json::json!({
                "resolution": {
                    "name": "Resolution",
                    "schema": {"type": "resolution", "system": "resolution"},
                    "allowedValues": [
                        {"id": "1", "name": "Done"},
                        {"id": "2", "name": "Won't Do"}
                    ]
                }
            }),
        )
        .await;
        refuse_transition_post(&server).await;

        let client = mock_client(&server.uri());
        let err = run_execute_transition(&client, "PROJ-1", "Resolve", &[], Some("Fixed"), None)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Resolution 'Fixed' is not allowed by transition \"Resolve\". Allowed resolutions: \
             Done, Won't Do"
        );
    }

    #[tokio::test]
    async fn run_execute_transition_sends_the_resolution_in_the_screen_spelling() {
        let server = wiremock::MockServer::start().await;
        mount_expanded_transitions(
            &server,
            serde_json::json!({
                "resolution": {
                    "name": "Resolution",
                    "schema": {"type": "resolution", "system": "resolution"},
                    "allowedValues": [{"id": "2", "name": "Won't Do"}]
                }
            }),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "transition": {"id": "21"},
                "fields": {"resolution": {"name": "Won't Do"}}
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        run_execute_transition(&client, "PROJ-1", "Resolve", &[], Some("won't do"), None)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_execute_transition_unknown_field_lists_the_transition_screen() {
        let server = wiremock::MockServer::start().await;
        mount_expanded_transitions(
            &server,
            serde_json::json!({
                "customfield_100": {"name": "Severity", "schema": {"type": "string"}}
            }),
        )
        .await;
        refuse_transition_post(&server).await;

        let client = mock_client(&server.uri());
        let set_fields = vec!["Nope=1".to_string()];
        let err = run_execute_transition(&client, "PROJ-1", "Resolve", &set_fields, None, None)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Unknown custom field 'Nope'. Fields on the screen of transition \"Resolve\":\n  \
             customfield_100  Severity"
        );
    }

    // ── restricted transition comments ─────────────────────────────

    fn role(name: &str) -> JiraVisibility {
        JiraVisibility {
            ty: crate::atlassian::jira_types::JiraVisibilityType::Role,
            target: crate::atlassian::jira_types::JiraVisibilityTarget::Name(name.to_string()),
        }
    }

    /// A comment as Jira lists it: `text` in a paragraph, by `account`,
    /// restricted as `visibility` says.
    fn listed_comment(
        id: &str,
        account: &str,
        text: &str,
        visibility: Option<serde_json::Value>,
    ) -> serde_json::Value {
        let mut comment = serde_json::json!({
            "id": id,
            "author": {"displayName": "Someone", "accountId": account},
            "created": "2026-01-01T00:00:00.000+0000",
            "body": {"type": "doc", "version": 1, "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": text}]}
            ]}
        });
        if let Some(v) = visibility {
            comment["visibility"] = v;
        }
        comment
    }

    fn admins() -> serde_json::Value {
        serde_json::json!({"type": "role", "value": "Administrators", "identifier": "Administrators"})
    }

    /// Mounts what a restricted comment on the transition screen reads and
    /// sends: the caller, the newest comment before (`before`), the
    /// transition (whose comment must carry the restriction), and the newest
    /// comments after (`after`).
    async fn mount_on_screen_restricted(
        server: &wiremock::MockServer,
        before: Vec<serde_json::Value>,
        after: Vec<serde_json::Value>,
    ) {
        mount_expanded_transitions(server, assignee_field()).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/myself"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"displayName": "Me", "accountId": "me"})),
            )
            .expect(1)
            .mount(server)
            .await;
        for (max, comments) in [("1", before), ("100", after)] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
                .and(wiremock::matchers::query_param("orderBy", "-created"))
                .and(wiremock::matchers::query_param("maxResults", max))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"comments": comments})),
                )
                .expect(1)
                .mount(server)
                .await;
        }
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "transition": {"id": "21"},
                "update": {"comment": [{"add": {
                    "body": {"type": "doc"},
                    "visibility": {"type": "role", "value": "Administrators"}
                }}]}
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(server)
            .await;
    }

    async fn run_restricted(server: &wiremock::MockServer, text: &str) -> Result<String> {
        let client = mock_client(&server.uri());
        let comment = comment(text, Some(role("Administrators")));
        run_execute_transition(&client, "PROJ-1", "Resolve", &[], None, comment.as_ref()).await
    }

    #[tokio::test]
    async fn a_restricted_comment_rides_in_the_transition_and_is_reported() {
        let server = wiremock::MockServer::start().await;
        let old = listed_comment("9", "me", "all done", None);
        mount_on_screen_restricted(
            &server,
            vec![old.clone()],
            vec![
                listed_comment("11", "someone-else", "all done", None),
                listed_comment("10", "me", "all done", Some(admins())),
                old,
            ],
        )
        .await;
        let out = run_restricted(&server, "all done").await.unwrap();
        assert_eq!(
            out,
            "Transitioned PROJ-1 to \"Resolve\".\n\
             Comment 10 added to PROJ-1 (restricted to role Administrators).\n"
        );
    }

    #[tokio::test]
    async fn a_restriction_jira_dropped_from_the_transition_comment_is_an_error() {
        let server = wiremock::MockServer::start().await;
        mount_on_screen_restricted(
            &server,
            vec![],
            vec![listed_comment("10", "me", "all done", None)],
        )
        .await;
        let err = format!(
            "{:#}",
            run_restricted(&server, "all done").await.unwrap_err()
        );
        assert!(
            err.starts_with("Transitioned PROJ-1 to \"Resolve\", but its comment needs attention"),
            "{err}"
        );
        assert!(
            err.contains("Jira added comment 10 to PROJ-1 but did not restrict it"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_different_restriction_on_the_transition_comment_is_an_error() {
        let server = wiremock::MockServer::start().await;
        let developers = serde_json::json!({"type": "role", "value": "Developers"});
        mount_on_screen_restricted(
            &server,
            vec![],
            vec![listed_comment("10", "me", "all done", Some(developers))],
        )
        .await;
        let err = format!(
            "{:#}",
            run_restricted(&server, "all done").await.unwrap_err()
        );
        assert!(
            err.contains(
                "Jira added comment 10 to PROJ-1 but restricted it to role Developers, not role \
                 Administrators, so people it was meant to be hidden from"
            ),
            "{err}"
        );
    }

    /// Only a comment newer than the one before, by the caller, with the
    /// same text is the transition's.
    #[tokio::test]
    async fn a_transition_comment_that_cannot_be_found_is_an_error() {
        let server = wiremock::MockServer::start().await;
        let old = listed_comment("9", "me", "all done", Some(admins()));
        let mut unreadable = listed_comment("12", "me", "all done", Some(admins()));
        unreadable["body"] = serde_json::json!("not a document");
        mount_on_screen_restricted(
            &server,
            vec![old.clone()],
            vec![
                unreadable,
                listed_comment("11", "someone-else", "all done", Some(admins())),
                listed_comment("10", "me", "something else", Some(admins())),
                old,
                listed_comment("8", "me", "all done", Some(admins())),
            ],
        )
        .await;
        let err = format!(
            "{:#}",
            run_restricted(&server, "all done").await.unwrap_err()
        );
        assert!(
            err.contains(
                "the comment the transition added was not among the issue's 100 newest comments, \
                 so its restriction to role Administrators could not be confirmed; check it with \
                 `jira comment list`"
            ),
            "{err}"
        );
    }

    /// Mounts a screenless transition, answered with `status` and expected
    /// `times`, and the separate comment POST, which must carry the
    /// restriction and answers with `created`.
    async fn mount_screenless_restricted(
        server: &wiremock::MockServer,
        created: serde_json::Value,
        status: u16,
        times: u64,
    ) {
        mount_screenless_transitions(server).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "transition": {"id": "21"}
            })))
            .respond_with(wiremock::ResponseTemplate::new(status))
            .expect(times)
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "body": {"type": "doc"},
                "visibility": {"type": "role", "value": "Administrators"}
            })))
            .respond_with(wiremock::ResponseTemplate::new(201).set_body_json(created))
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_restricted_comment_is_posted_separately_when_screenless() {
        let server = wiremock::MockServer::start().await;
        let created = listed_comment("c1", "me", "note", Some(admins()));
        mount_screenless_restricted(&server, created, 204, 1).await;
        let out = run_restricted(&server, "note").await.unwrap();
        assert_eq!(
            out,
            "Transitioned PROJ-1 to \"Resolve\".\n\
             Comment c1 added to PROJ-1 (restricted to role Administrators).\n"
        );
    }

    /// The separate restricted comment is posted before the transition, so
    /// a restriction Jira dropped stops the transition, and the error says
    /// the comment exists.
    #[tokio::test]
    async fn a_restriction_jira_dropped_from_the_separate_comment_stops_the_transition() {
        let server = wiremock::MockServer::start().await;
        let created = listed_comment("c1", "me", "note", None);
        mount_screenless_restricted(&server, created, 204, 0).await;
        let err = format!("{:#}", run_restricted(&server, "note").await.unwrap_err());
        assert!(
            err.starts_with(
                "the transition's comment c1 was added first but not restricted as asked, so the \
                 issue was not transitioned; fix the comment's restriction or delete it: "
            ),
            "{err}"
        );
        assert!(
            err.contains("did not restrict it to role Administrators"),
            "{err}"
        );
    }

    /// A separate restricted comment Jira refuses stops the transition.
    #[tokio::test]
    async fn a_refused_separate_comment_stops_the_transition() {
        let server = wiremock::MockServer::start().await;
        mount_screenless_transitions(&server).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_json(
                serde_json::json!({"errorMessages": [], "errors": {"commentLevel": "Invalid role level specified"}}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        refuse_transition_post(&server).await;
        let err = format!("{:#}", run_restricted(&server, "note").await.unwrap_err());
        assert!(
            err.starts_with(
                "the transition's comment, added first, failed, so the issue was not transitioned: "
            ),
            "{err}"
        );
        assert!(err.contains("Invalid role level specified"), "{err}");
    }

    /// A separate restricted comment whose response is lost may exist, and
    /// the transition is still not run.
    #[tokio::test]
    async fn a_lost_separate_comment_is_not_said_to_have_failed() {
        let server = wiremock::MockServer::start().await;
        mount_screenless_transitions(&server).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1/comment"))
            .respond_with_err(|_: &wiremock::Request| {
                std::io::Error::from(std::io::ErrorKind::ConnectionReset)
            })
            .expect(1)
            .mount(&server)
            .await;
        refuse_transition_post(&server).await;
        let err = format!("{:#}", run_restricted(&server, "note").await.unwrap_err());
        assert!(
            err.starts_with(
                "the transition's comment, added first, may or may not have been added, so the \
                 issue was not transitioned: The comment may have been added to PROJ-1: "
            ),
            "{err}"
        );
    }

    /// A transition that fails after its restricted comment was posted says
    /// so.
    #[tokio::test]
    async fn a_failed_transition_names_the_comment_posted_before_it() {
        let server = wiremock::MockServer::start().await;
        let created = listed_comment("c1", "me", "note", Some(admins()));
        mount_screenless_restricted(&server, created, 400, 1).await;
        let err = format!("{:#}", run_restricted(&server, "note").await.unwrap_err());
        assert!(
            err.starts_with(
                "Comment c1 was added to PROJ-1 for the transition, but the transition failed; \
                 remove it with `jira comment delete` if it should not stay"
            ),
            "{err}"
        );
    }

    #[test]
    fn a_restriction_needs_a_comment() {
        for text in [None, Some("")] {
            for (caller, flag) in [(Caller::Cli, "(`--comment`)"), (Caller::Mcp, "(`comment`)")] {
                let err = TransitionComment::new(text, Some(role("Administrators")), caller)
                    .unwrap_err()
                    .to_string();
                assert!(
                    err.ends_with(&format!("give the comment too {flag}")),
                    "{err}"
                );
            }
        }
        assert!(TransitionComment::new(Some(""), None, Caller::Cli)
            .unwrap()
            .is_none());
    }

    /// Issue rust-works/jiraiya#633: a blank comment is refused before the
    /// transition, which could otherwise run and only then fail to post it.
    #[test]
    fn a_blank_comment_is_refused() {
        for text in ["   ", "\n", "---\ntype: jira\n---\n"] {
            for (caller, flag) in [(Caller::Cli, "`--comment`"), (Caller::Mcp, "`comment`")] {
                for visibility in [None, Some(role("Administrators"))] {
                    let err = TransitionComment::new(Some(text), visibility, caller)
                        .unwrap_err()
                        .to_string();
                    assert_eq!(
                        err,
                        format!(
                            "The comment body from {flag} is blank: it holds no text or other \
                             content, so nothing was sent"
                        ),
                        "{text:?}"
                    );
                }
            }
        }
    }

    /// The visibility flags parse into the restriction and require
    /// `--comment`.
    #[test]
    fn the_visibility_flags_require_a_comment() {
        let parse = |args: &[&str]| {
            ExecuteCommand::try_parse_from(["execute", "PROJ-1", "Done"].iter().chain(args))
        };
        let err = parse(&[
            "--visibility-type",
            "role",
            "--visibility-value",
            "Administrators",
        ])
        .err()
        .unwrap()
        .to_string();
        assert!(err.contains("--comment"), "{err}");
        let cmd = parse(&[
            "--comment",
            "note",
            "--visibility-type",
            "role",
            "--visibility-value",
            "Administrators",
        ])
        .unwrap();
        assert_eq!(
            cmd.visibility.into_visibility("comment").unwrap(),
            Some(role("Administrators"))
        );
    }

    // ── TransitionCommand variants ─────────────────────────────────

    #[test]
    fn transition_command_list_variant() {
        let cmd = TransitionCommand {
            command: TransitionSubcommands::List(ListCommand {
                key: "PROJ-1".to_string(),
                include_fields: false,
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(cmd.command, TransitionSubcommands::List(_)));
    }

    #[test]
    fn transition_command_execute_variant() {
        let cmd = TransitionCommand {
            command: TransitionSubcommands::Execute(ExecuteCommand {
                key: "PROJ-1".to_string(),
                transition: "Done".to_string(),
                set_fields: vec![],
                resolution: None,
                comment: None,
                visibility: VisibilityArgs::default(),
                dry_run: false,
            }),
        };
        assert!(matches!(cmd.command, TransitionSubcommands::Execute(_)));
    }

    #[tokio::test]
    async fn run_execute_transition_refuses_a_version_the_project_lacks() {
        // Issue #576.
        let server = wiremock::MockServer::start().await;
        mount_expanded_transitions(&server, crate::test_support::named_lists_screen()).await;
        crate::test_support::mount_project_values(&server).await;
        refuse_transition_post(&server).await;

        let client = mock_client(&server.uri());
        let set_fields = vec!["Fix versions=99".to_string()];
        let err = run_execute_transition(&client, "PROJ-1", "Resolve", &set_fields, None, None)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("project PROJ has no version with the ID 99"),
            "{err:#}"
        );
    }

    // ── dry run (rust-works/jiraiya#780) ───────────────────────────

    /// Mounts what a real transition of PROJ-1 with a comment reads and
    /// sends, on a Service Management project, with the "Resolve" transition
    /// on a screen or without one.
    async fn mount_service_transition(server: &wiremock::MockServer, on_screen: bool) {
        mount_project_type(server, "PROJ-1", "service_desk").await;
        if on_screen {
            mount_expanded_transitions(server, assignee_field()).await;
        } else {
            mount_screenless_transitions(server).await;
        }
        for (route, status, answer) in [
            ("/rest/api/3/issue/PROJ-1/transitions", 204, None),
            (
                "/rest/api/3/issue/PROJ-1/comment",
                201,
                Some(serde_json::json!({"id": "c1", "visibility": admins()})),
            ),
        ] {
            let mut response = wiremock::ResponseTemplate::new(status);
            if let Some(answer) = answer {
                response = response.set_body_json(answer);
            }
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path(route))
                .respond_with(response)
                .mount(server)
                .await;
        }
        for (route, answer) in [
            (
                "/rest/api/3/myself",
                serde_json::json!({"displayName": "Me", "accountId": "me"}),
            ),
            (
                "/rest/api/3/issue/PROJ-1/comment",
                serde_json::json!({"comments": []}),
            ),
        ] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(route))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(answer))
                .mount(server)
                .await;
        }
    }

    /// The writes `server` received, in order, with their bodies.
    async fn write_bodies(server: &wiremock::MockServer) -> Vec<(String, Value)> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() != "GET")
            .map(|r| {
                (
                    format!("{} {}", r.method, r.url.path()),
                    r.body_json().unwrap(),
                )
            })
            .collect()
    }

    /// The dry run shows the writes the transition then sends, in their order,
    /// with their bodies, warns as it does, and sends none of them.
    #[tokio::test]
    async fn a_dry_run_shows_the_writes_the_transition_sends() {
        for (on_screen, restriction) in [
            (true, None),
            (true, Some(role("Administrators"))),
            (false, None),
            (false, Some(role("Administrators"))),
        ] {
            let server = wiremock::MockServer::start().await;
            mount_service_transition(&server, on_screen).await;
            let client = mock_client(&server.uri());
            let restricted = restriction.is_some();
            let comment = comment("note", restriction);

            let (preview, warned) = warnings::collect(async {
                let (matched, resolved) =
                    resolve_execute_transition(&client, "PROJ-1", "resolve", &[], None).await?;
                TransitionPreview::new(&client, "PROJ-1", &matched, &resolved, comment.as_ref())
                    .await
            })
            .await;
            let preview = preview.unwrap();
            assert!(write_bodies(&server).await.is_empty());
            assert_eq!(warned.len(), 1, "{warned:?}");
            assert!(
                warned[0].contains("an ordinary comment is public"),
                "{warned:?}"
            );

            let server = wiremock::MockServer::start().await;
            mount_service_transition(&server, on_screen).await;
            let client = mock_client(&server.uri());
            // A restricted comment on the screen is not found afterwards among
            // the mocked comments; only what was sent matters here.
            let (_, sent_warnings) = warnings::collect(run_execute_transition(
                &client,
                "PROJ-1",
                "resolve",
                &[],
                None,
                comment.as_ref(),
            ))
            .await;
            assert_eq!(sent_warnings, warned);
            let planned: Vec<_> = preview
                .requests
                .iter()
                .map(|r| (format!("{} {}", r.method, r.path), r.body.clone()))
                .collect();
            assert_eq!(
                planned,
                write_bodies(&server).await,
                "on screen: {on_screen}, restricted: {restricted}"
            );

            let how = match (on_screen, restricted) {
                (true, _) => "would be sent in the transition request",
                (false, true) => "would be added separately, before it",
                (false, false) => "would be added separately, after it",
            };
            assert!(preview.outcome.contains(how), "{}", preview.outcome);
            assert_eq!(
                preview
                    .outcome
                    .contains("restricted to role Administrators"),
                restricted,
                "{}",
                preview.outcome
            );
            assert_eq!(
                preview.not_checked[1].contains("restriction"),
                restricted,
                "{:?}",
                preview.not_checked
            );
        }
    }

    #[tokio::test]
    async fn run_preview_transition_prints_the_requests_and_what_was_not_checked() {
        let server = wiremock::MockServer::start().await;
        mount_screenless_transitions(&server).await;
        refuse_transition_post(&server).await;
        let client = mock_client(&server.uri());
        let comment = comment("note", None);
        let mut out = Vec::new();
        run_preview_transition(
            &client,
            "PROJ-1",
            "21",
            &[],
            None,
            comment.as_ref(),
            &mut out,
        )
        .await
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.starts_with("PROJ-1 would be transitioned to \"Resolve\" (id: 21)."),
            "{out}"
        );
        let transition = out.find("\n\nPOST /rest/api/3/issue/PROJ-1/transitions\n{");
        let added = out.find("\n\nPOST /rest/api/3/issue/PROJ-1/comment\n{");
        assert!(transition.is_some() && added > transition, "{out}");
        assert!(
            out.ends_with(
                "\n\nNot checked: whether Jira accepts the transition: the workflow may require \
                 a field or refuse it\nNot checked: whether you may add the comment\n"
            ),
            "{out}"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// Without a comment the dry run reads no project type and warns of
    /// nothing; a field it cannot set is refused as the transition refuses it.
    #[tokio::test]
    async fn a_dry_run_resolves_fields_as_the_transition_does() {
        let server = wiremock::MockServer::start().await;
        mount_expanded_transitions(
            &server,
            serde_json::json!({
                "resolution": {"name": "Resolution", "schema": {"type": "resolution"}}
            }),
        )
        .await;
        let client = mock_client(&server.uri());
        let mut out = Vec::new();
        let (result, warned) = warnings::collect(run_preview_transition(
            &client,
            "PROJ-1",
            "Resolve",
            &[],
            Some("Fixed"),
            None,
            &mut out,
        ))
        .await;
        result.unwrap();
        assert!(warned.is_empty(), "{warned:?}");
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("\"Fixed\""), "{out}");
        assert!(!out.contains("comment"), "{out}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);

        let server = wiremock::MockServer::start().await;
        mount_screenless_transitions(&server).await;
        let client = mock_client(&server.uri());
        let err = run_preview_transition(
            &client,
            "PROJ-1",
            "Resolve",
            &[],
            Some("Fixed"),
            None,
            &mut Vec::new(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("screen"), "{err:#}");
    }

    #[tokio::test]
    async fn a_dry_run_fails_when_the_project_type_cannot_be_read() {
        let server = wiremock::MockServer::start().await;
        // Mounted first, so it answers in place of the helper's.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(wiremock::ResponseTemplate::new(500))
            .mount(&server)
            .await;
        mount_screenless_transitions(&server).await;
        let client = mock_client(&server.uri());
        let mut out = Vec::new();
        let err = run_preview_transition(
            &client,
            "PROJ-1",
            "Resolve",
            &[],
            None,
            comment("note", None).as_ref(),
            &mut out,
        )
        .await
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("could not tell whether PROJ-1"),
            "{err:#}"
        );
        assert!(out.is_empty());
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// The reads a restricted comment on the screen needs before the
    /// transition fail the dry run as they would fail the transition.
    #[tokio::test]
    async fn a_dry_run_makes_the_reads_the_transition_makes_first() {
        let server = wiremock::MockServer::start().await;
        mount_expanded_transitions(&server, assignee_field()).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/myself"))
            .respond_with(wiremock::ResponseTemplate::new(403))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let mut out = Vec::new();
        run_preview_transition(
            &client,
            "PROJ-1",
            "Resolve",
            &[],
            None,
            comment("note", Some(role("Administrators"))).as_ref(),
            &mut out,
        )
        .await
        .unwrap_err();
        assert!(out.is_empty());
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_dry_run_reports_a_failed_write() {
        let server = wiremock::MockServer::start().await;
        mount_screenless_transitions(&server).await;
        let client = mock_client(&server.uri());
        let mut writer = crate::test_support::failing_io::FailingWriter;
        let err =
            run_preview_transition(&client, "PROJ-1", "Resolve", &[], None, None, &mut writer)
                .await
                .unwrap_err();
        assert!(
            err.to_string().contains("simulated write failure"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn execute_with_dry_run_sends_no_write() {
        let server = wiremock::MockServer::start().await;
        mount_screenless_transitions(&server).await;
        let client = mock_client(&server.uri());
        let cmd = ExecuteCommand::try_parse_from([
            "execute",
            "PROJ-1",
            "Resolve",
            "--comment",
            "note",
            "--dry-run",
        ])
        .unwrap();
        cmd.execute_with_client(&client, &mut Vec::new())
            .await
            .unwrap();
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// Every argument of `transition execute --dry-run` reaches the body it
    /// previews.
    /// Issue rust-works/jiraiya#915: a dry run refuses what the call would.
    #[tokio::test]
    async fn execute_and_its_dry_run_refuse_an_attachment_image() {
        const IMAGE: &str = "![a](attachment:a.png)";
        let notes = format!("Notes={IMAGE}");
        for args in [["--comment", IMAGE], ["--set-field", notes.as_str()]] {
            for dry_run in [false, true] {
                let server = wiremock::MockServer::start().await;
                mount_expanded_transitions(
                    &server,
                    serde_json::json!({"customfield_100": {"name": "Notes", "schema": {
                        "type": "string",
                        "custom": "com.atlassian.jira.plugin.system.customfieldtypes:textarea"
                    }}}),
                )
                .await;
                let client = mock_client(&server.uri());
                let mut argv = vec!["execute", "PROJ-1", "Resolve"];
                argv.extend(args);
                if dry_run {
                    argv.push("--dry-run");
                }
                let cmd = ExecuteCommand::try_parse_from(argv).unwrap();
                let mut out = Vec::new();
                let err = cmd
                    .execute_with_client(&client, &mut out)
                    .await
                    .unwrap_err();

                assert!(format!("{err:#}").contains("`attachment:a.png`"), "{err:#}");
                assert!(out.is_empty());
                assert!(crate::test_support::writes_sent(&server).await.is_empty());
                // The comment is refused before any request; a field, once
                // the screen says it is rich text.
                if args[0] == "--comment" {
                    assert!(server.received_requests().await.unwrap().is_empty());
                    server.reset().await;
                }
            }
        }
    }

    #[tokio::test]
    async fn execute_with_dry_run_previews_every_argument() {
        let server = wiremock::MockServer::start().await;
        mount_expanded_transitions(
            &server,
            serde_json::json!({
                "resolution": {"name": "Resolution", "schema": {"type": "resolution"}},
                "customfield_100": {
                    "name": "Severity",
                    "schema": {"type": "option"},
                    "allowedValues": [{"value": "High"}]
                }
            }),
        )
        .await;
        // What a restricted comment on the screen reads first.
        for (route, answer) in [
            (
                "/rest/api/3/myself",
                serde_json::json!({"displayName": "Me", "accountId": "me"}),
            ),
            (
                "/rest/api/3/issue/PROJ-1/comment",
                serde_json::json!({"comments": []}),
            ),
        ] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(route))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(answer))
                .mount(&server)
                .await;
        }
        let client = mock_client(&server.uri());
        let cmd = ExecuteCommand::try_parse_from([
            "execute",
            "PROJ-1",
            "Resolve",
            "--set-field",
            "Severity=High",
            "--resolution",
            "Fixed",
            "--comment",
            "all done",
            "--visibility-type",
            "role",
            "--visibility-value",
            "Administrators",
            "--dry-run",
        ])
        .unwrap();
        let mut out = Vec::new();
        cmd.execute_with_client(&client, &mut out).await.unwrap();

        let out = String::from_utf8(out).unwrap();
        let (_, rest) = out
            .split_once("\n\nPOST /rest/api/3/issue/PROJ-1/transitions\n")
            .unwrap();
        let (body, _) = rest.split_once("\n\nNot checked: ").unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(body).unwrap(),
            serde_json::json!({
                "transition": {"id": "21"},
                "fields": {
                    "customfield_100": {"value": "High"},
                    "resolution": {"name": "Fixed"}
                },
                "update": {"comment": [{"add": {
                    "body": {"type": "doc", "version": 1, "content": [
                        {"type": "paragraph", "content": [{"type": "text", "text": "all done"}]}
                    ]},
                    "visibility": {"type": "role", "value": "Administrators"}
                }}]}
            })
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn run_execute_transition_looks_a_team_name_up() {
        // Issue rust-works/jiraiya#516.
        use crate::atlassian::jira_team::test_support::{team_meta, TEAM_ID};
        use crate::atlassian::jql_reference::test_support::mount_suggestions;

        let server = wiremock::MockServer::start().await;
        mount_expanded_transitions(
            &server,
            serde_json::json!({"customfield_10500": team_meta()}),
        )
        .await;
        mount_suggestions(
            &server,
            serde_json::json!([{"value": TEAM_ID, "displayName": "Platform"}]),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/transitions",
            ))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "fields": {"customfield_10500": TEAM_ID}
            })))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let set_fields = vec!["Team=Platform".to_string()];
        run_execute_transition(&client, "PROJ-1", "Resolve", &set_fields, None, None)
            .await
            .unwrap();
    }
}
