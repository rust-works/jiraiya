//! CLI commands for Jira Forms (ProForma) on issues.

use std::io::{BufRead, Write};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_form::{
    JiraForm, JiraFormAction, JiraFormAnswerInput, JiraFormAnswerPlan, JiraFormChoice,
    JiraFormSummary, JiraFormTransition,
};
use crate::cli::atlassian::format::{print_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_writeln};

/// Reads, answers, submits and reopens the forms on a JIRA issue (Jira Forms,
/// formerly ProForma).
#[derive(Parser)]
pub struct FormCommand {
    /// The form subcommand to execute.
    #[command(subcommand)]
    pub command: FormSubcommands,
}

/// Form subcommands.
#[derive(Subcommand)]
pub enum FormSubcommands {
    /// Lists the forms on an issue (mirrors the `jira_form_list` MCP tool).
    List(ListCommand),
    /// Shows a form's questions, choices and answers (mirrors the `jira_form_get` MCP tool).
    ///
    /// A question linked to a Jira field also shows what the field holds
    /// where that is no longer the form's answer.
    Get(GetCommand),
    /// Saves answers to an open form, without submitting it (mirrors the `jira_form_answer` MCP tool).
    ///
    /// Name each question by its ID, key or label. A choice is named by its
    /// label or ID, a user by account ID or `me`, a date as `YYYY-MM-DD`, a
    /// time as `HH:MM`, both as `"YYYY-MM-DD HH:MM"`, and a paragraph as
    /// markdown. Repeat `--answer` for one question to give several choices or
    /// users, or the levels of a cascading choice from the top. An empty
    /// value clears the answer. Attachment and Assets questions are answered
    /// in Jira.
    ///
    /// `--other` alone, on a question where several choices can be made, adds
    /// "other" to those already chosen. Where a question's choices cannot be
    /// listed, its values are sent unchecked, with a warning.
    ///
    /// Saving overwrites the previous answers, which Jira does not keep. It
    /// also writes every answer of a question linked to a Jira field to that
    /// field, including questions you did not name. You are asked first where
    /// that overwrites the field of a question you did not name or a field
    /// edited since the form was answered, empties a field, or writes over a
    /// value that could not be read.
    Answer(AnswerCommand),
    /// Submits an open form (mirrors the `jira_form_submit` MCP tool).
    ///
    /// Jira validates the answers, and takes what each linked Jira field holds
    /// then as that question's answer. A form can be set to lock when submitted,
    /// after which only a project admin can reopen it, and to attach a PDF of
    /// itself to the issue. Prompts for confirmation unless `--force` is
    /// passed.
    Submit(TransitionCommand),
    /// Reopens a submitted or locked form so that it can be changed (mirrors the `jira_form_reopen` MCP tool).
    ///
    /// A locked form needs the project's admin permission. Prompts for
    /// confirmation unless `--force` is passed.
    Reopen(TransitionCommand),
}

impl FormCommand {
    /// Executes the form command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            FormSubcommands::List(cmd) => cmd.execute().await,
            FormSubcommands::Get(cmd) => cmd.execute().await,
            FormSubcommands::Answer(cmd) => cmd.execute().await,
            FormSubcommands::Submit(cmd) => cmd.run(JiraFormAction::Submit).await,
            FormSubcommands::Reopen(cmd) => cmd.run(JiraFormAction::Reopen).await,
        }
    }
}

/// Lists the forms on an issue.
#[derive(Parser)]
pub struct ListCommand {
    /// Issue key (e.g. `PROJ-123`), or the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Fetches and displays the forms.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_list_forms(&client, &self.key, &self.output).await
    }
}

/// Shows one form.
#[derive(Parser)]
pub struct GetCommand {
    /// Issue key (e.g. `PROJ-123`), or the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// The form's ID, from `jira form list`.
    pub form_id: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl GetCommand {
    /// Fetches and displays the form.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_get_form(&client, &self.key, &self.form_id, &self.output).await
    }
}

/// Saves answers to a form.
#[derive(Parser)]
#[command(group(
    clap::ArgGroup::new("answers")
        .required(true)
        .multiple(true)
        .args(["answer", "other"]),
))]
pub struct AnswerCommand {
    /// Issue key (e.g. `PROJ-123`), or the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// The form's ID, from `jira form list`.
    pub form_id: String,

    /// An answer, as `QUESTION=VALUE`; an empty value clears it. Repeatable.
    #[arg(long, value_name = "QUESTION=VALUE")]
    pub answer: Vec<String>,

    /// Chooses the question's "other" choice with this text, as
    /// `QUESTION=TEXT`. Repeatable.
    #[arg(long, value_name = "QUESTION=TEXT")]
    pub other: Vec<String>,

    /// Skips the confirmation asked before a save that overwrites or empties a
    /// Jira field.
    #[arg(long)]
    pub force: bool,

    /// Checks the answers and prints what would be saved, without saving.
    #[arg(long)]
    pub dry_run: bool,
}

impl AnswerCommand {
    /// Checks and saves (or previews) the answers.
    pub async fn execute(self) -> Result<()> {
        let inputs = parse_answers(&self.answer, &self.other)?;
        let (client, _instance_url) = create_client()?;
        let mut reader = std::io::BufReader::new(std::io::stdin());
        let mut writer = std::io::stdout();
        run_answer_form(
            &client,
            &self.key,
            &self.form_id,
            &inputs,
            self.force,
            self.dry_run,
            &mut reader,
            &mut writer,
        )
        .await
    }
}

/// Submits or reopens a form.
#[derive(Parser)]
pub struct TransitionCommand {
    /// Issue key (e.g. `PROJ-123`), or the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    /// The form's ID, from `jira form list`.
    pub form_id: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be done without doing it.
    #[arg(long)]
    pub dry_run: bool,
}

impl TransitionCommand {
    /// Submits or reopens (or previews doing so).
    pub async fn run(self, action: JiraFormAction) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let mut reader = std::io::BufReader::new(std::io::stdin());
        let mut writer = std::io::stdout();
        run_transition_form(
            &client,
            &self.key,
            &self.form_id,
            action,
            self.force,
            self.dry_run,
            &mut reader,
            &mut writer,
        )
        .await
    }
}

/// Splits a `QUESTION=VALUE` argument.
fn split_pair<'a>(flag: &str, pair: &'a str) -> Result<(&'a str, &'a str)> {
    pair.split_once('=')
        .map(|(question, value)| (question.trim(), value))
        .filter(|(question, _)| !question.is_empty())
        .with_context(|| format!("{flag} takes QUESTION=VALUE, not {pair:?}"))
}

/// Gathers the `--answer` and `--other` arguments by question.
pub(crate) fn parse_answers(
    answers: &[String],
    other: &[String],
) -> Result<Vec<JiraFormAnswerInput>> {
    fn entry<'a>(
        inputs: &'a mut Vec<JiraFormAnswerInput>,
        question: &str,
    ) -> &'a mut JiraFormAnswerInput {
        let at = inputs
            .iter()
            .position(|input| input.question == question)
            .unwrap_or_else(|| {
                inputs.push(JiraFormAnswerInput {
                    question: question.to_string(),
                    ..JiraFormAnswerInput::default()
                });
                inputs.len() - 1
            });
        &mut inputs[at]
    }

    let mut inputs = Vec::new();
    let mut cleared = Vec::new();
    for pair in answers {
        let (question, value) = split_pair("--answer", pair)?;
        let input = entry(&mut inputs, question);
        if value.is_empty() {
            cleared.push(question);
        } else {
            input.values.push(value.to_string());
        }
    }
    for pair in other {
        let (question, text) = split_pair("--other", pair)?;
        if text.is_empty() {
            bail!("--other takes a text, not {pair:?}");
        }
        if entry(&mut inputs, question)
            .other
            .replace(text.to_string())
            .is_some()
        {
            bail!("--other is given twice for {question:?}");
        }
    }
    for question in cleared {
        let input = entry(&mut inputs, question);
        if !input.values.is_empty() || input.other.is_some() {
            bail!("{question:?} is both cleared and answered");
        }
    }
    Ok(inputs)
}

/// The list of forms as a table.
fn forms_listing(key: &str, forms: &[JiraFormSummary]) -> Listing {
    let rows = forms.iter().map(|form| {
        let status = if form.locked {
            "locked"
        } else if form.submitted {
            "submitted"
        } else {
            "open"
        };
        let visibility = form
            .internal
            .map(|internal| if internal { "internal" } else { "external" });
        vec![
            Cell::new(&form.id),
            Cell::new(&form.name),
            Cell::new(status),
            visibility.map_or_else(Cell::default, Cell::new),
            Cell::optional(form.updated.as_deref()),
        ]
    });
    Listing::new(
        Table::new([
            Column::new("ID"),
            Column::new("NAME"),
            Column::new("STATUS"),
            Column::new("VISIBILITY").when_filled(),
            Column::new("UPDATED"),
        ])
        .rows(rows),
    )
    .empty_text(format!("No forms on {}.", terminal::line(key)))
}

/// The choices of a question on one line, a cascading one by its path.
fn choice_labels(choices: &[JiraFormChoice]) -> String {
    fn walk(choices: &[JiraFormChoice], above: &str, into: &mut Vec<String>) {
        for choice in choices {
            let label = format!("{above}{}", choice.label);
            if choice.children.is_empty() {
                into.push(label);
            } else {
                walk(&choice.children, &format!("{label} > "), into);
            }
        }
    }
    let mut labels = Vec::new();
    walk(choices, "", &mut labels);
    labels.join(" | ")
}

/// One form as a table of its questions.
fn form_listing(form: &JiraForm) -> Listing {
    let rows = form.questions.iter().map(|q| {
        let field_now = match q.jira_field_value.as_deref() {
            _ if q.jira_field_unread => Some("(could not be read)"),
            Some("") => Some("(empty)"),
            value => value,
        };
        vec![
            Cell::new(&q.id),
            q.key.as_deref().map_or_else(Cell::default, Cell::new),
            Cell::new(&q.label),
            Cell::new(&q.kind),
            Cell::mark(q.required),
            Cell::optional(q.answer.as_deref()),
            Cell::new(choice_labels(&q.choices)),
            q.jira_field
                .as_deref()
                .map_or_else(Cell::default, Cell::new),
            field_now.map_or_else(Cell::default, Cell::new),
        ]
    });
    let table = Table::new([
        Column::new("ID"),
        Column::new("KEY").when_filled(),
        Column::new("QUESTION"),
        Column::new("TYPE"),
        Column::new("REQUIRED").when_filled(),
        Column::new("ANSWER"),
        Column::new("CHOICES").when_filled(),
        Column::new("JIRA FIELD").when_filled(),
        Column::new("FIELD NOW").when_filled(),
    ])
    .rows(rows);
    let mut about = format!(
        "Form \"{}\" ({}): {}, {}.",
        terminal::line(&form.name),
        terminal::line(&form.id),
        form.status.name(),
        form.visibility.name(),
    );
    if form.locks_on_submit {
        about.push_str(" Submitting locks it.");
    }
    if form.pdf_on_submit {
        about.push_str(" Submitting attaches a PDF to the issue.");
    }
    if form.has_conditions {
        about.push_str(" Conditions show or hide some questions, which are all listed.");
    }
    Listing::new(table)
        .empty_text("The form has no questions.")
        .note(about)
}

async fn run_list_forms(client: &AtlassianClient, key: &str, output: &OutputFormat) -> Result<()> {
    let forms = client.list_issue_forms(key).await?;
    print_listing(&forms, output, || forms_listing(key, &forms))
}

async fn run_get_form(
    client: &AtlassianClient,
    key: &str,
    form_id: &str,
    output: &OutputFormat,
) -> Result<()> {
    let form = client.get_issue_form(key, form_id).await?;
    print_listing(&form, output, || form_listing(&form))
}

/// A form and its issue, for a message.
fn form_on_issue(name: &str, id: &str, issue: &str) -> String {
    format!(
        "form \"{}\" ({}) on {}",
        terminal::line(name),
        terminal::line(id),
        terminal::line(issue)
    )
}

/// The changes of a save, one per line.
fn write_changes(plan: &JiraFormAnswerPlan, writer: &mut dyn Write) -> Result<()> {
    let shown = |value: &Option<String>| match value {
        Some(value) => terminal::line(value),
        None => "(none)".to_string(),
    };
    for change in &plan.changes {
        let field = change
            .jira_field
            .as_deref()
            .map(|field| {
                let was = match change.jira_field_value.as_deref() {
                    _ if change.jira_field_unread => "(could not be read)".to_string(),
                    Some("") => "(empty)".to_string(),
                    Some(value) => terminal::line(value),
                    None => "(not reported)".to_string(),
                };
                format!(
                    "  [writes Jira field {}, was: {was}]",
                    terminal::line(field)
                )
            })
            .unwrap_or_default();
        safe_writeln!(
            writer,
            "  {} {}: {} -> {}{field}",
            terminal::line(&change.id),
            terminal::line(&change.question),
            shown(&change.from),
            shown(&change.to),
        )?;
    }
    Ok(())
}

fn write_warnings(warnings: &[String], writer: &mut dyn Write) -> Result<()> {
    for warning in warnings {
        safe_writeln!(writer, "Warning: {}", terminal::line(warning))?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_answer_form(
    client: &AtlassianClient,
    key: &str,
    form_id: &str,
    inputs: &[JiraFormAnswerInput],
    force: bool,
    dry_run: bool,
    reader: &mut (dyn BufRead + Send),
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let plan = client.plan_form_answers(key, form_id, inputs).await?;
    let target = form_on_issue(&plan.form_name, &plan.form_id, &plan.issue);
    if dry_run {
        safe_writeln!(writer, "Would save to {target}:")?;
        write_changes(&plan, writer)?;
        write_warnings(&plan.warnings, writer)?;
        let body =
            serde_json::to_string_pretty(&plan.body).context("Failed to format the answers")?;
        let path = AtlassianClient::form_answers_path(&plan)?;
        safe_writeln!(writer, "PUT {path} (Forms API)\n{body}")?;
        return Ok(());
    }
    write_warnings(&plan.warnings, writer)?;
    if !plan.overwrites.is_empty() {
        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: "Save, overwriting the Jira field(s) above? [y/N] ",
                dry_run_message: "",
                force,
                dry_run: false,
            },
            reader,
            writer,
        )?;
        if outcome != GuardOutcome::Proceed {
            return Ok(());
        }
        // The form may have been submitted, or a field edited, while the
        // question waited, and Jira saves to a submitted form all the same.
        if !force {
            let again = client.plan_form_answers(key, form_id, inputs).await?;
            if again != plan {
                bail!(
                    "The form or its Jira fields changed while the question waited, so nothing \
                     was saved: run the command again to be asked about them as they are"
                );
            }
        }
    }
    let status = client.save_form_answers(&plan).await?;
    safe_writeln!(
        writer,
        "Saved {} answer(s) to {target}, which is {}:",
        plan.changes.len(),
        status.name()
    )?;
    write_changes(&plan, writer)?;
    Ok(())
}

/// What a dry run or a prompt says of a submit or reopen.
fn transition_lines(transition: &JiraFormTransition) -> String {
    let mut lines = format!(
        "{} {}, now {}.",
        match transition.action {
            JiraFormAction::Submit => "Would submit",
            JiraFormAction::Reopen => "Would reopen",
        },
        form_on_issue(
            &transition.form_name,
            &transition.form_id,
            &transition.issue
        ),
        transition.status.name()
    );
    for warning in &transition.warnings {
        lines.push_str("\nWarning: ");
        lines.push_str(&terminal::line(warning));
    }
    lines
}

#[allow(clippy::too_many_arguments)]
async fn run_transition_form(
    client: &AtlassianClient,
    key: &str,
    form_id: &str,
    action: JiraFormAction,
    force: bool,
    dry_run: bool,
    reader: &mut (dyn BufRead + Send),
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let transition = client.plan_form_transition(key, form_id, action).await?;
    let target = form_on_issue(
        &transition.form_name,
        &transition.form_id,
        &transition.issue,
    );
    if transition.unchanged {
        safe_writeln!(
            writer,
            "Nothing to do: {target} is already {}.",
            transition.status.name()
        )?;
        return Ok(());
    }
    let preview = if dry_run {
        let path = AtlassianClient::form_transition_path(&transition)?;
        format!("{}\nPUT {path} (Forms API)", transition_lines(&transition))
    } else {
        write_warnings(&transition.warnings, writer)?;
        String::new()
    };
    let verb = match action {
        JiraFormAction::Submit => "Submit",
        JiraFormAction::Reopen => "Reopen",
    };
    let outcome = guard_destructive_with_io(
        &GuardOptions {
            prompt: &format!("{verb} {target}? [y/N] "),
            dry_run_message: &preview,
            force,
            dry_run,
        },
        reader,
        writer,
    )?;
    if outcome != GuardOutcome::Proceed {
        return Ok(());
    }
    // The form or a linked field may have changed while the question waited,
    // and submitting takes what the fields hold.
    if !force {
        let again = client.plan_form_transition(key, form_id, action).await?;
        if again != transition {
            bail!(
                "The form or its Jira fields changed while the question waited, so nothing was \
                 sent: run the command again to be asked about them as they are"
            );
        }
    }
    let status = client.transition_form(&transition).await?;
    safe_writeln!(writer, "The {target} is now {}.", status.name())?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::io::Cursor;

    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::auth::test_util::EnvGuard;
    use crate::atlassian::jira_form::test_support::*;
    use crate::cli::atlassian::format::write_listing;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(ToString::to_string).collect()
    }

    fn inputs(answers: &[&str]) -> Vec<JiraFormAnswerInput> {
        parse_answers(&strings(answers), &[]).unwrap()
    }

    /// Runs a save with `answer` typed at the prompt.
    async fn answer(
        server: &MockServer,
        answers: &[&str],
        force: bool,
        dry_run: bool,
        typed: &str,
    ) -> String {
        let mut output = Vec::new();
        run_answer_form(
            &client(server),
            ISSUE,
            FORM,
            &inputs(answers),
            force,
            dry_run,
            &mut Cursor::new(typed.as_bytes().to_vec()),
            &mut output,
        )
        .await
        .unwrap();
        String::from_utf8(output).unwrap()
    }

    async fn change_status(
        server: &MockServer,
        action: JiraFormAction,
        force: bool,
        dry_run: bool,
        typed: &str,
    ) -> String {
        let mut output = Vec::new();
        run_transition_form(
            &client(server),
            ISSUE,
            FORM,
            action,
            force,
            dry_run,
            &mut Cursor::new(typed.as_bytes().to_vec()),
            &mut output,
        )
        .await
        .unwrap();
        String::from_utf8(output).unwrap()
    }

    async fn mount_save(server: &MockServer) {
        Mock::given(method("PUT"))
            .and(path(form_path("")))
            .respond_with(ResponseTemplate::new(200).set_body_json(form_body("o", "i", json!({}))))
            .mount(server)
            .await;
    }

    #[test]
    fn answers_are_gathered_by_question() {
        let parsed = parse_answers(
            &strings(&["multi=a", "short = x=y ", "multi=b", "date="]),
            &strings(&["radio=mine", "multi=more"]),
        )
        .unwrap();
        let found: Vec<(&str, Vec<&str>, Option<&str>)> = parsed
            .iter()
            .map(|i| {
                (
                    i.question.as_str(),
                    i.values.iter().map(String::as_str).collect(),
                    i.other.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            found,
            [
                ("multi", vec!["a", "b"], Some("more")),
                ("short", vec![" x=y "], None),
                ("date", vec![], None),
                ("radio", vec![], Some("mine")),
            ]
        );
    }

    #[test]
    fn arguments_that_say_nothing_clear_are_refused() {
        for (answers, other, message) in [
            (&["short"][..], &[][..], "QUESTION=VALUE"),
            (&["=x"], &[], "QUESTION=VALUE"),
            (&[], &["radio="], "takes a text"),
            (&[], &["radio=a", "radio=b"], "twice"),
            (&["q=a", "q="], &[], "both cleared and answered"),
            (&["q="], &["q=x"], "both cleared and answered"),
        ] {
            let error = parse_answers(&strings(answers), &strings(other)).unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
        }
    }

    fn rendered(listing: Listing, format: &OutputFormat) -> String {
        let mut out = Vec::new();
        write_listing(&Vec::<u8>::new(), format, &mut out, || listing).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[tokio::test]
    async fn the_listings_show_the_forms_and_a_forms_questions() {
        let server = MockServer::start().await;
        let mut body = form_body("o", "e", json!({"14": {"text": "Old"}}));
        body["design"]["settings"]["submit"] = json!({"lock": true, "pdf": true});
        body["design"]["conditions"] = json!({"c": {}});
        mount_tenant(&server).await;
        mount_get(&server, &form_path(""), body).await;
        mount_get(&server, &form_path("/externaldata"), external_body("")).await;
        let form = client(&server).get_issue_form(ISSUE, FORM).await.unwrap();

        let shown = rendered(form_listing(&form), &OutputFormat::Table);
        for part in [
            "Short text",
            "Fruit > Apple | Veg > Leek",
            "(empty)",
            "Form \"Intake\"",
            "open, external.",
            "locks it",
            "PDF",
            "Conditions",
        ] {
            assert!(shown.contains(part), "{part}: {shown}");
        }

        let summary = |submitted, locked, internal| JiraFormSummary {
            id: "f".to_string(),
            name: "Intake".to_string(),
            submitted,
            locked,
            internal,
            updated: None,
        };
        let forms = [
            summary(false, false, Some(true)),
            summary(true, false, Some(false)),
            summary(true, true, None),
        ];
        let shown = rendered(forms_listing(ISSUE, &forms), &OutputFormat::Table);
        for part in ["open", "submitted", "locked", "internal", "external"] {
            assert!(shown.contains(part), "{part}: {shown}");
        }
        let none = rendered(forms_listing(ISSUE, &[]), &OutputFormat::Table);
        assert!(none.contains("No forms on PROJ-1."), "{none}");
    }

    #[tokio::test]
    async fn list_and_get_read_the_issues_forms() {
        let server = MockServer::start().await;
        mount_form(&server, "o", "i", json!({}), "Title").await;
        mount_get(&server, &format!("{API}/issue/{ISSUE}/form"), json!([])).await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());

        for output in [OutputFormat::Table, OutputFormat::Jsonl] {
            FormCommand {
                command: FormSubcommands::List(ListCommand {
                    key: ISSUE.to_string(),
                    output: output.clone(),
                }),
            }
            .execute()
            .await
            .unwrap();
            FormCommand {
                command: FormSubcommands::Get(GetCommand {
                    key: ISSUE.to_string(),
                    form_id: FORM.to_string(),
                    output,
                }),
            }
            .execute()
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn dry_runs_from_the_command_line_send_nothing() {
        let server = MockServer::start().await;
        mount_form(&server, "o", "i", json!({}), "Title").await;
        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let transition = || TransitionCommand {
            key: ISSUE.to_string(),
            form_id: FORM.to_string(),
            force: false,
            dry_run: true,
        };

        for command in [
            FormSubcommands::Answer(AnswerCommand {
                key: ISSUE.to_string(),
                form_id: FORM.to_string(),
                answer: strings(&["short=x"]),
                other: Vec::new(),
                force: false,
                dry_run: true,
            }),
            FormSubcommands::Submit(transition()),
            FormSubcommands::Reopen(transition()),
        ] {
            FormCommand { command }.execute().await.unwrap();
        }
        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_dry_run_shows_the_changes_and_the_body() {
        let server = MockServer::start().await;
        mount_form(&server, "o", "i", json!({}), "Title").await;

        let shown = answer(&server, &["summary=New", "short=x"], false, true, "").await;

        for part in [
            "Would save to form \"Intake\"",
            "1 Short text: (none) -> x",
            "[writes Jira field summary, was: Title]",
            "Warning: Saving also writes",
            "\"answers\"",
        ] {
            assert!(shown.contains(part), "{part}: {shown}");
        }
        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_save_asks_only_before_overwriting_an_edited_field() {
        let server = MockServer::start().await;
        mount_form(
            &server,
            "o",
            "i",
            json!({"14": {"text": "Old title"}}),
            "Edited title",
        )
        .await;
        mount_save(&server).await;

        let declined = answer(&server, &["short=x"], false, false, "n\n").await;
        assert!(declined.contains("Cancelled."), "{declined}");
        assert!(writes(&server).await.is_empty());

        let agreed = answer(&server, &["short=x"], false, false, "y\n").await;
        assert!(agreed.contains("Saved 1 answer(s)"), "{agreed}");
        let forced = answer(&server, &["short=x"], true, false, "").await;
        assert!(!forced.contains("[y/N]"), "{forced}");
        // Naming the question does not allow writing over the edit unasked.
        let named = answer(&server, &["summary=x"], false, false, "n\n").await;
        assert!(named.contains("[y/N]"), "{named}");
        assert!(named.contains("Edited title becomes x"), "{named}");
        assert_eq!(writes(&server).await.len(), 2);
    }

    #[tokio::test]
    async fn a_form_submitted_while_the_question_waited_is_not_saved_to() {
        let server = MockServer::start().await;
        mount_tenant(&server).await;
        Mock::given(method("GET"))
            .and(path(form_path("")))
            .respond_with(ResponseTemplate::new(200).set_body_json(form_body(
                "o",
                "i",
                json!({"14": {"text": "Old title"}}),
            )))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        mount_get(
            &server,
            &form_path(""),
            form_body("s", "i", json!({"14": {"text": "Old title"}})),
        )
        .await;
        mount_get(&server, &form_path("/externaldata"), external_body("New")).await;

        let error = run_answer_form(
            &client(&server),
            ISSUE,
            FORM,
            &inputs(&["short=x"]),
            false,
            false,
            &mut Cursor::new(b"y\n".to_vec()),
            &mut Vec::new(),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("submitted"), "{error}");
        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_field_edited_while_the_question_waited_is_not_overwritten() {
        let server = MockServer::start().await;
        mount_tenant(&server).await;
        mount_get(
            &server,
            &form_path(""),
            form_body("o", "i", json!({"14": {"text": "Old title"}})),
        )
        .await;
        Mock::given(method("GET"))
            .and(path(form_path("/externaldata")))
            .respond_with(ResponseTemplate::new(200).set_body_json(external_body("First")))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        mount_get(
            &server,
            &form_path("/externaldata"),
            external_body("Second"),
        )
        .await;

        let error = run_answer_form(
            &client(&server),
            ISSUE,
            FORM,
            &inputs(&["short=x"]),
            false,
            false,
            &mut Cursor::new(b"y\n".to_vec()),
            &mut Vec::new(),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("nothing was saved"), "{error}");
        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_field_edited_while_a_submit_waited_stops_it() {
        let server = MockServer::start().await;
        mount_tenant(&server).await;
        mount_get(
            &server,
            &form_path(""),
            form_body("o", "i", json!({"14": {"text": "Old title"}})),
        )
        .await;
        Mock::given(method("GET"))
            .and(path(form_path("/externaldata")))
            .respond_with(ResponseTemplate::new(200).set_body_json(external_body("Old title")))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        mount_get(
            &server,
            &form_path("/externaldata"),
            external_body("Edited"),
        )
        .await;

        let error = run_transition_form(
            &client(&server),
            ISSUE,
            FORM,
            JiraFormAction::Submit,
            false,
            false,
            &mut Cursor::new(b"y\n".to_vec()),
            &mut Vec::new(),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("nothing was sent"), "{error}");
        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn submit_and_reopen_ask_first() {
        let server = MockServer::start().await;
        mount_form(&server, "o", "i", json!({}), "Title").await;
        Mock::given(method("PUT"))
            .and(path(form_path("/action/submit")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "locked"})))
            .mount(&server)
            .await;

        let dry = change_status(&server, JiraFormAction::Submit, true, true, "").await;
        assert!(dry.contains("Would submit"), "{dry}");
        assert!(dry.contains("/action/submit (Forms API)"), "{dry}");
        assert!(dry.contains("Warning: No answer"), "{dry}");
        let declined = change_status(&server, JiraFormAction::Submit, false, false, "n\n").await;
        assert!(declined.contains("Cancelled."), "{declined}");
        assert!(writes(&server).await.is_empty());

        let done = change_status(&server, JiraFormAction::Submit, false, false, "y\n").await;
        assert!(done.contains("is now locked."), "{done}");
        let unchanged = change_status(&server, JiraFormAction::Reopen, false, false, "").await;
        assert!(unchanged.contains("already open"), "{unchanged}");
        assert_eq!(writes(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn a_submitted_form_can_be_reopened() {
        let server = MockServer::start().await;
        mount_form(&server, "s", "i", json!({}), "Title").await;
        Mock::given(method("PUT"))
            .and(path(form_path("/action/reopen")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "open"})))
            .mount(&server)
            .await;

        let dry = change_status(&server, JiraFormAction::Reopen, false, true, "").await;
        assert!(dry.contains("Would reopen"), "{dry}");
        let done = change_status(&server, JiraFormAction::Reopen, true, false, "").await;
        assert!(done.contains("is now open."), "{done}");
    }
}
