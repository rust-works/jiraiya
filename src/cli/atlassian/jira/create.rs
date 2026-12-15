//! CLI command for creating JIRA issues.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use clap::Parser;

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_validated::ValidatedAdfDocument;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::create::{
    create_planned_jira_issue, offline_create_fields, plan_create_fields, resolve_jira_create,
    CreateFields, DocumentSite, ResolvedJiraCreate,
};
use crate::atlassian::custom_fields::parse_set_fields;
use crate::atlassian::jira_create_check::check_create;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_marks::check_marks;
use crate::atlassian::pasted_url::offline_reason;
use crate::atlassian::section_view::refuse_view;
use crate::cli::atlassian::format::{ContentFormat, JiraContentFormat};
use crate::cli::atlassian::helpers::{
    create_client, print_create_dry_run, read_input, FieldPreview,
};
use crate::cli::atlassian::jira::wiki;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal::{safe_eprintln, safe_println};

/// `--help` epilogue documenting the fields accepted only via JFM frontmatter,
/// so they are discoverable without first triggering a runtime error.
const CREATE_AFTER_HELP: &str = "\
JFM FRONTMATTER (--format jfm):
  These fields are read from the document's YAML frontmatter. The flags above,
  when given, override the matching frontmatter field:
    project        project key (or derived from `key:` for an existing issue)
    summary        issue title
    issue_type     issue type (overridden by --type)
    parent         key of the parent issue (an epic, or a sub-task's parent)
    assignee       display name or email of one active user
    priority       priority name
    labels         list of labels
    custom_fields  map of custom field name -> value (overridden by --set-field)
    type           OPTIONAL, must be `jira`
    instance       OPTIONAL, NOT used for routing. The target instance comes
                   from --instance, else ATLASSIAN_INSTANCE_URL / settings.json.
                   A document from another site is refused when it gives the
                   parent (pass --set-field parent=<KEY> instead), and
                   otherwise created with a warning.
  `key` and `status` cannot be set on a new issue, and are noted in a warning, as
  are `custom_fields` the create cannot set, such as those of a `jira read
  --all-fields` document. Any other key, or a custom field name the site does not
  have, is rejected.

ADF INPUT (--format adf):
  The body is a raw ADF payload; supply --project and --summary as flags.";

/// Creates a new JIRA issue.
#[derive(Parser)]
#[command(after_help = CREATE_AFTER_HELP)]
pub struct CreateCommand {
    /// Input file containing JFM markdown or ADF JSON (reads from stdin if omitted or "-").
    pub file: Option<String>,

    /// Input format. `wiki` sends the input as it is, as the description of
    /// an issue of Jira Server or Data Center; --project and --summary are
    /// then required.
    #[arg(long, value_enum, default_value_t = JiraContentFormat::Jfm)]
    pub format: JiraContentFormat,

    /// Project key (e.g., "PROJ"). Overrides frontmatter.
    /// Also takes the project's URL.
    #[arg(long, value_parser = pasted_url::project_key)]
    pub project: Option<String>,

    /// Issue type (e.g., "Task", "Bug", "Story"). Overrides frontmatter.
    #[arg(long, value_name = "TYPE")]
    pub r#type: Option<String>,

    /// Issue summary/title. Overrides frontmatter.
    #[arg(long)]
    pub summary: Option<String>,

    /// Set a custom field inline, e.g. `--set-field "Story Points=5"`.
    /// Repeatable.
    ///
    /// Split on the FIRST `=`: NAME is everything before it (surrounding
    /// spaces trimmed), VALUE everything after — spaces, parentheses, and
    /// further `=` are kept verbatim, so only your shell's quoting is needed
    /// (e.g. `--set-field "Work Type=Product Features (Planned)"`).
    ///
    /// VALUE is text; the wire type follows the field's schema — option
    /// fields send `{"value": ...}`, number fields send the number, rich-text
    /// fields convert JFM markdown, and so on. Array fields (labels,
    /// components, versions) accept comma-separated values (`Labels=a,b,c`)
    /// or a list (`Labels=[a, b]`). A user-valued custom field takes an
    /// account ID (a list of them for a multi-user field), never a display
    /// name. A version picker takes a version's name or ID, and a
    /// components or versions list one for each value, sent as `{"id": ...}`.
    /// Time tracking takes `{originalEstimate: 2h, remainingEstimate: 1h}`,
    /// cascading selects take a parent option or `{value: Parent, child: Child}`
    /// (or IDs), and the Sprint field takes a positive numeric sprint ID. The
    /// Team field takes a team's ID or whole name; a name is refused when
    /// Jira may have cut off its list of teams for it, and a team created
    /// minutes ago (a second of the same name included) may not be listed yet,
    /// so the ID is the sure form. A sub-task has its parent's team whatever is
    /// given.
    ///
    /// NAME resolves against the project + issue-type create screen: a
    /// `customfield_<digits>` id matches first, otherwise the display name.
    /// The field must be on the create screen or the command errors listing
    /// the accepted fields; for option fields a value outside the allowed set
    /// is rejected up front, and for a component or version a name the screen
    /// does not list, or lists twice, an unlisted numeric ID the project does
    /// not have, and an archived version for Fix versions or Affects
    /// versions. Run `jiraiya jira project create-meta`
    /// to list accepted fields, their types, and allowed values. Overrides the
    /// document's value for the same field (a `custom_fields:` entry, body
    /// section or frontmatter key), whether the two give its name or its ID,
    /// and warns that the value was not applied. Setting the description this
    /// way needs an empty body, since the body is the description. `Summary`
    /// may give the summary instead of --summary, but not together with it.
    #[arg(long = "set-field", value_name = "NAME=VALUE")]
    pub set_fields: Vec<String>,

    /// Shows what would be sent without creating. Reads the site to check the
    /// issue type, the parent and the fields the create screen requires, and an
    /// assignee, a priority or custom fields; without credentials only the input
    /// is checked. With `--format wiki` only the input is checked: nothing is
    /// read from the site.
    #[arg(long)]
    pub dry_run: bool,
}

impl CreateCommand {
    /// Executes the create command.
    pub async fn execute(self) -> Result<()> {
        // The instance is resolved by `create_client()` — the global
        // `--instance` flag (propagated to JIRAIYA_INSTANCE) overrides
        // the configured one for every command, this one included (#1117).
        self.dispatch(|| create_client().map(|(client, _)| client))
            .await
    }

    /// Runs the command, building a client with `make_client` only when the
    /// chosen branch needs to talk to the API.
    pub(super) async fn dispatch<F>(self, make_client: F) -> Result<()>
    where
        F: FnOnce() -> Result<AtlassianClient>,
    {
        if self.format == JiraContentFormat::Wiki {
            return self.dispatch_wiki(make_client).await;
        }
        let params = self.resolve_params()?;

        if self.dry_run {
            return dry_run(&params, make_client).await;
        }

        let client = make_client()?;
        params.site.check(client.instance_url())?;
        run_create(&client, &params).await
    }

    /// `--format wiki`: the input is the description, as it is, and the rest
    /// comes from flags.
    async fn dispatch_wiki<F>(&self, make_client: F) -> Result<()>
    where
        F: FnOnce() -> Result<AtlassianClient>,
    {
        if !self.set_fields.is_empty() {
            anyhow::bail!("--set-field is only supported with --format jfm");
        }
        let project = self
            .project
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("--project is required with --format wiki"))?;
        let summary = self
            .summary
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("--summary is required with --format wiki"))?;
        let description = read_input(self.file.as_deref())?;
        let issue = wiki::NewWikiIssue {
            project,
            issue_type: self.r#type.as_deref().unwrap_or("Task"),
            summary,
            description: &description,
        };
        wiki::run_create(&issue, self.dry_run, make_client).await
    }

    /// Resolves creation parameters from input file and CLI flags.
    fn resolve_params(&self) -> Result<ResolvedJiraCreate> {
        let format = self.format.converted().ok_or_else(|| {
            anyhow::anyhow!("--format wiki is sent as it is, not resolved as a document")
        })?;
        let overrides: Vec<_> = parse_set_fields(&self.set_fields)?.into_iter().collect();
        match format {
            ContentFormat::Jfm => self.resolve_from_jfm(overrides),
            ContentFormat::Adf => {
                if !overrides.is_empty() {
                    anyhow::bail!(
                        "--set-field is only supported with --format jfm; ADF input takes a raw payload"
                    );
                }
                self.resolve_from_adf()
            }
        }
    }

    /// Resolves parameters from JFM input, with CLI flags as overrides.
    ///
    /// Frontmatter is optional: an input with no `---` block is treated
    /// entirely as the issue body, with all metadata sourced from flags
    /// (parity with the MCP `jira_create` tool). Resolution precedence is
    /// flags → frontmatter → derived/default.
    fn resolve_from_jfm(
        &self,
        overrides: Vec<(String, serde_norway::Value)>,
    ) -> Result<ResolvedJiraCreate> {
        let input = read_input(self.file.as_deref())?;
        let resolved = resolve_jira_create(
            &input,
            self.project.as_deref(),
            self.summary.as_deref(),
            self.r#type.as_deref(),
            overrides,
        )?;
        print_warnings(&resolved.warnings());
        Ok(resolved)
    }

    /// Resolves parameters from ADF input — all metadata must come from CLI flags.
    fn resolve_from_adf(&self) -> Result<ResolvedJiraCreate> {
        let input = read_input(self.file.as_deref())?;
        refuse_view(&input)?;
        let adf: AdfDocument =
            serde_json::from_str(&input).context("Failed to parse ADF JSON input")?;
        let adf = ValidatedAdfDocument::try_new(adf)?;
        check_marks(&adf)?;

        let project = self
            .project
            .clone()
            .ok_or_else(|| anyhow::anyhow!("--project is required when using ADF format"))?;

        let issue_type = self.r#type.clone().unwrap_or_else(|| "Task".to_string());

        let summary = self
            .summary
            .clone()
            .ok_or_else(|| anyhow::anyhow!("--summary is required when using ADF format"))?;

        Ok(ResolvedJiraCreate {
            project,
            issue_type,
            summary: Some(summary),
            summary_explicit: true,
            labels: vec![],
            adf,
            priority: None,
            parent: None,
            assignee: None,
            assignee_account_id: None,
            reporter_account_id: None,
            custom_scalars: BTreeMap::new(),
            source_ids: BTreeMap::new(),
            custom_sections: Vec::new(),
            set_fields: BTreeMap::new(),
            warn_overrides: true,
            shadowed: Vec::new(),
            notices: Vec::new(),
            site: DocumentSite::default(),
        })
    }
}

/// Prints each warning to standard error as a `warning: …` line.
fn print_warnings(warnings: &[String]) {
    for warning in warnings {
        safe_eprintln!("warning: {warning}");
    }
}

/// Shows the issue that would be created. With credentials, what depends on
/// the site is resolved against it, as the create would resolve it, and the
/// issue type, the parent and the required fields are checked
/// ([`check_create`]); without them only the input is checked.
async fn dry_run<F>(params: &ResolvedJiraCreate, make_client: F) -> Result<()>
where
    F: FnOnce() -> Result<AtlassianClient>,
{
    let lookup = params.needs_lookup();
    let client = match make_client() {
        Ok(client) => {
            client.require_jira_cloud("Creating a Jira issue", ServerDcGap::RichText)?;
            params.site.check(client.instance_url())?;
            Some(client)
        }
        // The rest of the input can still be checked offline.
        Err(err) => {
            let err = offline_reason(err)?;
            let mut unchecked = vec!["the issue type", "the parent", "required fields"];
            if lookup {
                unchecked.extend(["the priority", "assignee", "reporter", "custom fields"]);
            }
            if !params.site.instance.is_empty() {
                unchecked.push("the document's `instance`");
            }
            safe_eprintln!(
                "warning: the site was not read ({err:#}); not validated: {}",
                unchecked.join(", ")
            );
            None
        }
    };
    let resolved = match &client {
        Some(client) => {
            let plan = if lookup {
                let plan = plan_create_fields(client, params).await?;
                print_warnings(&plan.warnings);
                plan
            } else {
                CreateFields {
                    fields: offline_create_fields(params),
                    ..CreateFields::default()
                }
            };
            let issue = params.new_issue(&plan.fields, plan.screen.as_ref());
            let issue_type = check_create(client, &issue).await?;
            Some((issue_type, plan.fields))
        }
        None if lookup => None,
        None => Some((params.issue_type.clone(), offline_create_fields(params))),
    };
    if let Some((issue_type, fields)) = &resolved {
        return print_create_dry_run(
            &params.project,
            issue_type,
            params.summary_for(fields),
            params.description_adf(fields),
            params.labels_for(fields),
            FieldPreview::Resolved(fields),
        );
    }
    // The values as given, since they could not be checked.
    let unchecked = params.unchecked();
    print_warnings(&unchecked.warnings);
    print_create_dry_run(
        &params.project,
        &params.issue_type,
        Some(&unchecked_summary(params)),
        Some(&params.adf),
        &unchecked.labels,
        FieldPreview::Unchecked {
            scalars: &unchecked.values,
            sections: &unchecked.sections,
        },
    )
}

/// The summary a dry run shows when the site was not read: a `--set-field`
/// plainly named `summary` replaces the document's.
fn unchecked_summary(params: &ResolvedJiraCreate) -> String {
    let field = params
        .set_fields
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("summary"));
    match (field, &params.summary) {
        (Some((_, serde_norway::Value::String(text))), _) => text.clone(),
        (Some((_, value)), _) => serde_norway::to_string(value)
            .unwrap_or_default()
            .trim_end()
            .to_string(),
        (None, Some(summary)) => summary.clone(),
        (None, None) => "(not checked: no --set-field is plainly the summary)".to_string(),
    }
}

/// Resolves the fields that depend on the site, then creates the issue.
async fn run_create(client: &AtlassianClient, params: &ResolvedJiraCreate) -> Result<()> {
    // Refused first, so the reason is the create, not a lookup it needs.
    client.require_jira_cloud("Creating a Jira issue", ServerDcGap::RichText)?;
    let plan = plan_create_fields(client, params).await?;
    print_warnings(&plan.warnings);
    let issue_type = plan.issue_type(&params.issue_type);
    let result = create_planned_jira_issue(client, params, issue_type, &plan.fields).await?;

    safe_println!("{}", result.key);
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn create_command_struct_defaults() {
        let cmd = CreateCommand {
            file: None,
            format: JiraContentFormat::default(),
            project: None,
            r#type: None,
            summary: None,
            set_fields: vec![],
            dry_run: false,
        };
        assert!(cmd.file.is_none());
        assert!(cmd.project.is_none());
        assert!(!cmd.dry_run);
    }

    #[test]
    fn resolve_from_jfm_without_instance_frontmatter_succeeds() {
        // Issue #1051: `instance` is no longer a required frontmatter field;
        // a JFM doc that omits it must resolve rather than failing with
        // "missing field `instance`". Routing is independent of this field.
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        let content = "---\ntype: jira\nproject: PROJ\nsummary: No instance here\n---\n\nBody\n";
        fs::write(&file_path, content).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: None,
            r#type: None,
            summary: None,
            set_fields: vec![],
            dry_run: false,
        };

        let params = cmd.resolve_params().unwrap();
        assert_eq!(params.project, "PROJ");
        assert_eq!(params.summary.as_deref(), Some("No instance here"));
    }

    #[test]
    fn resolve_from_jfm_with_all_frontmatter() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        let content = "---\ntype: jira\ninstance: https://org.atlassian.net\nproject: PROJ\nsummary: My Title\nissue_type: Bug\nlabels:\n  - backend\n---\n\nBody text\n";
        fs::write(&file_path, content).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: None,
            r#type: None,
            summary: None,
            set_fields: vec![],
            dry_run: false,
        };

        let params = cmd.resolve_params().unwrap();
        assert_eq!(params.project, "PROJ");
        assert_eq!(params.issue_type, "Bug");
        assert_eq!(params.summary.as_deref(), Some("My Title"));
        assert_eq!(params.labels, vec!["backend"]);
    }

    #[test]
    fn resolve_from_jfm_project_from_key() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        let content = "---\ntype: jira\ninstance: https://org.atlassian.net\nkey: PROJ-123\nsummary: Existing issue\n---\n\nBody\n";
        fs::write(&file_path, content).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: None,
            r#type: None,
            summary: None,
            set_fields: vec![],
            dry_run: false,
        };

        let params = cmd.resolve_params().unwrap();
        assert_eq!(params.project, "PROJ");
    }

    #[test]
    fn cli_flags_override_frontmatter() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        let content = "---\ntype: jira\ninstance: https://org.atlassian.net\nproject: OLD\nsummary: Old Title\nissue_type: Bug\n---\n\nBody\n";
        fs::write(&file_path, content).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: Some("NEW".to_string()),
            r#type: Some("Story".to_string()),
            summary: Some("New Title".to_string()),
            set_fields: vec![],
            dry_run: false,
        };

        let params = cmd.resolve_params().unwrap();
        assert_eq!(params.project, "NEW");
        assert_eq!(params.issue_type, "Story");
        assert_eq!(params.summary.as_deref(), Some("New Title"));
    }

    #[test]
    fn resolve_from_jfm_rejects_invalid_adf_nesting() {
        // Issue #714: issue body that produces invalid ADF (panel→expand)
        // must be rejected at resolve time, before the API call.
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        let content = "---\ntype: jira\ninstance: https://org.atlassian.net\nkey: PROJ-1\nsummary: Bad\nproject: PROJ\nissue_type: Task\n---\n\n:::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::\n";
        fs::write(&file_path, content).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: None,
            r#type: None,
            summary: None,
            set_fields: vec![],
            dry_run: false,
        };
        let err = cmd.resolve_params().unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF nesting"));
        assert!(msg.contains("`expand` cannot be a child of `panel`"));
    }

    #[test]
    fn resolve_from_jfm_splits_strong_code_marks() {
        // Issue #1391 (previously #1047): a body with `**`text`**` used to be
        // rejected at resolve time because the text node carried both `strong`
        // and `code`. The converter now splits the marks into legal adjacent
        // runs, so resolve succeeds and the code run carries `code` alone.
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        let content = "---\ntype: jira\ninstance: https://org.atlassian.net\nproject: PROJ\nsummary: Ok\n---\n\nThis is **`bolded code`** in a sentence.\n";
        fs::write(&file_path, content).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: None,
            r#type: None,
            summary: None,
            set_fields: vec![],
            dry_run: false,
        };
        let params = cmd.resolve_params().unwrap();
        let runs = params.adf.content[0].content.as_ref().unwrap();
        let code_run = runs
            .iter()
            .find(|n| n.text.as_deref() == Some("bolded code"))
            .expect("code run present");
        let marks: Vec<&str> = code_run
            .marks
            .as_ref()
            .unwrap()
            .iter()
            .map(|m| m.mark_type.as_str())
            .collect();
        assert_eq!(marks, vec!["code"], "strong must be dropped from the run");
    }

    #[test]
    fn resolve_from_jfm_missing_project_errors() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        let content = "---\ntype: jira\ninstance: https://org.atlassian.net\nsummary: No project\n---\n\nBody\n";
        fs::write(&file_path, content).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: None,
            r#type: None,
            summary: None,
            set_fields: vec![],
            dry_run: false,
        };

        let err = cmd.resolve_params().unwrap_err();
        assert!(err.to_string().contains("Project key is required"));
    }

    #[test]
    fn resolve_from_adf_with_flags() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("body.json");
        let adf_json = r#"{"version":1,"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Hello"}]}]}"#;
        fs::write(&file_path, adf_json).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Adf,
            project: Some("PROJ".to_string()),
            r#type: Some("Bug".to_string()),
            summary: Some("Fix it".to_string()),
            set_fields: vec![],
            dry_run: false,
        };

        let params = cmd.resolve_params().unwrap();
        assert_eq!(params.project, "PROJ");
        assert_eq!(params.issue_type, "Bug");
        assert_eq!(params.summary.as_deref(), Some("Fix it"));
    }

    #[test]
    fn resolve_from_adf_refuses_a_mark_jira_refuses() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("body.json");
        let adf_json = r#"{"version":1,"type":"doc","content":[{"type":"rule","marks":[{"type":"breakout","attrs":{"mode":"wide"}}]}]}"#;
        fs::write(&file_path, adf_json).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Adf,
            project: Some("PROJ".to_string()),
            r#type: None,
            summary: Some("S".to_string()),
            set_fields: vec![],
            dry_run: true,
        };

        let err = cmd.resolve_params().expect_err("the body was taken");
        assert!(err.to_string().contains("`breakout` on a `rule`"), "{err}");
    }

    #[test]
    fn resolve_from_adf_missing_project_errors() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("body.json");
        let adf_json = r#"{"version":1,"type":"doc","content":[]}"#;
        fs::write(&file_path, adf_json).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Adf,
            project: None,
            r#type: None,
            summary: Some("Title".to_string()),
            set_fields: vec![],
            dry_run: false,
        };

        let err = cmd.resolve_params().unwrap_err();
        assert!(err.to_string().contains("--project is required"));
    }

    /// Runs `jira create --dry-run --set-field field` against a create screen
    /// with one option field, and returns its result with the requests made.
    async fn dry_run_with_field(field: &str) -> (Result<()>, Vec<wiremock::Request>) {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "customfield_10001": {
                    "name": "Flagged",
                    "schema": {"type": "array", "items": "option"},
                    "allowedValues": [{"value": "Impediment"}]
                }
            }),
        )
        .await;

        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        fs::write(&file_path, "Body\n").unwrap();
        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: Some("PROJ".to_string()),
            r#type: None,
            summary: Some("S".to_string()),
            set_fields: vec![field.to_string()],
            dry_run: true,
        };
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = cmd.dispatch(move || Ok(client)).await;
        (result, server.received_requests().await.unwrap())
    }

    #[tokio::test]
    async fn dry_run_checks_set_fields_against_the_create_screen() {
        let (result, requests) = dry_run_with_field("Flagged=Impediment").await;
        result.unwrap();
        // The create screen's two reads (issue types, then fields) and the
        // issue types for the type check, no POST.
        assert_eq!(requests.len(), 3);
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
    }

    #[tokio::test]
    async fn dry_run_rejects_a_value_the_create_would_reject() {
        for (field, wanted) in [
            ("Flagged=Bogus", "'Bogus' is not an allowed option"),
            ("Nope=1", "Unknown custom field 'Nope'"),
        ] {
            let (result, requests) = dry_run_with_field(field).await;
            let err = format!("{:#}", result.unwrap_err());
            assert!(err.contains(wanted), "{field}: {err}");
            assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
        }
    }

    /// `jira create --dry-run` of a body with `r#type` and `set_fields`,
    /// against a site with [`crate::test_support::HIERARCHY_TYPES`], where
    /// `PROJ-1` is a task and `PROJ-2` a sub-task.
    async fn dry_run_of_type(r#type: &str, set_fields: &[&str]) -> Result<()> {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_issue_types(&server, "PROJ").await;
        crate::test_support::mount_issue_place(&server, "PROJ-1", "Task").await;
        crate::test_support::mount_issue_place(&server, "PROJ-2", "Sub-task").await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/createmeta/PROJ/issuetypes/4",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "startAt": 0, "maxResults": 100, "total": 1, "fields": [{
                        "fieldId": "parent", "name": "Parent",
                        "schema": {"type": "issuelink", "system": "parent"}
                    }]
                })),
            )
            .mount(&server)
            .await;
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        fs::write(&file_path, "Body\n").unwrap();
        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: Some("PROJ".to_string()),
            r#type: Some(r#type.to_string()),
            summary: Some("S".to_string()),
            set_fields: set_fields.iter().map(ToString::to_string).collect(),
            dry_run: true,
        };
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = cmd.dispatch(move || Ok(client)).await;
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
        result
    }

    /// `jira create` of a body as a `sub-task`, in lower case, with
    /// `set_fields`, against a site whose `Sub-task` create screen requires
    /// `Team`.
    async fn create_requiring_team(
        set_fields: &[&str],
        dry_run: bool,
    ) -> (Result<()>, Vec<wiremock::Request>) {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Sub-task",
            serde_json::json!({
                "parent": {"name": "Parent", "schema": {"type": "issuelink", "system": "parent"}},
                "customfield_1": {"name": "Team", "required": true, "schema": {"type": "string"}}
            }),
        )
        .await;
        crate::test_support::mount_issue_place(&server, "PROJ-1", "Task").await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "100", "key": "PROJ-100", "self": "https://x/rest/api/3/issue/100"
                })),
            )
            .mount(&server)
            .await;
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        fs::write(&file_path, "Body\n").unwrap();
        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: Some("PROJ".to_string()),
            r#type: Some("sub-task".to_string()),
            summary: Some("S".to_string()),
            set_fields: set_fields.iter().map(ToString::to_string).collect(),
            dry_run,
        };
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let result = cmd.dispatch(move || Ok(client)).await;
        (result, server.received_requests().await.unwrap())
    }

    #[tokio::test]
    async fn a_dry_run_refuses_a_required_field_left_empty() {
        // Issue rust-works/jiraiya#673.
        let (result, requests) = create_requiring_team(&["parent=PROJ-1"], true).await;
        let err = result.unwrap_err().to_string();
        assert!(
            err.starts_with(
                "Project PROJ requires of a new Sub-task what this create leaves empty: \
                 \"Team\" (customfield_1)."
            ),
            "{err}"
        );
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
        let (result, _) = create_requiring_team(&["parent=PROJ-1", "Team=Red"], true).await;
        result.unwrap();
    }

    #[tokio::test]
    async fn a_create_with_a_field_takes_the_type_in_any_case_and_sends_the_sites_spelling() {
        // Issue rust-works/jiraiya#675.
        let (result, requests) = create_requiring_team(&["parent=PROJ-1", "Team=Red"], false).await;
        result.unwrap();
        let post = requests.iter().find(|r| r.method.as_str() == "POST");
        let body: serde_json::Value = post.unwrap().body_json().unwrap();
        assert_eq!(body["fields"]["issuetype"]["name"], "Sub-task", "{body}");
    }

    #[tokio::test]
    async fn a_real_create_leaves_the_required_fields_to_jira() {
        let (result, requests) = create_requiring_team(&["parent=PROJ-1"], false).await;
        result.unwrap();
        assert!(requests.iter().any(|r| r.method.as_str() == "POST"));
    }

    #[tokio::test]
    async fn a_dry_run_refuses_a_type_or_parent_the_create_would_be_refused_for() {
        // Issue #657.
        dry_run_of_type("Task", &[]).await.unwrap();
        dry_run_of_type("Sub-task", &["parent=PROJ-1"])
            .await
            .unwrap();
        for (r#type, set_fields, wanted) in [
            ("Subtask", &[][..], "Issue type \"Subtask\" not found"),
            ("Sub-task", &[], "a new Sub-task needs a parent"),
            (
                "Sub-task",
                &["parent=PROJ-2"],
                "PROJ-2 is a sub-task (Sub-task), and a sub-task cannot be a parent",
            ),
            (
                "Sub-task",
                &["parent=https://example.atlassian.net/browse/PROJ-1"],
                "`parent` takes an issue key, not a URL",
            ),
        ] {
            let err = dry_run_of_type(r#type, set_fields).await.unwrap_err();
            let err = format!("{err:#}");
            assert!(err.contains(wanted), "{set_fields:?}: {err}");
        }
    }

    #[tokio::test]
    async fn dry_run_without_custom_fields_works_without_credentials() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        fs::write(&file_path, "Body\n").unwrap();
        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: Some("PROJ".to_string()),
            r#type: Some("Sub-task".to_string()),
            summary: Some("S".to_string()),
            set_fields: vec![],
            dry_run: true,
        };
        cmd.dispatch(|| anyhow::bail!("no credentials configured"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn dry_run_with_custom_fields_works_without_credentials() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        fs::write(&file_path, "Body\n").unwrap();
        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: Some("PROJ".to_string()),
            r#type: None,
            summary: Some("S".to_string()),
            set_fields: vec!["Flagged=Bogus".to_string()],
            dry_run: true,
        };
        cmd.dispatch(|| anyhow::bail!("no credentials configured"))
            .await
            .unwrap();
    }

    #[test]
    fn resolve_from_adf_missing_summary_errors() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("body.json");
        let adf_json = r#"{"version":1,"type":"doc","content":[]}"#;
        fs::write(&file_path, adf_json).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Adf,
            project: Some("PROJ".to_string()),
            r#type: None,
            summary: None,
            set_fields: vec![],
            dry_run: false,
        };

        let err = cmd.resolve_params().unwrap_err();
        assert!(err.to_string().contains("--summary is required"));
    }

    #[test]
    fn default_issue_type_is_task() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        let content = "---\ntype: jira\ninstance: https://org.atlassian.net\nproject: PROJ\nsummary: Title\n---\n\nBody\n";
        fs::write(&file_path, content).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: None,
            r#type: None,
            summary: None,
            set_fields: vec![],
            dry_run: false,
        };

        let params = cmd.resolve_params().unwrap();
        assert_eq!(params.issue_type, "Task");
    }

    #[test]
    fn resolve_from_jfm_no_frontmatter_uses_flags() {
        // Issue #1050: a plain markdown body with no `---` block resolves all
        // metadata from flags (MCP `jira_create` parity).
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("body.md");
        fs::write(&file_path, "Just a plain markdown body.\n").unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: Some("PROJ".to_string()),
            r#type: Some("Story".to_string()),
            summary: Some("Flag-driven".to_string()),
            set_fields: vec![],
            dry_run: false,
        };

        let params = cmd.resolve_params().unwrap();
        assert_eq!(params.project, "PROJ");
        assert_eq!(params.issue_type, "Story");
        assert_eq!(params.summary.as_deref(), Some("Flag-driven"));
    }

    #[test]
    fn resolve_from_jfm_no_frontmatter_defaults_issue_type_to_task() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("body.md");
        fs::write(&file_path, "Body.\n").unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: Some("PROJ".to_string()),
            r#type: None,
            summary: Some("S".to_string()),
            set_fields: vec![],
            dry_run: false,
        };

        let params = cmd.resolve_params().unwrap();
        assert_eq!(params.issue_type, "Task");
    }

    #[test]
    fn resolve_from_jfm_no_frontmatter_missing_project_errors() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("body.md");
        fs::write(&file_path, "Body only.\n").unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: None,
            r#type: None,
            summary: Some("Has summary".to_string()),
            set_fields: vec![],
            dry_run: false,
        };

        let err = cmd.resolve_params().unwrap_err();
        assert!(err.to_string().contains("Project key is required"));
    }

    #[test]
    fn resolve_from_jfm_no_frontmatter_missing_summary_errors() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("body.md");
        fs::write(&file_path, "Body only.\n").unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: Some("PROJ".to_string()),
            r#type: None,
            summary: None,
            set_fields: vec![],
            dry_run: false,
        };

        let err = cmd.resolve_params().unwrap_err();
        assert!(err.to_string().contains("Summary is required"));
    }

    #[test]
    fn resolve_from_jfm_partial_frontmatter_without_instance_falls_back_to_flags() {
        // Issue #1050: frontmatter present but missing `instance` and
        // `summary` — previously a hard parse error. Now `instance` is
        // irrelevant to create and `summary` falls back to the flag, while
        // frontmatter-only fields (project, labels) are still honored.
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        let content = "---\ntype: jira\nproject: PROJ\nlabels:\n  - backend\n---\n\nBody\n";
        fs::write(&file_path, content).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: None,
            r#type: None,
            summary: Some("From flag".to_string()),
            set_fields: vec![],
            dry_run: false,
        };

        let params = cmd.resolve_params().unwrap();
        assert_eq!(params.project, "PROJ");
        assert_eq!(params.summary.as_deref(), Some("From flag"));
        assert_eq!(params.labels, vec!["backend"]);
    }

    #[test]
    fn dry_run_jfm_does_not_call_api() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        let content = "---\ntype: jira\ninstance: https://org.atlassian.net\nproject: PROJ\nsummary: Test\n---\n\nBody\n";
        fs::write(&file_path, content).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: None,
            r#type: None,
            summary: None,
            set_fields: vec![],
            dry_run: true,
        };

        // Not `execute`, which signs in with whatever the environment holds
        // and reads that site.
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(cmd.dispatch(|| anyhow::bail!("no credentials configured")))
            .unwrap();
    }

    #[test]
    fn dry_run_adf_does_not_call_api() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("body.json");
        let adf_json = r#"{"version":1,"type":"doc","content":[]}"#;
        fs::write(&file_path, adf_json).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Adf,
            project: Some("PROJ".to_string()),
            r#type: None,
            summary: Some("Test".to_string()),
            set_fields: vec![],
            dry_run: true,
        };

        // Not `execute`, which signs in with whatever the environment holds
        // and reads that site.
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(cmd.dispatch(|| anyhow::bail!("no credentials configured")))
            .unwrap();
    }

    #[test]
    fn confluence_frontmatter_errors() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("page.md");
        let content = "---\ntype: confluence\ninstance: https://org.atlassian.net\npage_id: '12345'\ntitle: Page\nspace_key: ENG\n---\n\nBody\n";
        fs::write(&file_path, content).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: None,
            r#type: None,
            summary: None,
            set_fields: vec![],
            dry_run: false,
        };

        let err = cmd.resolve_params().unwrap_err();
        assert!(err.to_string().contains("Confluence"));
    }

    // ── run_create ─────────────────────────────────────────────────

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    fn sample_params() -> ResolvedJiraCreate {
        ResolvedJiraCreate {
            project: "PROJ".to_string(),
            issue_type: "Task".to_string(),
            summary: Some("Test issue".to_string()),
            summary_explicit: true,
            labels: vec![],
            adf: ValidatedAdfDocument::empty(),
            priority: None,
            parent: None,
            assignee: None,
            assignee_account_id: None,
            reporter_account_id: None,
            custom_scalars: BTreeMap::new(),
            source_ids: BTreeMap::new(),
            custom_sections: Vec::new(),
            set_fields: BTreeMap::new(),
            warn_overrides: true,
            shadowed: Vec::new(),
            notices: Vec::new(),
            site: DocumentSite::default(),
        }
    }

    #[tokio::test]
    async fn run_create_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "100", "key": "PROJ-100", "self": "https://org.atlassian.net/rest/api/3/issue/100"
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(run_create(&client, &sample_params()).await.is_ok());
    }

    #[tokio::test]
    async fn execute_routes_create_to_instance_flag_url() {
        // Issue #1051: --instance routes the create request to the supplied
        // URL end-to-end. Covers execute()'s non-dry-run path (flag → client →
        // run_create) and proves the override actually targets that instance.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "100", "key": "PROJ-100", "self": "https://x/rest/api/3/issue/100"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("body.md");
        fs::write(&file_path, "Plain body.\n").unwrap();

        // Email/token from env; the instance comes from the `--instance`
        // flag, which `InstanceArg::apply` exports as
        // `JIRAIYA_INSTANCE` — here set directly to the mock server
        // (the `EnvGuard` snapshots and restores that var too). #1117.
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();
        std::env::set_var(crate::atlassian::auth::ATLASSIAN_EMAIL, "u@test.com");
        crate::test_support::redirect_home();
        std::env::set_var(crate::atlassian::auth::ATLASSIAN_API_TOKEN, "token");
        std::env::set_var(
            crate::atlassian::auth::ATLASSIAN_INSTANCE_OVERRIDE_ENV,
            server.uri(),
        );

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: Some("PROJ".to_string()),
            r#type: None,
            summary: Some("From flag".to_string()),
            set_fields: vec![],
            dry_run: false,
        };

        cmd.execute().await.unwrap();
    }

    #[tokio::test]
    async fn run_create_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Bad Request"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_create(&client, &sample_params()).await.unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    #[tokio::test]
    async fn run_create_with_custom_scalar_fetches_createmeta_and_merges_payload() {
        let server = wiremock::MockServer::start().await;

        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "customfield_10001": {
                    "name": "Planned / Unplanned Work",
                    "schema": {
                        "type": "option",
                        "custom": "com.atlassian.jira.plugin.system.customfieldtypes:select"
                    }
                }
            }),
        )
        .await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {
                    "project": {"key": "PROJ"},
                    "issuetype": {"name": "Task"},
                    "summary": "Test issue",
                    "description": {"version": 1, "type": "doc", "content": []},
                    "customfield_10001": {"value": "Unplanned"}
                }
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "100",
                    "key": "PROJ-100",
                    "self": "https://org.atlassian.net/rest/api/3/issue/100"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let mut params = sample_params();
        params.custom_scalars.insert(
            "Planned / Unplanned Work".to_string(),
            serde_norway::Value::String("Unplanned".to_string()),
        );
        run_create(&client, &params).await.unwrap();
    }

    /// Mounts a create screen with two version pickers (issue #404).
    async fn mount_version_screen(server: &wiremock::MockServer) {
        let picker = |name: &str| {
            serde_json::json!({
                "name": name,
                "schema": {
                    "type": "version",
                    "custom": "com.atlassian.jira.plugin.system.customfieldtypes:version"
                },
                "allowedValues": [
                    {"id": "10200", "name": "1.0"},
                    {"id": "10201", "name": "2.0"}
                ]
            })
        };
        crate::test_support::mount_create_screen(
            server,
            "PROJ",
            "Task",
            serde_json::json!({
                "customfield_30": picker("Target version"),
                "customfield_31": picker("Found in"),
            }),
        )
        .await;
    }

    #[tokio::test]
    async fn run_create_sets_version_pickers_by_name_or_id() {
        // Issue #404: from a document (as a read gives the version) and from
        // --set-field (by name), each sent by ID.
        let server = wiremock::MockServer::start().await;
        mount_version_screen(&server).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "fields": {
                    "customfield_30": {"id": "10201"},
                    "customfield_31": {"id": "10200"}
                }
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "100",
                    "key": "PROJ-100",
                    "self": "https://org.atlassian.net/rest/api/3/issue/100"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let mut params = sample_params();
        params.custom_scalars.insert(
            "Found in".to_string(),
            serde_norway::from_str("{id: '10200', name: '1.0', archived: false}").unwrap(),
        );
        params
            .set_fields
            .insert("Target version".to_string(), "2.0".into());
        run_create(&client, &params).await.unwrap();
    }

    #[tokio::test]
    async fn run_create_refuses_a_version_the_screen_does_not_list() {
        let server = wiremock::MockServer::start().await;
        mount_version_screen(&server).await;
        // No POST is mounted: the name is refused before the create.
        let client = mock_client(&server.uri());
        let mut params = sample_params();
        params
            .set_fields
            .insert("Target version".to_string(), "3.0".into());
        let err = run_create(&client, &params).await.unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("takes one of its versions"), "{msg}");
        assert!(msg.contains("\"3.0\" is not one of its options"), "{msg}");
    }

    #[tokio::test]
    async fn run_create_from_a_read_document_sends_components_and_versions_by_id() {
        // Issue #525: the lists a read gives were refused with `expected a
        // string array element`.
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        crate::test_support::mount_issue_with_named_lists(&server).await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            crate::test_support::named_lists_screen(),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(body_partial_json(serde_json::json!({
                "fields": {
                    "components": [{"id": "20"}, {"id": "21"}],
                    "fixVersions": [{"id": "11"}],
                    "versions": [{"id": "10"}]
                }
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "100",
                "key": "PROJ-100",
                "self": "https://example.atlassian.net/rest/api/3/issue/100"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let issue = client
            .get_issue_with_fields("PROJ-1", crate::atlassian::jira_types::FieldSelection::All)
            .await
            .unwrap();
        let read = crate::atlassian::document::issue_to_jfm_document(&issue, &server.uri())
            .unwrap()
            .render()
            .unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        fs::write(&file_path, read).unwrap();
        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: None,
            r#type: None,
            summary: None,
            set_fields: vec![],
            dry_run: false,
        };

        run_create(&client, &cmd.resolve_params().unwrap())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_create_from_a_read_document_keeps_number_like_names() {
        // Issue #575: the read quotes them, so a create sends the one read.
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        crate::test_support::mount_issue_with_number_like_names(&server).await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            crate::test_support::number_like_names_screen(),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(body_partial_json(serde_json::json!({
                "fields": crate::test_support::number_like_names_payload()
            })))
            .and(body_partial_json(serde_json::json!({
                "fields": {"summary": "2.10", "labels": ["2.10", "0x10"]}
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "100",
                "key": "PROJ-100",
                "self": "https://example.atlassian.net/rest/api/3/issue/100"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let issue = client
            .get_issue_with_fields("PROJ-1", crate::atlassian::jira_types::FieldSelection::All)
            .await
            .unwrap();
        let read = crate::atlassian::document::issue_to_jfm_document(&issue, &server.uri())
            .unwrap()
            .render()
            .unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        fs::write(&file_path, read).unwrap();
        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: None,
            r#type: None,
            summary: None,
            set_fields: vec![],
            dry_run: false,
        };

        run_create(&client, &cmd.resolve_params().unwrap())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_create_refuses_an_unquoted_decimal_before_the_create() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            crate::test_support::number_like_names_screen(),
        )
        .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        let refused = |frontmatter: &str, set_fields: &[&str]| {
            fs::write(
                &file_path,
                format!("---\ntype: jira\nproject: PROJ\nsummary: T\n{frontmatter}---\n\nBody\n"),
            )
            .unwrap();
            CreateCommand {
                file: Some(file_path.to_str().unwrap().to_string()),
                format: JiraContentFormat::Jfm,
                project: None,
                r#type: None,
                summary: None,
                set_fields: set_fields.iter().map(ToString::to_string).collect(),
                dry_run: false,
            }
            .resolve_params()
            .unwrap()
        };

        for (frontmatter, set_fields, name) in [
            (
                "custom_fields:\n  Fix versions: [2.10]\n",
                &[][..],
                "Fix versions",
            ),
            (
                "custom_fields:\n  Target version: 2.10\n",
                &[],
                "Target version",
            ),
            ("", &["Fix versions=[2.10]"], "Fix versions"),
            ("", &["Target version={name: 2.10}"], "Target version"),
            ("", &["Flags=[2.10]"], "Flags"),
            ("", &["Tags=[2.10]"], "Tags"),
        ] {
            let err = run_create(&client, &refused(frontmatter, set_fields))
                .await
                .unwrap_err();
            let err = format!("{err:#}");
            assert!(
                err.contains(&format!(
                    "the number 2.1 for field '{name}' must be written in quotes"
                )),
                "{frontmatter}{set_fields:?}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn run_create_sends_custom_values_as_written() {
        // Issues #593 and #594: `0x10`, `+5` and `True` were sent as 16, 5
        // and `true`, and a whole number for a text field as a number.
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            crate::test_support::typed_values_screen(),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .and(body_partial_json(serde_json::json!({"fields": {
                "customfield_1": 5,
                "customfield_10": "2024",
                "customfield_11": ["0x10", "+5", "True"]
            }})))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "id": "100",
                "key": "PROJ-100",
                "self": "https://example.atlassian.net/rest/api/3/issue/100"
            })))
            .expect(2)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");

        for (frontmatter, set_fields) in [
            (
                "custom_fields:\n  Points: +5\n  Code: 2024\n  Tags: [0x10, +5, True]\n",
                &[][..],
            ),
            ("", &["Points=+5", "Code=2024", "Tags=[0x10, +5, True]"][..]),
        ] {
            fs::write(
                &file_path,
                format!("---\ntype: jira\nproject: PROJ\nsummary: T\n{frontmatter}---\n\nBody\n"),
            )
            .unwrap();
            let command = CreateCommand {
                file: Some(file_path.to_str().unwrap().to_string()),
                format: JiraContentFormat::Jfm,
                project: None,
                r#type: None,
                summary: None,
                set_fields: set_fields.iter().map(ToString::to_string).collect(),
                dry_run: false,
            };
            run_create(&client, &command.resolve_params().unwrap())
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn run_create_refuses_a_field_given_twice_before_the_create() {
        // Issue #599: the later-sorting name won, with no warning.
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            crate::test_support::typed_values_screen(),
        )
        .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        let points = "`Points` and `customfield_1` both set field 'Points' (customfield_1)";
        let section = "---\n<!-- field: Notes (customfield_12) -->\n\nTheirs\n";

        for (frontmatter, body, set_fields, refusal) in [
            ("", "", &["Points=5", "customfield_1=8"][..], points),
            ("", "", &["customfield_1=5", "Points=8"][..], points),
            (
                "custom_fields:\n  Points: 5\n  customfield_1: 8\n",
                "",
                &[][..],
                points,
            ),
            (
                "custom_fields:\n  customfield_12: Mine\n",
                section,
                &[][..],
                "`customfield_12` and the body section `Notes` both set field 'Notes' \
                 (customfield_12)",
            ),
        ] {
            fs::write(
                &file_path,
                format!(
                    "---\ntype: jira\nproject: PROJ\nsummary: T\n{frontmatter}---\n\nBody\n\n{body}"
                ),
            )
            .unwrap();
            for dry_run in [false, true] {
                let command = CreateCommand {
                    file: Some(file_path.to_str().unwrap().to_string()),
                    format: JiraContentFormat::Jfm,
                    project: None,
                    r#type: None,
                    summary: None,
                    set_fields: set_fields.iter().map(ToString::to_string).collect(),
                    dry_run,
                };
                let params = command.resolve_params().unwrap();
                let err = if dry_run {
                    plan_create_fields(&client, &params).await.unwrap_err()
                } else {
                    run_create(&client, &params).await.unwrap_err()
                };
                let err = format!("{err:#}");
                assert!(err.contains(refusal), "{frontmatter}{set_fields:?}: {err}");
            }
        }
    }

    #[tokio::test]
    async fn run_create_without_custom_fields_skips_createmeta_call() {
        // If no custom fields are requested, create must not hit
        // /rest/api/3/issue/createmeta — only the POST to /issue.
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "100",
                    "key": "PROJ-100",
                    "self": "https://org.atlassian.net/rest/api/3/issue/100"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        // createmeta mock expects exactly 0 hits — wiremock will fail the
        // test if any unmatched GET lands.
        let client = mock_client(&server.uri());
        run_create(&client, &sample_params()).await.unwrap();
    }

    #[test]
    fn resolve_from_jfm_with_set_field_overrides_frontmatter() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        let content = "---\ntype: jira\ninstance: https://org.atlassian.net\nproject: PROJ\nsummary: T\ncustom_fields:\n  Priority: Low\n---\n\nBody\n";
        fs::write(&file_path, content).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: None,
            r#type: None,
            summary: None,
            set_fields: vec!["Priority=High".to_string()],
            dry_run: false,
        };

        let params = cmd.resolve_params().unwrap();
        // Kept apart, as the explicit value must apply.
        assert_eq!(
            params.set_fields.get("Priority"),
            Some(&serde_norway::Value::String("High".to_string()))
        );
    }

    #[test]
    fn a_set_field_name_given_twice_is_refused_during_resolve() {
        // Issue #628: before the input, which is not there, is read.
        let cmd = create_cmd(
            std::path::Path::new("no-such-file.md"),
            &["Team=A", "Team=B"],
            false,
        );
        let err = cmd.resolve_params().unwrap_err();
        assert!(
            err.to_string().contains("gives `Team` more than once"),
            "{err}"
        );
    }

    #[test]
    fn invalid_set_field_syntax_errors_during_resolve() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        let content = "---\ntype: jira\ninstance: https://org.atlassian.net\nproject: PROJ\nsummary: T\n---\n\nBody\n";
        fs::write(&file_path, content).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: None,
            r#type: None,
            summary: None,
            set_fields: vec!["no-equals".to_string()],
            dry_run: false,
        };

        let err = cmd.resolve_params().unwrap_err();
        assert!(err.to_string().contains("expected --set-field"));
    }

    #[test]
    fn resolve_from_adf_rejects_set_field() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("body.json");
        let adf_json = r#"{"version":1,"type":"doc","content":[]}"#;
        fs::write(&file_path, adf_json).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: JiraContentFormat::Adf,
            project: Some("PROJ".to_string()),
            r#type: None,
            summary: Some("T".to_string()),
            set_fields: vec!["Priority=High".to_string()],
            dry_run: false,
        };

        let err = cmd.resolve_params().unwrap_err();
        assert!(err.to_string().contains("--set-field is only supported"));
    }

    #[tokio::test]
    async fn run_create_sends_the_documents_priority_and_assignee() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path(
            "/rest/api/3/user/assignable/search",
        ))
        .and(wiremock::matchers::query_param("project", "PROJ"))
        .and(wiremock::matchers::query_param("query", "Alice"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"accountId": "abc", "displayName": "Alice", "active": true}
            ])),
        )
        .mount(&server)
        .await;
        crate::test_support::mount_project_priorities(&server, "PROJ", &["Major"]).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "fields": {
                    "priority": {"name": "Major"},
                    "assignee": {"accountId": "abc"},
                    "labels": ["a"]
                }
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "100", "key": "PROJ-100", "self": "https://x/rest/api/3/issue/100"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let mut params = sample_params();
        params.priority = Some("Major".to_string());
        params.assignee = Some("Alice".to_string());
        params.labels = vec!["a".to_string()];

        run_create(&mock_client(&server.uri()), &params)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_create_sends_the_documents_reporter_by_account_id() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "summary": {"name": "Summary", "schema": {"type": "string"}},
                "reporter": {"name": "Reporter", "schema": {"type": "user"}}
            }),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "fields": {"reporter": {"accountId": "123456:00000000-0000-0000-0000-00000000000b"}}
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "100", "key": "PROJ-100", "self": "https://x/rest/api/3/issue/100"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let mut params = sample_params();
        params.reporter_account_id =
            Some("123456:00000000-0000-0000-0000-00000000000b".to_string());

        run_create(&mock_client(&server.uri()), &params)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_create_assigns_an_app_account_found_by_name() {
        // Issue #346: Jira lists no app account in the assignable search by
        // name, so it is found site-wide and checked by account ID.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path(
            "/rest/api/3/user/assignable/search",
        ))
        .and(wiremock::matchers::query_param("project", "PROJ"))
        .and(wiremock::matchers::query_param("query", "Deploy Bot"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .expect(10)
        .mount(&server)
        .await;
        wiremock::Mock::given(wiremock::matchers::path("/rest/api/3/user/search"))
            .and(wiremock::matchers::query_param("query", "Deploy Bot"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"accountId": "app-id", "displayName": "Deploy Bot", "active": true,
                     "accountType": "app"}
                ])),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::path(
            "/rest/api/3/user/assignable/search",
        ))
        .and(wiremock::matchers::query_param("project", "PROJ"))
        .and(wiremock::matchers::query_param("accountId", "app-id"))
        .and(wiremock::matchers::query_param_is_missing("query"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"accountId": "app-id", "displayName": "Deploy Bot", "active": true}
            ])),
        )
        .expect(1)
        .mount(&server)
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "fields": {"assignee": {"accountId": "app-id"}}
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "100", "key": "PROJ-100", "self": "https://x/rest/api/3/issue/100"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let mut params = sample_params();
        params.assignee = Some("Deploy Bot".to_string());

        run_create(&mock_client(&server.uri()), &params)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn dry_run_checks_the_assignee() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path(
            "/rest/api/3/user/assignable/search",
        ))
        .and(wiremock::matchers::query_param("project", "PROJ"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        // An empty page is not the end, so every page up to the 1000th user
        // is read.
        .expect(10)
        .mount(&server)
        .await;
        wiremock::Mock::given(wiremock::matchers::path("/rest/api/3/user/search"))
            .and(wiremock::matchers::query_param("query", "Nobody"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;
        let mut params = sample_params();
        params.assignee = Some("Nobody".to_string());
        let client = mock_client(&server.uri());

        let error = dry_run(&params, || Ok(client)).await.unwrap_err();

        let error = error.to_string();
        assert!(error.contains("Nobody"), "{error}");
        assert!(
            error.contains("who can be assigned issues in PROJ"),
            "{error}"
        );
        assert!(
            error.contains("`jira user assignable --project PROJ`"),
            "{error}"
        );
    }

    /// A `jira create` of `file` with `set_fields`.
    fn create_cmd(file: &std::path::Path, set_fields: &[&str], dry_run: bool) -> CreateCommand {
        CreateCommand {
            file: Some(file.to_str().unwrap().to_string()),
            format: JiraContentFormat::Jfm,
            project: None,
            r#type: None,
            summary: None,
            set_fields: set_fields.iter().map(ToString::to_string).collect(),
            dry_run,
        }
    }

    #[tokio::test]
    async fn a_sub_task_read_from_jira_is_created_again_under_its_parent() {
        // Issue #182: the document of a sub-task names its parent, which a
        // sub-task cannot be created without.
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Sub-task",
            serde_json::json!({
                "parent": {"name": "Parent", "schema": {"type": "issuelink", "system": "parent"}}
            }),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "fields": {
                    "project": {"key": "PROJ"},
                    "issuetype": {"name": "Sub-task"},
                    "summary": "A sub-task",
                    "parent": {"key": "PROJ-48"}
                }
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "100", "key": "PROJ-52", "self": "https://x/rest/api/3/issue/100"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("sub.md");
        // Read from the site it is created on (issue #291: from another, its
        // parent would be refused).
        fs::write(
            &file_path,
            format!(
                "---\ntype: jira\ninstance: {}/\nkey: PROJ-51\nsummary: A sub-task\n\
                 status: To Do\nissue_type: Sub-task\nparent: PROJ-48\n---\n\nBody\n",
                server.uri()
            ),
        )
        .unwrap();

        let client = mock_client(&server.uri());
        create_cmd(&file_path, &[], false)
            .dispatch(move || Ok(client))
            .await
            .unwrap();
        // The create screen is read to check that it has the parent.
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.method.as_str() == "POST")
                .count(),
            1
        );
    }

    #[test]
    fn a_body_and_a_set_field_description_are_rejected_before_any_request() {
        // Issue #200: the field used to replace the body silently. The input
        // is rejected while it is resolved, which `dispatch` does before it
        // builds a client, so no request is made, dry run or not, online or
        // offline.
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        fs::write(
            &file_path,
            "---\nproject: PROJ\nsummary: S\n---\n\nThe body\n",
        )
        .unwrap();
        for (field, dry_run) in [
            ("Description=From the flag", false),
            ("description=From the flag", true),
        ] {
            let err = create_cmd(&file_path, &[field], dry_run)
                .resolve_params()
                .unwrap_err();
            assert!(
                err.to_string()
                    .contains("which the document body already supplies"),
                "{field}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn a_set_field_description_without_a_body_is_sent_alone() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "description": {"name": "Description", "schema": {"type": "string", "system": "description"}}
            }),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {
                    "project": {"key": "PROJ"},
                    "issuetype": {"name": "Task"},
                    "summary": "S",
                    "description": {
                        "version": 1,
                        "type": "doc",
                        "content": [{
                            "type": "paragraph",
                            "content": [{"type": "text", "text": "From the flag"}]
                        }]
                    }
                }
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "100", "key": "PROJ-100", "self": "https://x/rest/api/3/issue/100"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        fs::write(&file_path, "---\nproject: PROJ\nsummary: S\n---\n").unwrap();

        let client = mock_client(&server.uri());
        create_cmd(&file_path, &["Description=From the flag"], false)
            .dispatch(move || Ok(client))
            .await
            .unwrap();
    }

    // ── the summary given as a field (issue #219) ─────────────────────

    /// `jira create --project PROJ` of a plain body, with `summary` and
    /// `set_fields`.
    fn summary_cmd(
        dir: &tempfile::TempDir,
        summary: Option<&str>,
        set_fields: &[&str],
        dry_run: bool,
    ) -> CreateCommand {
        let file_path = dir.path().join("issue.md");
        fs::write(&file_path, "Body\n").unwrap();
        CreateCommand {
            project: Some("PROJ".to_string()),
            summary: summary.map(ToString::to_string),
            ..create_cmd(&file_path, set_fields, dry_run)
        }
    }

    /// A site whose PROJ Task create screen names the summary `summary_name`.
    async fn summary_site(summary_name: &str) -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "summary": {"name": summary_name, "schema": {"type": "string", "system": "summary"}}
            }),
        )
        .await;
        server
    }

    #[tokio::test]
    async fn an_explicit_summary_and_a_set_field_summary_are_rejected_before_any_request() {
        // Issue #219: the field used to replace --summary silently. The input
        // is rejected before `dispatch` builds a client, dry run or not.
        let dir = tempfile::tempdir().unwrap();
        for (field, dry_run) in [("Summary=Fix it", false), ("summary=Fix it", true)] {
            let err = summary_cmd(&dir, Some("Base"), &[field], dry_run)
                .dispatch(|| panic!("no client is needed to reject the input"))
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("which --summary"),
                "{field}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn a_field_resolving_to_the_summary_is_rejected_with_summary_before_the_post() {
        // A localized name is the summary once the create screen is read.
        let server = summary_site("Zusammenfassung").await;
        for dry_run in [false, true] {
            let client = mock_client(&server.uri());
            let err = summary_cmd(
                &tempfile::tempdir().unwrap(),
                Some("Base"),
                &["Zusammenfassung=Fix it"],
                dry_run,
            )
            .dispatch(move || Ok(client))
            .await
            .unwrap_err();
            assert!(err.to_string().contains("which --summary"), "{err}");
        }
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
    }

    #[tokio::test]
    async fn a_set_field_summary_alone_creates_the_issue_with_it() {
        let server = summary_site("Summary").await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "fields": {
                    "project": {"key": "PROJ"},
                    "issuetype": {"name": "Task"},
                    "summary": "Fix it",
                    "description": {
                        "version": 1,
                        "type": "doc",
                        "content": [{
                            "type": "paragraph",
                            "content": [{"type": "text", "text": "Body"}]
                        }]
                    }
                }
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "100", "key": "PROJ-100", "self": "https://x/rest/api/3/issue/100"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();

        // The dry run resolves it and sends nothing.
        let client = mock_client(&server.uri());
        summary_cmd(&dir, None, &["Summary=Fix it"], true)
            .dispatch(move || Ok(client))
            .await
            .unwrap();
        // Without credentials it shows the field unchecked.
        summary_cmd(&dir, None, &["Summary=Fix it"], true)
            .dispatch(|| anyhow::bail!("no credentials configured"))
            .await
            .unwrap();

        let client = mock_client(&server.uri());
        summary_cmd(&dir, None, &["Summary=Fix it"], false)
            .dispatch(move || Ok(client))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_empty_set_field_value_sends_null_for_a_select() {
        // Issue #414: `Team=` was refused as "expected a scalar string value".
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "customfield_10001": {
                    "name": "Team",
                    "schema": {
                        "type": "option",
                        "custom": "com.atlassian.jira.plugin.system.customfieldtypes:select"
                    },
                    "allowedValues": [{"value": "Red"}]
                }
            }),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "fields": {"summary": "S", "customfield_10001": null}
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "100", "key": "PROJ-100", "self": "https://x/rest/api/3/issue/100"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let client = mock_client(&server.uri());
        summary_cmd(&dir, Some("S"), &["Team="], false)
            .dispatch(move || Ok(client))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn without_a_summary_a_set_field_must_be_it() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "summary": {"name": "Summary", "schema": {"type": "string", "system": "summary"}},
                "customfield_1": {"name": "Team", "schema": {"type": "string"}}
            }),
        )
        .await;
        let client = mock_client(&server.uri());
        let err = summary_cmd(&tempfile::tempdir().unwrap(), None, &["Team=A"], false)
            .dispatch(move || Ok(client))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Summary is required"), "{err}");
    }

    #[test]
    fn an_unchecked_dry_run_shows_the_summary_the_create_would_send() {
        let mut params = sample_params();
        assert_eq!(unchecked_summary(&params), "Test issue");
        params
            .set_fields
            .insert("summary".to_string(), "Fix it".into());
        assert_eq!(unchecked_summary(&params), "Fix it");
        params.set_fields.insert("summary".to_string(), 5.into());
        assert_eq!(unchecked_summary(&params), "5");
        params.set_fields.clear();
        params.set_fields.insert("Team".to_string(), "A".into());
        params.summary = None;
        assert!(unchecked_summary(&params).starts_with("(not checked"));
    }

    #[tokio::test]
    async fn dry_run_without_a_site_shows_the_values_unchecked() {
        let mut params = sample_params();
        params.assignee = Some("Alice".to_string());
        params.priority = Some("Major".to_string());
        params.parent = Some("PROJ-48".to_string());

        dry_run(&params, || Err(anyhow::anyhow!("no credentials")))
            .await
            .unwrap();

        // An account ID takes the name's place.
        params.assignee = None;
        params.assignee_account_id =
            Some("123456:00000000-0000-0000-0000-00000000000a".to_string());
        dry_run(&params, || Err(anyhow::anyhow!("no credentials")))
            .await
            .unwrap();

        // A reporter needs the create screen, which cannot be read.
        params.parent = None;
        params.priority = None;
        params.reporter_account_id =
            Some("123456:00000000-0000-0000-0000-00000000000b".to_string());
        dry_run(&params, || Err(anyhow::anyhow!("no credentials")))
            .await
            .unwrap();
    }

    // ── a document from another site (issue #291) ─────────────────────

    /// A document read from another site, with `extra` frontmatter.
    fn other_site_doc(extra: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        fs::write(
            &file_path,
            format!(
                "---\ntype: jira\ninstance: https://other.example.net\nproject: PROJ\n\
                 summary: Moved\n{extra}---\n\nBody\n"
            ),
        )
        .unwrap();
        (temp_dir, file_path)
    }

    #[tokio::test]
    async fn a_document_from_another_site_is_refused_for_its_parent() {
        // Its parent key names some other issue there, or none. Neither a
        // create nor a dry run reaches the site.
        let (_dir, file_path) = other_site_doc("parent: PROJ-48\n");
        for dry_run in [false, true] {
            let server = wiremock::MockServer::start().await;
            let client = mock_client(&server.uri());
            let err = create_cmd(&file_path, &[], dry_run)
                .dispatch(move || Ok(client))
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with(
                    "Refusing to create the issue under parent PROJ-48: the document's \
                     `instance` is https://other.example.net, but the issue is being created on \
                     http://"
                ),
                "dry_run={dry_run}: {err}"
            );
            assert!(server.received_requests().await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn a_document_from_another_site_without_its_parent_is_created_with_a_warning() {
        let (_dir, file_path) = other_site_doc("");
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "100", "key": "PROJ-100", "self": "https://x/rest/api/3/issue/100"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        crate::test_support::mount_issue_types(&server, "PROJ").await;
        for dry_run in [true, false] {
            let client = mock_client(&server.uri());
            let (result, warnings) = crate::atlassian::warnings::collect(
                create_cmd(&file_path, &[], dry_run).dispatch(move || Ok(client)),
            )
            .await;
            result.unwrap();
            assert_eq!(warnings.len(), 1, "dry_run={dry_run}: {warnings:?}");
            assert!(
                warnings[0].starts_with(
                    "the document's `instance` is https://other.example.net, but it is being \
                     created on http://"
                ),
                "{warnings:?}"
            );
        }
        // The dry run read the issue types and the create screen; the other
        // request is the create.
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_parent_set_explicitly_is_not_refused_for_another_site() {
        // `--set-field parent=...` replaces the document's parent, so the
        // document's site only draws the warning.
        let (_dir, file_path) = other_site_doc("parent: PROJ-48\n");
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "parent": {"name": "Parent", "schema": {"type": "issuelink", "system": "parent"}}
            }),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "fields": {"parent": {"key": "PROJ-7"}}
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "100", "key": "PROJ-100", "self": "https://x/rest/api/3/issue/100"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let (result, warnings) = crate::atlassian::warnings::collect(
            create_cmd(&file_path, &["parent=PROJ-7"], false).dispatch(move || Ok(client)),
        )
        .await;
        result.unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    #[tokio::test]
    async fn a_dry_run_without_credentials_does_not_check_the_site() {
        // Without a client the site is not known; the input is still
        // previewed, with the parent unchecked.
        for extra in ["", "parent: PROJ-48\n"] {
            let (_dir, file_path) = other_site_doc(extra);
            let (result, warnings) = crate::atlassian::warnings::collect(
                create_cmd(&file_path, &[], true)
                    .dispatch(|| anyhow::bail!("no credentials configured")),
            )
            .await;
            result.unwrap();
            assert!(warnings.is_empty(), "{extra:?}: {warnings:?}");
        }
    }

    #[tokio::test]
    async fn numeric_text_fields_are_created_as_written() {
        // Issue #291: `summary: 0x10` failed with "invalid type: integer `16`",
        // and issue #299: so did the labels and the issue type.
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        fs::write(
            &file_path,
            "---\ntype: jira\nproject: PROJ\nsummary: 0x10\nissue_type: 10001\n\
             labels: [2024, 0x10]\n---\n\nBody\n",
        )
        .unwrap();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "fields": {
                    "summary": "0x10",
                    "issuetype": {"name": "10001"},
                    "labels": ["2024", "0x10"]
                }
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "id": "100", "key": "PROJ-100", "self": "https://x/rest/api/3/issue/100"
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        create_cmd(&file_path, &[], false)
            .dispatch(move || Ok(client))
            .await
            .unwrap();
    }

    fn pat_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::with_auth(
            base_url,
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    /// With a Server or Data Center token the create is refused as a create,
    /// before any of the lookups it needs, and a dry run that reaches the
    /// site is refused the same way.
    #[tokio::test]
    async fn a_create_is_refused_first_with_a_pat() {
        use crate::atlassian::jira_deployment::ServerDcUnsupported;
        let server = wiremock::MockServer::start().await;
        let mut params = sample_params();
        params.priority = Some("High".to_string());
        let what = |err: anyhow::Error| err.downcast_ref::<ServerDcUnsupported>().map(|e| e.what);

        let err = run_create(&pat_client(&server.uri()), &params)
            .await
            .unwrap_err();
        assert_eq!(what(err), Some("Creating a Jira issue"));
        let err = dry_run(&params, || Ok(pat_client(&server.uri())))
            .await
            .unwrap_err();
        assert_eq!(what(err), Some("Creating a Jira issue"));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// The assignee does not change that (issue #986): a document with one is
    /// refused as a create, before the assignee is looked up.
    #[tokio::test]
    async fn a_create_with_an_assignee_is_refused_first_with_a_pat() {
        use crate::atlassian::jira_deployment::ServerDcUnsupported;
        let server = wiremock::MockServer::start().await;
        let mut params = sample_params();
        params.assignee = Some("Alice Example".to_string());
        let gap = |err: anyhow::Error| err.downcast_ref::<ServerDcUnsupported>().map(|e| e.gap);

        let err = run_create(&pat_client(&server.uri()), &params)
            .await
            .unwrap_err();
        assert_eq!(gap(err), Some(ServerDcGap::RichText));
        let err = dry_run(&params, || Ok(pat_client(&server.uri())))
            .await
            .unwrap_err();
        assert_eq!(gap(err), Some(ServerDcGap::RichText));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// A rendered read is refused in either format (rust-works/jiraiya#448).
    #[test]
    fn a_rendered_read_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rendered.md");
        std::fs::write(
            &file,
            "---\ntype: confluence-rendered\nread_only: true\n---\n\ntext\n",
        )
        .unwrap();

        for format in ["jfm", "adf"] {
            let command = CreateCommand::try_parse_from([
                "create",
                file.to_str().unwrap(),
                "--project",
                "PROJ",
                "--summary",
                "New",
                "--format",
                format,
            ])
            .unwrap();
            let error = command.resolve_params().err().unwrap();
            assert!(
                error.to_string().contains("rendered, read-only view"),
                "{error:#}"
            );
        }
    }

    // ── an `attachment:` image nothing embeds (rust-works/jiraiya#915) ──

    #[tokio::test]
    async fn a_create_with_an_attachment_image_makes_no_client() {
        let adf = crate::test_support::broken_image_body().to_string();
        let dir = tempfile::tempdir().unwrap();
        for dry_run in [false, true] {
            for (format, input) in [
                (JiraContentFormat::Jfm, "![a](attachment:a.png)\n"),
                (JiraContentFormat::Adf, adf.as_str()),
            ] {
                let file = dir.path().join("issue");
                fs::write(&file, input).unwrap();
                let cmd = CreateCommand {
                    file: Some(file.to_str().unwrap().to_string()),
                    format,
                    project: Some("PROJ".to_string()),
                    r#type: None,
                    summary: Some("S".to_string()),
                    set_fields: vec![],
                    dry_run,
                };
                let err = cmd
                    .dispatch(|| anyhow::bail!("no client is made"))
                    .await
                    .unwrap_err();
                assert!(format!("{err:#}").contains("`attachment:a.png`"), "{err:#}");
            }
        }
    }
}
