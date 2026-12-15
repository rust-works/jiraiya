//! Shared create-from-frontmatter resolution for the CLI and MCP create paths.
//!
//! Both `jiraiya {jira,confluence} create` and the MCP
//! `jira_create` / `confluence_create` tools resolve a JFM document
//! (frontmatter + body) plus explicit overrides into the fields needed to
//! create an issue/page. Keeping that logic here — instead of duplicating it
//! per surface — is what lets the read → edit → create round-trip behave
//! identically on the CLI and over MCP.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};

use crate::atlassian::adf_validated::{markdown_to_validated_adf, ValidatedAdfDocument};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_links::{check_body, LinkWrite};
use crate::atlassian::confluence_types::{ConfluenceContentType, PageStatus, HISTORICAL_STATUS};
use crate::atlassian::confluence_write::{check_frontmatter_keys, same_site};
use crate::atlassian::custom_fields::{
    accepts_document_value, closed_sprints_only_warning, collect_set_fields, is_namesake,
    is_other_sites_id, local_section, on_create_screen, resolve_custom_fields,
    resolve_section_field, site_fields, user_without_account_id_warning, ClosedSprintsOnly,
    EmptyTimeTracking, FieldClaims, FieldSource, UserWithoutAccountId,
};
use crate::atlassian::document::{
    split_custom_sections, split_frontmatter, ConfluenceFrontmatter, CustomFieldSection,
    JfmFrontmatter, JiraCreateFrontmatter,
};
use crate::atlassian::jira_create_check::NewIssue;
use crate::atlassian::jira_deployment::JiraUserId;
use crate::atlassian::jira_hierarchy::check_parent_input;
use crate::atlassian::jira_label::check_labels;
use crate::atlassian::jira_marks::check_marks;
use crate::atlassian::jira_named_ids::{check_unlisted_ids, saying_archived, WriteTarget};
use crate::atlassian::jira_team::{
    gives_team_id, is_team_field, offer_teams, other_sites_team_warning, INHERITED_TEAM_WARNING,
};
use crate::atlassian::jira_types::{
    AssignableScope, CreateScreen, EditMeta, JiraCreatedIssue, JiraField,
};
use crate::atlassian::jira_write::{
    assigned_id, check_account_id, matching_ids, overridden_warning, resolve_assignee,
    site_spelling, FRONTMATTER_KEYS, NO_ACCOUNT_IDS_ON_SERVER, NO_REPORTER_ACCOUNT_IDS_ON_SERVER,
};

// ── override warnings ───────────────────────────────────────────────────────

/// A frontmatter field that was present but shadowed by an explicit
/// flag/parameter override. Recorded so callers can warn the user that their
/// frontmatter value was ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowedField {
    /// Field name as it appears in frontmatter (e.g. `project`, `space_key`).
    pub field: &'static str,
    /// The value present in the frontmatter.
    pub frontmatter_value: String,
    /// The overriding value supplied via flag/parameter.
    pub override_value: String,
}

impl ShadowedField {
    /// The warning, without a `warning: ` prefix.
    pub fn message(&self) -> String {
        format!(
            "frontmatter `{}` (\"{}\") was overridden by an explicit `{}` argument (\"{}\")",
            self.field, self.frontmatter_value, self.field, self.override_value
        )
    }

    /// One-line warning, suitable for stderr (CLI) or in-band prepending to a
    /// plain-text result (MCP, where stderr is not visible to the caller).
    pub fn warning_line(&self) -> String {
        format!("warning: {}", self.message())
    }
}

/// Applies explicit-override-over-frontmatter precedence, recording a
/// [`ShadowedField`] when a non-empty frontmatter value is replaced by a
/// *differing* override (equal values are kept silently — no noise).
fn resolve_override(
    field: &'static str,
    override_value: Option<&str>,
    frontmatter_value: Option<String>,
    shadowed: &mut Vec<ShadowedField>,
) -> Option<String> {
    match (override_value, frontmatter_value) {
        (Some(ov), Some(fm)) => {
            if ov != fm {
                shadowed.push(ShadowedField {
                    field,
                    frontmatter_value: fm,
                    override_value: ov.to_string(),
                });
            }
            Some(ov.to_string())
        }
        (Some(ov), None) => Some(ov.to_string()),
        (None, fm) => fm,
    }
}

/// Prepends one warning line per shadowed field to `body`, a plain-text
/// result, for in-band (MCP) surfacing. Returns `body` unchanged when nothing
/// was shadowed.
pub fn prepend_warnings(shadowed: &[ShadowedField], body: String) -> String {
    let mut out = String::new();
    for field in shadowed {
        out.push_str(&field.warning_line());
        out.push('\n');
    }
    out.push_str(&body);
    out
}

// ── JIRA ────────────────────────────────────────────────────────────────────

/// Resolved inputs for creating a JIRA issue, plus any shadowed-field records.
#[derive(Debug)]
pub struct ResolvedJiraCreate {
    /// Project key.
    pub project: String,
    /// Issue type (defaults to `Task`).
    pub issue_type: String,
    /// Issue summary / title. None when a `--set-field` is to supply it.
    pub summary: Option<String>,
    /// Whether `summary` is an explicit argument (`--summary`, the MCP
    /// `summary`) rather than the document's, which a field may override.
    pub summary_explicit: bool,
    /// Labels applied to the issue.
    pub labels: Vec<String>,
    /// Validated ADF body.
    pub adf: ValidatedAdfDocument,
    /// Priority name from the document.
    pub priority: Option<String>,
    /// Key of the parent issue from the document.
    pub parent: Option<String>,
    /// Assignee as the document names them: a display name or email. `None`
    /// when the document gives an `assignee_account_id`, which decides.
    pub assignee: Option<String>,
    /// Assignee account ID from the document, sent as it is.
    pub assignee_account_id: Option<String>,
    /// Reporter account ID from the document, sent as it is when the create
    /// screen has the Reporter field.
    pub reporter_account_id: Option<String>,
    /// Custom field values from the document, keyed by name or ID. Those the
    /// create cannot set, as in a document read from an issue, are skipped.
    pub custom_scalars: BTreeMap<String, serde_norway::Value>,
    /// The ID of the field each of [`Self::custom_scalars`] keyed by name was
    /// read from, as a clone knows it. Empty for a document, which does not
    /// say.
    pub source_ids: BTreeMap<String, String>,
    /// Rich-text custom field sections extracted from the body.
    pub custom_sections: Vec<CustomFieldSection>,
    /// Values supplied outside the document (`--set-field`), which must apply
    /// and take precedence over it.
    pub set_fields: BTreeMap<String, serde_norway::Value>,
    /// Whether a document value that an explicit one replaces is warned of.
    /// Not for a clone: its document is the original issue, and replacing what
    /// would be copied is what its `--set-field` is for.
    pub warn_overrides: bool,
    /// Frontmatter values shadowed by an explicit override.
    pub shadowed: Vec<ShadowedField>,
    /// Frontmatter the create does not apply, one sentence each.
    pub notices: Vec<String>,
    /// What the document says about its site, checked once the client is
    /// built (see [`DocumentSite::check`]).
    pub site: DocumentSite,
}

impl ResolvedJiraCreate {
    /// Whether the create has to read the site before it can be sent.
    pub fn needs_lookup(&self) -> bool {
        self.has_custom_values()
            || self.assignee.is_some()
            || self.priority.is_some()
            || self.reporter_account_id.is_some()
    }

    /// Whether the document has a body, which is the description.
    pub fn has_body(&self) -> bool {
        !self.adf.content.is_empty()
    }

    /// The description to send with `fields`, the fields
    /// [`plan_create_fields`] resolved: none when an explicit value sets the
    /// description and the body is empty.
    pub fn description_adf(
        &self,
        fields: &BTreeMap<String, serde_json::Value>,
    ) -> Option<&ValidatedAdfDocument> {
        (self.has_body() || !fields.contains_key("description")).then_some(&self.adf)
    }

    /// The summary to send with `fields`, the fields [`plan_create_fields`]
    /// resolved: none when one of them is the summary.
    pub fn summary_for(&self, fields: &BTreeMap<String, serde_json::Value>) -> Option<&str> {
        self.summary
            .as_deref()
            .filter(|_| !fields.contains_key("summary"))
    }

    /// The labels to send with `fields`, the fields [`plan_create_fields`]
    /// resolved: none when one of them is the labels.
    pub fn labels_for(&self, fields: &BTreeMap<String, serde_json::Value>) -> &[String] {
        if fields.contains_key("labels") {
            &[]
        } else {
            &self.labels
        }
    }

    /// The issue as it would be created with `fields`, the fields
    /// [`plan_create_fields`] resolved, and `screen`, the create screen if it
    /// read it.
    pub fn new_issue<'a>(
        &'a self,
        fields: &'a BTreeMap<String, serde_json::Value>,
        screen: Option<&'a CreateScreen>,
    ) -> NewIssue<'a> {
        NewIssue {
            project: &self.project,
            issue_type: &self.issue_type,
            fields,
            summary: self
                .summary_for(fields)
                .is_some_and(|summary| !summary.trim().is_empty()),
            description: self.has_body(),
            labels: !self.labels_for(fields).is_empty(),
            screen,
        }
    }

    /// What a dry run shows when the site could not be read to check the
    /// create.
    ///
    /// Names are not resolved, so only the document values an explicit one
    /// certainly names are replaced: a `custom_fields:` entry or body section
    /// of a `--set-field`'s name (or section ID), the `summary`, `labels` and
    /// `parent` keys named in any letter case, and, for an explicit summary,
    /// a `custom_fields:` entry named for it. [`plan_create_fields`] also
    /// matches a display name with its field ID.
    ///
    /// A `--set-field` cannot set the priority, assignee or reporter, which a
    /// create refuses, so the document's are not shown as replaced.
    pub fn unchecked(&self) -> UncheckedCreate {
        let sets = |field: &str| {
            self.set_fields
                .keys()
                .any(|name| name.eq_ignore_ascii_case(field))
        };
        let mut replaced = Vec::new();
        // The summary shown is chosen by the caller; only its loss is noted.
        if self.summary.is_some() && sets("summary") {
            replaced.push("summary");
        }
        let mut labels = self.labels.clone();
        if !labels.is_empty() && sets("labels") {
            replaced.push("labels");
            labels.clear();
        }
        let mut parent = self.parent.as_ref();
        if parent.is_some() && sets("parent") {
            replaced.push("parent");
            parent = None;
        }
        let mut values = BTreeMap::new();
        for (name, value) in &self.custom_scalars {
            let summary = self.summary_explicit && name.eq_ignore_ascii_case("summary");
            if !summary && !self.set_fields.contains_key(name) {
                values.insert(name.clone(), value.clone());
            } else if !is_empty_value(value) {
                replaced.push(name);
            }
        }
        let mut sections = Vec::new();
        for section in &self.custom_sections {
            if !self.set_fields.contains_key(&section.name)
                && !self.set_fields.contains_key(&section.id)
            {
                sections.push(section.clone());
            } else if !section.body.trim().is_empty() {
                replaced.push(&section.name);
            }
        }
        values.extend(self.set_fields.clone());
        for (key, value) in [
            ("priority", self.priority.as_ref()),
            ("parent", parent),
            ("assignee", self.assignee.as_ref()),
            ("assignee_account_id", self.assignee_account_id.as_ref()),
            ("reporter_account_id", self.reporter_account_id.as_ref()),
        ] {
            if let Some(value) = value {
                values.insert(key.to_string(), value.clone().into());
            }
        }
        let warnings = replaced
            .into_iter()
            .filter(|_| self.warn_overrides)
            .map(overridden_warning)
            .collect();
        UncheckedCreate {
            values,
            sections,
            labels,
            warnings,
        }
    }

    /// Whether any value has to be checked against the create screen.
    fn has_custom_values(&self) -> bool {
        self.parent.is_some()
            || !self.custom_scalars.is_empty()
            || !self.custom_sections.is_empty()
            || !self.set_fields.is_empty()
    }

    /// One warning, without a `warning: ` prefix, for each part of the
    /// document that will not be applied, as far as can be told without
    /// reading the site.
    pub fn warnings(&self) -> Vec<String> {
        self.shadowed
            .iter()
            .map(ShadowedField::message)
            .chain(self.notices.iter().cloned())
            .collect()
    }
}

/// A create's values as given, for a dry run that could not check them (see
/// [`ResolvedJiraCreate::unchecked`]).
#[derive(Debug)]
pub struct UncheckedCreate {
    /// Values keyed by the field name, ID or frontmatter key they were given
    /// for, less the document's that an explicit one replaces.
    pub values: BTreeMap<String, serde_norway::Value>,
    /// The body sections no explicit value replaces.
    pub sections: Vec<CustomFieldSection>,
    /// The document's labels, empty when an explicit value replaces them.
    pub labels: Vec<String>,
    /// The document values that are replaced, one warning each, without a
    /// `warning: ` prefix.
    pub warnings: Vec<String>,
}

/// Why a create cannot take a `--set-field` for the description together with
/// a body (issue #200).
const DESCRIPTION_TWICE: &str = "--set-field sets the description, which the document body \
    already supplies; put the description in the body, or leave the body empty to set it with \
    --set-field";

/// Why a create cannot take a `--set-field` for the summary together with an
/// explicit summary (issue #219).
const SUMMARY_TWICE: &str = "--set-field sets the summary, which --summary (the `summary` \
    parameter) already supplies; give the summary once";

/// Why a create cannot be sent without a summary.
const SUMMARY_REQUIRED: &str =
    "Summary is required: set `summary:` in the frontmatter, or pass an explicit summary";

/// Why a create whose `--set-field`s may hold the summary cannot be sent.
const SUMMARY_NOT_A_FIELD: &str = "Summary is required: none of the --set-field values is the \
    summary; set `summary:` in the frontmatter, pass --summary, or add --set-field \
    'Summary=...'";

/// Whether resolved create `fields` give the summary. An empty one, which
/// would clear it, is an error: a new issue needs a summary.
pub fn summary_field(fields: &BTreeMap<String, serde_json::Value>) -> Result<bool> {
    match fields.get("summary") {
        None => Ok(false),
        Some(serde_json::Value::String(text)) if !text.trim().is_empty() => Ok(true),
        Some(serde_json::Value::Null | serde_json::Value::String(_)) => {
            anyhow::bail!("The Summary field is empty, and a new issue needs a summary")
        }
        Some(_) => Ok(true),
    }
}

/// Reads the frontmatter of a document a new issue is created from, rejecting
/// what `jira write` would reject.
fn parse_jira_create_frontmatter(yaml: Option<&str>) -> Result<JiraCreateFrontmatter> {
    let Some(yaml) = yaml else {
        return Ok(JiraCreateFrontmatter::default());
    };
    let mut value: serde_norway::Value =
        serde_norway::from_str(yaml).context("Failed to parse JFM frontmatter YAML")?;
    if value.is_null() {
        return Ok(JiraCreateFrontmatter::default());
    }
    if let serde_norway::Value::Mapping(mapping) = &mut value {
        match mapping.get("type").and_then(serde_norway::Value::as_str) {
            Some("confluence") => {
                anyhow::bail!("Cannot create a JIRA issue from Confluence frontmatter")
            }
            Some("jira") | None => {}
            Some(other) => anyhow::bail!("Expected a `type: jira` document, got `type: {other}`"),
        }
        let unknown: Vec<String> = mapping
            .keys()
            .map(|key| match key.as_str() {
                Some(key) => key.to_string(),
                None => format!("{key:?}"),
            })
            .filter(|key| !FRONTMATTER_KEYS.contains(&key.as_str()))
            .collect();
        if !unknown.is_empty() {
            anyhow::bail!(
                "Unknown JIRA frontmatter key(s): {}. Supported keys are {}; put any other \
                 field under `custom_fields:`",
                unknown.join(", "),
                FRONTMATTER_KEYS.join(", ")
            );
        }
        // A bare `labels:` or `priority:` is how an editor leaves an emptied
        // value.
        mapping.retain(|_, value| !value.is_null());
    }
    let mut fm: JiraCreateFrontmatter =
        serde_norway::from_value(value).context("Failed to parse JFM frontmatter YAML")?;
    fm.keep_text_as_written(yaml);
    Ok(fm)
}

/// Resolves a JFM `document` plus explicit overrides into JIRA create fields.
///
/// Frontmatter is optional — a body with no `---` block is treated entirely as
/// the issue body. Precedence is override → frontmatter → derived/default.
/// Frontmatter keys are those of `jira write`: an unknown one is rejected, and
/// `key` and `status`, which a create cannot set, are noted.
/// `set_field_overrides` are `NAME=VALUE` custom-field overrides (the CLI's
/// `--set-field`); the MCP passes an empty vec.
pub fn resolve_jira_create(
    document: &str,
    override_project: Option<&str>,
    override_summary: Option<&str>,
    override_issue_type: Option<&str>,
    set_field_overrides: Vec<(String, serde_norway::Value)>,
) -> Result<ResolvedJiraCreate> {
    let (fm_yaml, raw_body) = split_frontmatter(document)?;
    let fm = parse_jira_create_frontmatter(fm_yaml)?;
    check_labels(&fm.labels).context("Invalid frontmatter `labels`")?;

    let (body_md, custom_sections) = split_custom_sections(&raw_body);
    let adf = markdown_to_validated_adf(&body_md)?;
    check_marks(&adf)?;

    let mut shadowed = Vec::new();

    // Derive project from `key:` when no explicit `project:` is present.
    let fm_project = fm.project.clone().or_else(|| {
        if fm.key.is_empty() {
            None
        } else {
            fm.key.split('-').next().map(String::from)
        }
    });
    let project = resolve_override("project", override_project, fm_project, &mut shadowed)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Project key is required: set `project:` or `key:` in the frontmatter, or pass an \
                 explicit project"
            )
        })?;

    let fm_summary = fm.summary.clone().filter(|s| !s.is_empty());
    let summary = resolve_override("summary", override_summary, fm_summary, &mut shadowed);
    // Issue #219: a field may be the summary, which is known once its name is
    // resolved against the create screen. Without any, nothing can supply it.
    if summary.is_none() && set_field_overrides.is_empty() {
        anyhow::bail!(SUMMARY_REQUIRED);
    }

    let issue_type = resolve_override(
        "issue_type",
        override_issue_type,
        non_blank(fm.issue_type),
        &mut shadowed,
    )
    .unwrap_or_else(|| "Task".to_string());

    let mut notices = Vec::new();
    if let Some(key) = non_blank(Some(fm.key)) {
        notices.push(format!(
            "`key: {key}` is not applied: a create makes a new issue, with a key of its own"
        ));
    }
    if let Some(status) = non_blank(fm.status) {
        notices.push(format!(
            "`status` is read-only here: the new issue starts in its workflow's first status; use \
             `jira transition` (MCP: `jira_transition`) to move it to {status:?}"
        ));
    }
    // The reporter is set by account ID only; a name alone is not looked up.
    let reporter_account_id = non_blank(fm.reporter_account_id);
    if let Some(id) = &reporter_account_id {
        check_account_id("reporter_account_id", id)?;
    } else if non_blank(fm.reporter).is_some() {
        notices.push(
            "`reporter` is not applied: a reporter is set by account ID, so give it in \
             `reporter_account_id`; without one Jira gives the new issue its default reporter"
                .to_string(),
        );
    }
    // The account ID decides the assignee, and the name is then not looked up.
    let assignee_account_id = non_blank(fm.assignee_account_id);
    if let Some(id) = &assignee_account_id {
        check_account_id("assignee_account_id", id)?;
    }
    let assignee = non_blank(fm.assignee).filter(|_| assignee_account_id.is_none());

    let set_fields = collect_set_fields(set_field_overrides)?;
    // Names are resolved against the site later; the plain ones are caught
    // here, before anything is read.
    let sets = |field: &str| {
        set_fields
            .keys()
            .any(|name| name.eq_ignore_ascii_case(field))
    };
    let (sets_description, sets_summary, sets_parent) =
        (sets("description"), sets("summary"), sets("parent"));
    let parent = non_blank(fm.parent);
    // Refused before anything is read, so a dry run without credentials
    // refuses it too.
    check_parent_input(parent.as_deref(), &set_fields)?;
    let site = DocumentSite {
        creates: Creates::Issue,
        instance: fm.instance.trim().to_string(),
        // A `--set-field` for the parent overrides the document's.
        parent: parent.clone().filter(|_| !sets_parent),
    };
    let resolved = ResolvedJiraCreate {
        project,
        issue_type,
        summary,
        summary_explicit: override_summary.is_some(),
        labels: fm.labels,
        adf,
        priority: non_blank(fm.priority),
        parent,
        assignee,
        assignee_account_id,
        reporter_account_id,
        custom_scalars: fm.custom_fields,
        source_ids: BTreeMap::new(),
        custom_sections,
        set_fields,
        warn_overrides: true,
        shadowed,
        notices,
        site,
    };
    if resolved.has_body() && sets_description {
        anyhow::bail!(DESCRIPTION_TWICE);
    }
    if resolved.summary_explicit && sets_summary {
        anyhow::bail!(SUMMARY_TWICE);
    }
    Ok(resolved)
}

/// The trimmed value, unless there is nothing but space in it.
fn non_blank(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Resolves the custom fields of a new issue against the project's create
/// screen, keyed by field ID. Reads `createmeta` only when custom fields are
/// given. Every field given must be one the create can set.
///
/// This is every check a create with explicit custom fields makes before its
/// POST, so the create dry runs use it to reject the same input.
pub async fn resolve_create_custom_fields(
    client: &AtlassianClient,
    project: &str,
    issue_type: &str,
    custom_scalars: &BTreeMap<String, serde_norway::Value>,
    custom_sections: &[CustomFieldSection],
) -> Result<CreateFields> {
    if custom_scalars.is_empty() && custom_sections.is_empty() {
        return Ok(CreateFields::default());
    }
    let screen = read_create_screen(client, project, issue_type).await?;
    let target = WriteTarget::Project(project);
    let teams = offer_teams(client, custom_scalars, &screen.meta).await?;
    let fields = match resolve_custom_fields(custom_scalars, custom_sections, &teams) {
        Ok(fields) => fields,
        Err(err) => {
            let err = saying_archived(client, target, custom_scalars, &screen.meta, err).await;
            return Err(on_create_screen(err));
        }
    };
    check_unlisted_ids(client, target, &screen.meta, &fields).await?;
    report_inherited_team(&screen, &fields, |_| true);
    Ok(CreateFields {
        fields,
        warnings: Vec::new(),
        screen: Some(screen),
    })
}

/// Warns when `fields`, those of a create on `screen`, give a team to a
/// sub-task: Jira takes any value there and gives the sub-task its parent's
/// team. Only a field `asked` for is reported.
fn report_inherited_team(
    screen: &CreateScreen,
    fields: &BTreeMap<String, serde_json::Value>,
    asked: impl Fn(&str) -> bool,
) {
    let given = fields.iter().any(|(id, value)| {
        !value.is_null() && screen.meta.fields.get(id).is_some_and(is_team_field) && asked(id)
    });
    if screen.subtask && given {
        crate::atlassian::warnings::report(INHERITED_TEAM_WARNING.to_string());
    }
}

/// The create screen of a project and issue type, which must have fields.
async fn read_create_screen(
    client: &AtlassianClient,
    project: &str,
    issue_type: &str,
) -> Result<CreateScreen> {
    let screen = client.get_create_screen(project, issue_type).await?;
    if screen.meta.fields.is_empty() {
        anyhow::bail!(
            "No create screen found for project {project:?} and issue type {issue_type:?}: check \
             that both exist and that you may create issues in the project"
        );
    }
    Ok(screen)
}

/// What a create from a document sends beyond its project, issue type, summary,
/// description and labels.
#[derive(Debug, Default)]
pub struct CreateFields {
    /// API values keyed by field ID.
    pub fields: BTreeMap<String, serde_json::Value>,
    /// Parts of the document that will not be applied, one warning each,
    /// without a `warning: ` prefix.
    pub warnings: Vec<String>,
    /// The create screen, when the fields were resolved against it.
    pub screen: Option<CreateScreen>,
}

impl CreateFields {
    /// The issue type to send for `requested`: as the site spells it, when the
    /// create screen was read.
    pub fn issue_type<'a>(&'a self, requested: &'a str) -> &'a str {
        self.screen
            .as_ref()
            .map_or(requested, |screen| &screen.issue_type)
    }
}

/// The fields of a create that need nothing read from the site.
pub fn offline_create_fields(create: &ResolvedJiraCreate) -> BTreeMap<String, serde_json::Value> {
    let priority = create
        .priority
        .iter()
        .map(|name| ("priority".to_string(), serde_json::json!({ "name": name })));
    let assignee = create.assignee_account_id.iter().map(|id| {
        (
            "assignee".to_string(),
            serde_json::json!({ "accountId": id }),
        )
    });
    priority.chain(assignee).collect()
}

/// Resolves everything a create sends that depends on the site: the assignee,
/// and the parent, reporter and custom fields against the create screen.
///
/// This is every check a create makes before its POST, so the create dry runs
/// use it to reject the same input. Explicit values must apply. A document
/// value for a field the site has but the create cannot set, as a document read
/// from an issue carries, is skipped with a warning; a name that is no field's
/// is rejected.
pub async fn plan_create_fields(
    client: &AtlassianClient,
    create: &ResolvedJiraCreate,
) -> Result<CreateFields> {
    // The reporter alone does not make the screen required: a create that
    // worked without reading it still does, without the reporter.
    let mut unread = None;
    let screen = if create.has_custom_values() {
        Some(read_create_screen(client, &create.project, &create.issue_type).await?)
    } else if create.reporter_account_id.is_some() {
        read_create_screen(client, &create.project, &create.issue_type)
            .await
            .map_err(|err| unread = Some(err))
            .ok()
    } else {
        None
    };
    let explicit = match &screen {
        Some(screen) => {
            let teams = offer_teams(client, &create.set_fields, &screen.meta).await?;
            match resolve_custom_fields(&create.set_fields, &[], &teams) {
                Ok(explicit) => explicit,
                Err(err) => {
                    let target = WriteTarget::Project(&create.project);
                    let set = &create.set_fields;
                    let err = saying_archived(client, target, set, &screen.meta, err).await;
                    return Err(on_create_screen(err));
                }
            }
        }
        None => BTreeMap::new(),
    };
    // Issue #200: one of the two would be silently lost.
    if create.has_body() && explicit.contains_key("description") {
        anyhow::bail!(DESCRIPTION_TWICE);
    }
    // Issue #219: the same for the summary, given explicitly twice.
    let field_summary = explicit.contains_key("summary");
    if create.summary_explicit && field_summary {
        anyhow::bail!(SUMMARY_TWICE);
    }
    if !summary_field(&explicit)? && create.summary.is_none() {
        anyhow::bail!(SUMMARY_NOT_A_FIELD);
    }

    // Server and Data Center have no account IDs to send as written. An
    // explicit assignee replaces the document's, as on Cloud.
    let kind = client.jira_user_id();
    if kind == JiraUserId::UserName
        && create.assignee_account_id.is_some()
        && !explicit.contains_key("assignee")
    {
        anyhow::bail!(NO_ACCOUNT_IDS_ON_SERVER);
    }
    let mut plan = CreateFields {
        fields: offline_create_fields(create),
        ..CreateFields::default()
    };
    if create.summary.is_some() && field_summary {
        plan.overridden(create, "summary");
    }
    if !create.labels.is_empty() && explicit.contains_key("labels") {
        plan.overridden(create, "labels");
    }
    if explicit.contains_key("priority") && plan.fields.remove("priority").is_some() {
        plan.overridden(create, "priority");
    }
    if let Some(parent) = &create.parent {
        if explicit.contains_key("parent") {
            plan.overridden(create, "parent");
        } else if screen
            .as_ref()
            .is_some_and(|s| s.meta.fields.contains_key("parent"))
        {
            plan.fields
                .insert("parent".to_string(), serde_json::json!({ "key": parent }));
        } else {
            plan.warnings.push(format!(
                "`parent` is not set, as the create screen of {} {} does not have it",
                create.project, create.issue_type
            ));
        }
    }
    if let Some(assignee) = &create.assignee {
        if explicit.contains_key("assignee") {
            plan.overridden(create, "assignee");
        } else {
            let otherwise = match kind {
                JiraUserId::AccountId => {
                    "Give their account ID instead, in `assignee_account_id:` (`jira user \
                     search`, MCP `jira_user_search`, finds it), or create the issue without \
                     `assignee:` and assign it with `jira assign`"
                }
                JiraUserId::UserName => {
                    "Give their user name in `assignee:` instead (`jira user search`, MCP \
                     `jira_user_search`, finds it), or create the issue without `assignee:` and \
                     assign it with `jira assign`"
                }
            };
            let id = resolve_assignee(
                client,
                assignee,
                &AssignableScope::Projects(vec![create.project.clone()]),
                otherwise,
            )
            .await?;
            plan.fields.insert(
                "assignee".to_string(),
                kind.reference(&assigned_id(&id, assignee, kind)?),
            );
        }
    }

    if let Some(id) = &create.reporter_account_id {
        // A `--set-field` cannot set the reporter, so nothing replaces it.
        if kind == JiraUserId::UserName {
            anyhow::bail!(NO_REPORTER_ACCOUNT_IDS_ON_SERVER);
        }
        // As for the parent: a document read from an issue carries its
        // reporter, which a caller without the permission cannot set.
        if screen
            .as_ref()
            .is_some_and(|s| s.meta.fields.contains_key("reporter"))
        {
            plan.fields.insert(
                "reporter".to_string(),
                serde_json::json!({ "accountId": id }),
            );
        } else {
            let why = match &unread {
                Some(err) => format!("could not be read ({err:#})"),
                None => "does not have the Reporter field (setting the reporter needs the Modify \
                         Reporter permission)"
                    .to_string(),
            };
            plan.warnings.push(format!(
                "`reporter_account_id` is not set, as the create screen of {} {} {why}; Jira \
                 gives the new issue its default reporter",
                create.project, create.issue_type
            ));
        }
    }
    check_priority(client, create, &mut plan).await?;

    if let Some(screen) = &screen {
        plan_document_custom_fields(client, create, &screen.meta, &explicit, &mut plan).await?;
    }
    let set: BTreeSet<String> = explicit.keys().cloned().collect();
    plan.fields.extend(explicit);
    if let Some(screen) = &screen {
        let target = WriteTarget::Project(&create.project);
        check_unlisted_ids(client, target, &screen.meta, &plan.fields).await?;
        // A clone's copied values are not reported: its sub-tasks have their
        // new parent's team.
        report_inherited_team(screen, &plan.fields, |id| {
            create.warn_overrides || set.contains(id)
        });
    }
    plan.screen = screen;
    Ok(plan)
}

impl CreateFields {
    /// Notes that a document value of `create` lost to an explicit one.
    fn overridden(&mut self, create: &ResolvedJiraCreate, name: &str) {
        if create.warn_overrides {
            self.warnings.push(overridden_warning(name));
        }
    }

    /// Adds a document value, unless another already sets its field.
    fn add(
        &mut self,
        create: &ResolvedJiraCreate,
        name: &str,
        id: String,
        value: serde_json::Value,
    ) -> Result<()> {
        if id == "description" {
            anyhow::bail!(
                "`{name}` is the description; edit the document body, not `custom_fields`"
            );
        }
        let has_own_key = matches!(id.as_str(), "project" | "issuetype" | "summary")
            || (id == "labels" && !create.labels.is_empty())
            || (id == "parent" && create.parent.is_some());
        if has_own_key || self.fields.contains_key(&id) {
            anyhow::bail!(
                "`custom_fields` entry `{name}` and another frontmatter entry both set field \
                 `{id}`; keep one of them"
            );
        }
        self.fields.insert(id, value);
        Ok(())
    }
}

/// Checks the document's `priority`, when it is sent, against the project's
/// priorities, and sends it as the site spells it. JIRA matches the name
/// case-sensitively and rejects the create with `The priority selected is
/// invalid.` The create screen is not consulted: a priority can be set on a
/// project whose screen does not list it.
async fn check_priority(
    client: &AtlassianClient,
    create: &ResolvedJiraCreate,
    plan: &mut CreateFields,
) -> Result<()> {
    // The document's priority, unless an explicit value replaced it.
    let Some(requested) = plan
        .fields
        .get("priority")
        .and_then(|value| value.get("name"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
    else {
        return Ok(());
    };
    let names: Vec<String> = client
        .get_priorities(Some(&create.project))
        .await
        .context("Failed to read the priorities, to check `priority`")?
        .into_iter()
        .map(|priority| priority.name)
        .collect();
    let found = site_spelling(&requested, &names).ok_or_else(|| {
        anyhow::anyhow!(
            "`priority: {requested}` is not a priority of project {}; use one of: {}",
            create.project,
            names.join(", ")
        )
    })?;
    plan.fields
        .insert("priority".to_string(), serde_json::json!({ "name": found }));
    Ok(())
}

/// Adds the document's `custom_fields:` and body sections to `plan`.
async fn plan_document_custom_fields(
    client: &AtlassianClient,
    create: &ResolvedJiraCreate,
    screen: &EditMeta,
    explicit: &BTreeMap<String, serde_json::Value>,
    plan: &mut CreateFields,
) -> Result<()> {
    // Every field of the site, read only for a name the screen does not have.
    let mut site: Option<Vec<JiraField>> = None;
    let mut off_screen = Vec::new();
    let mut unsupported = Vec::new();
    // Values given only by a custom field ID of another site.
    let mut other_ids = Vec::new();
    // Two of the document's values for one field are refused (issue #599).
    let mut claims = FieldClaims::default();
    // A custom field ID in a document of another site is that site's.
    let of_this_site = create.site.is_of(client.instance_url());

    for (name, value) in &create.custom_scalars {
        if is_other_sites_id(name, of_this_site) {
            // An empty entry asks for nothing, so nothing is lost.
            if !is_empty_value(value) {
                if explicit.contains_key(name) {
                    plan.overridden(create, name);
                } else {
                    other_ids.push(name.clone());
                }
            }
            continue;
        }
        // The field a clone read the entry from is the one meant, when the
        // screen has it, whatever else has its name.
        let source = create.source_ids.get(name).map(String::as_str);
        let on_screen = source.filter(|id| screen.fields.contains_key(*id));
        let named = match on_screen {
            Some(id) => vec![id],
            None => matching_ids(screen, name),
        };
        if let Some(source) = source {
            if on_screen.is_none()
                && !named.is_empty()
                && is_namesake(site_fields(client, &mut site).await?, source, &named)
            {
                off_screen.push(format!("{name} ({source})"));
                continue;
            }
        }
        let key = on_screen.unwrap_or(name);
        let one = BTreeMap::from([(key.to_string(), value.clone())]);
        match named.as_slice() {
            [] if site_has_field(client, &mut site, &[name]).await? => {
                off_screen.push(name.clone());
                continue;
            }
            [id] => {
                // As on a write, an explicit value of the field replaces the
                // document's, however either names it. An explicit summary is
                // such a value too.
                if explicit.contains_key(*id) || (*id == "summary" && create.summary_explicit) {
                    // An empty entry asks for nothing, so nothing is lost.
                    if !is_empty_value(value) {
                        plan.overridden(create, name);
                    }
                    continue;
                }
                if !screen.fields.get(*id).is_some_and(accepts_document_value) {
                    unsupported.push(name.clone());
                    continue;
                }
                if is_empty_value(value) {
                    continue;
                }
                // As for a custom field ID, a team ID of another site is that
                // site's.
                if !of_this_site
                    && screen.fields.get(*id).is_some_and(is_team_field)
                    && gives_team_id(value)
                {
                    plan.warnings.push(other_sites_team_warning(name));
                    continue;
                }
                claims.claim(screen, id, FieldSource::Entry(name))?;
            }
            // No field or several: the resolver says which.
            _ => {}
        }
        let teams = offer_teams(client, &one, screen).await?;
        let resolved = match resolve_custom_fields(&one, &[], &teams) {
            Ok(resolved) => resolved,
            // A user named without an account ID is not looked up.
            Err(err) if err.downcast_ref::<UserWithoutAccountId>().is_some() => {
                plan.warnings.push(user_without_account_id_warning(name));
                continue;
            }
            // Logged work (`timeSpent`) without estimates has nothing to set on a new issue.
            Err(err) if err.downcast_ref::<EmptyTimeTracking>().is_some() => continue,
            // Closed-only sprint history cannot be assigned to a new issue.
            Err(err) if err.downcast_ref::<ClosedSprintsOnly>().is_some() => {
                plan.warnings.push(closed_sprints_only_warning(name));
                continue;
            }
            Err(err) => {
                let target = WriteTarget::Project(&create.project);
                let err = saying_archived(client, target, &one, screen, err).await;
                return Err(on_create_screen(err));
            }
        };
        for (id, payload) in resolved {
            plan.add(create, name, id, payload)?;
        }
    }

    for section in &create.custom_sections {
        // A tag with no name but the ID leaves nothing to find the field by.
        if is_other_sites_id(&section.name, of_this_site) {
            if !section.body.trim().is_empty() {
                if explicit.contains_key(&section.name) {
                    plan.overridden(create, &section.name);
                } else {
                    other_ids.push(section.name.clone());
                }
            }
            continue;
        }
        let section = local_section(screen, section, of_this_site);
        let section = section.as_ref();
        if !screen.fields.contains_key(&section.id) {
            let named = matching_ids(screen, &section.name);
            if named.is_empty() {
                if site_has_field(client, &mut site, &[&section.id, &section.name]).await? {
                    off_screen.push(section.name.clone());
                    continue;
                }
            } else if of_this_site
                && is_namesake(site_fields(client, &mut site).await?, &section.id, &named)
            {
                // The ID tells it from the field of its name that the screen
                // has, whose value it is not (issue #626).
                off_screen.push(format!("{} ({})", section.name, section.id));
                continue;
            }
        }
        // The field is found first: a section that an explicit value replaces
        // is not converted, so its Markdown cannot fail the create.
        let (id, _) = resolve_section_field(screen, section).map_err(on_create_screen)?;
        // An explicit summary replaces it too, as it does an entry.
        if explicit.contains_key(&id) || (id == "summary" && create.summary_explicit) {
            if !section.body.trim().is_empty() {
                plan.overridden(create, &section.name);
            }
            continue;
        }
        let one = std::slice::from_ref(section);
        for (id, payload) in
            resolve_custom_fields(&BTreeMap::new(), one, screen).map_err(on_create_screen)?
        {
            claims.claim(screen, &id, FieldSource::Section(&section.name))?;
            plan.add(create, &section.name, id, payload)?;
        }
    }

    if !off_screen.is_empty() {
        plan.warnings.push(format!(
            "not set, as the create screen of {} {} does not have them: {}",
            create.project,
            create.issue_type,
            quoted(&off_screen)
        ));
    }
    if !unsupported.is_empty() {
        plan.warnings.push(format!(
            "not set, as a document cannot set fields of their types: {}",
            quoted(&unsupported)
        ));
    }
    if !other_ids.is_empty() {
        plan.warnings.push(format!(
            "not set, as the document's `instance` is another site, where these IDs may name \
             other fields: {}",
            quoted(&other_ids)
        ));
    }
    Ok(())
}

/// Whether the site has a field with one of `names` as its ID or name.
async fn site_has_field(
    client: &AtlassianClient,
    site: &mut Option<Vec<JiraField>>,
    names: &[&str],
) -> Result<bool> {
    Ok(site_fields(client, site)
        .await?
        .iter()
        .any(|field| names.iter().any(|n| field.id == *n || field.name == *n)))
}

/// Whether a document value holds nothing to set on a new issue.
fn is_empty_value(value: &serde_norway::Value) -> bool {
    match value {
        serde_norway::Value::Null => true,
        serde_norway::Value::String(s) => s.is_empty(),
        serde_norway::Value::Sequence(items) => items.is_empty(),
        serde_norway::Value::Mapping(entries) => entries.is_empty(),
        _ => false,
    }
}

/// Field names for a message, each in backticks.
fn quoted(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
    quoted.join(", ")
}

/// Creates the issue `create` describes as an `issue_type`
/// ([`CreateFields::issue_type`]), with the fields [`plan_create_fields`]
/// resolved for it.
pub async fn create_planned_jira_issue(
    client: &AtlassianClient,
    create: &ResolvedJiraCreate,
    issue_type: &str,
    fields: &BTreeMap<String, serde_json::Value>,
) -> Result<JiraCreatedIssue> {
    client
        .create_issue_with_custom_fields(
            &create.project,
            issue_type,
            create.summary_for(fields),
            create.description_adf(fields),
            &create.labels,
            fields,
        )
        .await
}

// ── Confluence ──────────────────────────────────────────────────────────────

/// Resolved inputs for creating a Confluence page or blog post, plus
/// shadowed-field records.
#[derive(Debug)]
pub struct ResolvedConfluenceCreate {
    /// Target space key.
    pub space_key: String,
    /// Page title.
    pub title: String,
    /// Optional parent page ID. Always `None` for a blog post.
    pub parent_id: Option<String>,
    /// Whether to publish the page or create it as a draft.
    pub status: PageStatus,
    /// Validated ADF body.
    pub adf: ValidatedAdfDocument,
    /// Frontmatter values shadowed by an explicit override.
    pub shadowed: Vec<ShadowedField>,
    /// What the document says about the site it came from.
    pub site: DocumentSite,
}

impl ResolvedConfluenceCreate {
    /// For a page created at the root level of its space, which has no
    /// parent: drops the parent the document names, and returns the warning,
    /// without a `warning: ` prefix, that says so. A parent given as an
    /// argument is to be refused before this, as
    /// [`NewContentOptions::check`] does.
    ///
    /// [`NewContentOptions::check`]: crate::atlassian::confluence_types::NewContentOptions::check
    pub fn drop_parent_for_root_level(&mut self) -> Option<String> {
        self.site.parent = None;
        let parent = self.parent_id.take().filter(|id| !id.trim().is_empty())?;
        Some(format!(
            "frontmatter `parent_id` (\"{parent}\") was not applied: the page is created at the \
             root level of the space"
        ))
    }
}

/// What a document's frontmatter says about the site it came from.
///
/// The document is resolved before a client is built, so this is kept for the
/// create to check against the site it is made on once that is known (see
/// [`Self::check`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocumentSite {
    /// What the document creates, which names its parent.
    pub creates: Creates,
    /// The frontmatter `instance`, trimmed. Empty when the document does not
    /// say.
    pub instance: String,
    /// The document's parent the create uses (a page's `parent_id`, an
    /// issue's `parent`): `None` when the document has none, or an explicit
    /// parent overrides it.
    pub parent: Option<String>,
}

/// What a create from a document makes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Creates {
    /// A Confluence page or blog post, whose parent is a page ID.
    #[default]
    Page,
    /// A JIRA issue, whose parent is an issue key.
    Issue,
}

impl DocumentSite {
    /// Whether the document is of the site at `instance_url`, or does not say.
    pub fn is_of(&self, instance_url: &str) -> bool {
        self.instance.is_empty() || same_site(&self.instance, instance_url)
    }

    /// Checks the document's site against `instance_url`, the site the create
    /// is made on, before any request.
    ///
    /// A document from another site is refused when the create would use its
    /// parent, since a page ID or an issue key identifies a page or an issue
    /// only together with its site (as a write refuses a document whose
    /// `page_id` or `key` is from another site). Otherwise it is created, and a
    /// warning (see [`crate::atlassian::warnings`]) says so.
    pub fn check(&self, instance_url: &str) -> Result<()> {
        if self.is_of(instance_url) {
            return Ok(());
        }
        if let Some(parent) = &self.parent {
            let (what, id, explicit, key) = match self.creates {
                Creates::Page => (
                    "page",
                    "a page ID names a page",
                    "`--parent`, the `parent_id` parameter over MCP",
                    "parent_id",
                ),
                Creates::Issue => (
                    "issue",
                    "an issue key names an issue",
                    "`--set-field parent=<KEY>` on the CLI",
                    "parent",
                ),
            };
            anyhow::bail!(
                "Refusing to create the {what} under parent {parent}: the document's `instance` \
                 is {}, but the {what} is being created on {instance_url}, and {id} only on its \
                 own site. Create it on that site, pass the parent explicitly ({explicit}), or \
                 change or remove the `instance` and `{key}` lines",
                self.instance
            );
        }
        crate::atlassian::warnings::report(format!(
            "the document's `instance` is {}, but it is being created on {instance_url}",
            self.instance
        ));
        Ok(())
    }
}

/// Resolves a JFM `document` plus explicit overrides into the fields to create
/// a page or blog post (`content_type`) with.
///
/// Takes the document `confluence_read` emits, one with fewer keys, or a body
/// with no frontmatter at all; a frontmatter block must say
/// `type: confluence`, and a key `confluence_read` does not write is rejected
/// with the known key it most likely means. Precedence is override →
/// frontmatter, and the space and title must come from one or the other. The
/// frontmatter `status` decides between a published page (`current`, none, or
/// the `historical` of a document read at an older version) and a `draft`; any
/// other status is rejected.
///
/// As on a write, a blog post's document (`content_type: blogpost`) does not
/// make a page, nor a page's (one with a `page_id` that does not say
/// `content_type: blogpost`) a blog post. A blog post has no parent, so a
/// document with a `parent_id` does not make one either.
pub fn resolve_confluence_create(
    content_type: ConfluenceContentType,
    document: &str,
    override_space: Option<&str>,
    override_title: Option<&str>,
    override_parent: Option<&str>,
) -> Result<ResolvedConfluenceCreate> {
    let (fm_yaml, body) = split_frontmatter(document)?;
    let fm = match fm_yaml {
        None => {
            reject_adf_json(&body)?;
            ConfluenceFrontmatter::default()
        }
        Some(yaml) => {
            let value: serde_norway::Value =
                serde_norway::from_str(yaml).context("Failed to parse JFM frontmatter YAML")?;
            if value.is_null() {
                // An empty block says nothing, like no block.
                ConfluenceFrontmatter::default()
            } else {
                // A key the create does not know, such as `parent` for
                // `parent_id`, would otherwise be dropped (issue #264). It is
                // checked first, so a misspelt key is not hidden behind an
                // error in another value.
                if let Some(keys) = value.as_mapping().filter(|keys| {
                    keys.get("type").and_then(serde_norway::Value::as_str) == Some("confluence")
                }) {
                    check_frontmatter_keys(keys)?;
                }
                match serde_norway::from_value(value)
                    .context("Failed to parse JFM frontmatter YAML")?
                {
                    JfmFrontmatter::Confluence(mut fm) => {
                        fm.keep_text_as_written(yaml);
                        fm
                    }
                    JfmFrontmatter::Jira(_) => {
                        anyhow::bail!(
                            "Cannot create a Confluence {content_type} from JIRA frontmatter"
                        );
                    }
                }
            }
        }
    };
    match content_type {
        ConfluenceContentType::Page if fm.content_type == ConfluenceContentType::BlogPost => {
            anyhow::bail!(
                "The document is a blog post's (`content_type: blogpost`): create it with \
                 `jiraiya confluence blog create` or the `confluence_blog_create` tool, or remove \
                 the `content_type` line to create a page"
            );
        }
        ConfluenceContentType::BlogPost
            if fm.content_type == ConfluenceContentType::Page && !fm.page_id.trim().is_empty() =>
        {
            anyhow::bail!(
                "The document is a page's (it has a `page_id` and no `content_type: blogpost`): \
                 create it with `jiraiya confluence create` or the `confluence_create` tool, or \
                 remove the `page_id` line to create a blog post"
            );
        }
        ConfluenceContentType::BlogPost
            if override_parent.is_some()
                || fm
                    .parent_id
                    .as_deref()
                    .is_some_and(|id| !id.trim().is_empty()) =>
        {
            anyhow::bail!("A blog post has no parent page: remove the `parent_id`");
        }
        _ => {}
    }

    let status = match fm.status.as_deref().map(str::trim) {
        None | Some("") => PageStatus::Current,
        Some(wanted) if wanted.eq_ignore_ascii_case(HISTORICAL_STATUS) => PageStatus::Current,
        Some(wanted) => PageStatus::parse(wanted).ok_or_else(|| {
            anyhow::anyhow!(
                "A {content_type} cannot be created with `status: {wanted}`: use `current` or \
                 `draft`, or remove the line"
            )
        })?,
    };

    let adf = markdown_to_validated_adf(&body)?;
    check_body(&adf, LinkWrite::Create)?;

    let mut shadowed = Vec::new();

    let fm_space = (!fm.space_key.is_empty()).then(|| fm.space_key.clone());
    let space_key = resolve_override("space_key", override_space, fm_space, &mut shadowed)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Space key is required: set `space_key:` in the frontmatter, or pass `--space` \
                 (the `space_key` parameter over MCP)"
            )
        })?;

    let fm_title = (!fm.title.is_empty()).then(|| fm.title.clone());
    let title =
        resolve_override("title", override_title, fm_title, &mut shadowed).ok_or_else(|| {
            anyhow::anyhow!(
                "Title is required: set `title:` in the frontmatter, or pass `--title` (the \
                 `title` parameter over MCP)"
            )
        })?;

    let site = DocumentSite {
        creates: Creates::Page,
        instance: fm.instance.trim().to_string(),
        parent: fm
            .parent_id
            .clone()
            .filter(|id| override_parent.is_none() && !id.trim().is_empty()),
    };
    let parent_id = resolve_override("parent_id", override_parent, fm.parent_id, &mut shadowed);
    // A blank frontmatter `parent_id` was let through above; it means none.
    let parent_id = match content_type {
        ConfluenceContentType::Page => parent_id,
        ConfluenceContentType::BlogPost => None,
    };

    Ok(ResolvedConfluenceCreate {
        space_key,
        title,
        parent_id,
        status,
        adf,
        shadowed,
        site,
    })
}

/// Refuses an ADF document given where markdown is expected, which would
/// otherwise become a page of JSON text.
fn reject_adf_json(body: &str) -> Result<()> {
    let is_adf = serde_json::from_str::<serde_json::Value>(body.trim())
        .is_ok_and(|value| value.get("type").and_then(serde_json::Value::as_str) == Some("doc"));
    if is_adf {
        anyhow::bail!(
            "The input is an ADF document, not markdown: pass `--format adf` (over MCP, give it \
             as `content` with `format: adf`)"
        );
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::account_id::ACCOUNT_ID_FORMS;
    use crate::atlassian::jira_write::MATCH_RULE;

    #[test]
    fn a_description_with_a_mark_jira_refuses_is_refused() {
        let document = "---\nproject: PROJ\nsummary: S\n---\n\n***\n{breakout=wide}\n";
        let err = resolve_jira_create(document, None, None, None, Vec::new())
            .expect_err("the description was taken");
        assert!(err.to_string().contains("`breakout` on a `rule`"), "{err}");
    }

    #[test]
    fn a_parent_url_is_refused_before_anything_is_read() {
        // Issue #657.
        let url = "https://example.atlassian.net/browse/PROJ-1";
        let doc = format!("---\nproject: PROJ\nsummary: S\nparent: {url}\n---\n");
        let set = |value: &str| vec![("Parent".to_string(), value.into())];
        for (document, set_fields) in [
            (doc.as_str(), Vec::new()),
            ("---\nproject: PROJ\nsummary: S\n---\n", set(url)),
        ] {
            let err = resolve_jira_create(document, None, None, None, set_fields).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("`parent` takes an issue key, not a URL ({url}): give PROJ-1")
            );
        }
        // An explicit key replaces the document's URL.
        resolve_jira_create(&doc, None, None, None, set("PROJ-2")).unwrap();
    }

    const JIRA_DOC: &str =
        "---\ntype: jira\ninstance: https://org.atlassian.net\nkey: PROJ-123\nsummary: Title\n---\n\nBody\n";

    #[test]
    fn jira_derives_project_from_key() {
        let r = resolve_jira_create(JIRA_DOC, None, None, None, vec![]).unwrap();
        assert_eq!(r.project, "PROJ");
        assert_eq!(r.summary.as_deref(), Some("Title"));
        assert_eq!(r.issue_type, "Task");
        assert!(r.shadowed.is_empty());
    }

    #[test]
    fn jira_explicit_project_field_wins_over_key() {
        let doc = "---\ntype: jira\nkey: ABC-1\nproject: XYZ\nsummary: T\n---\n\nB\n";
        let r = resolve_jira_create(doc, None, None, None, vec![]).unwrap();
        assert_eq!(r.project, "XYZ");
    }

    #[test]
    fn jira_override_records_shadowed() {
        let r = resolve_jira_create(JIRA_DOC, Some("NEW"), None, None, vec![]).unwrap();
        assert_eq!(r.project, "NEW");
        assert_eq!(r.shadowed.len(), 1);
        assert_eq!(r.shadowed[0].field, "project");
        assert_eq!(r.shadowed[0].frontmatter_value, "PROJ");
        assert_eq!(r.shadowed[0].override_value, "NEW");
        assert!(r.shadowed[0].warning_line().contains("PROJ"));
        assert!(r.shadowed[0].warning_line().contains("NEW"));
    }

    #[test]
    fn jira_equal_override_is_not_shadowed() {
        let r = resolve_jira_create(JIRA_DOC, Some("PROJ"), None, None, vec![]).unwrap();
        assert_eq!(r.project, "PROJ");
        assert!(r.shadowed.is_empty());
    }

    #[test]
    fn jira_no_frontmatter_uses_overrides() {
        let r =
            resolve_jira_create("just a body\n", Some("PROJ"), Some("S"), None, vec![]).unwrap();
        assert_eq!(r.project, "PROJ");
        assert_eq!(r.summary.as_deref(), Some("S"));
        assert!(r.shadowed.is_empty());
    }

    #[test]
    fn jira_missing_project_errors() {
        let doc = "---\ntype: jira\nsummary: No project\n---\n\nB\n";
        let err = resolve_jira_create(doc, None, None, None, vec![]).unwrap_err();
        assert!(err.to_string().contains("Project key is required"));
    }

    #[test]
    fn jira_missing_summary_errors() {
        let doc = "---\ntype: jira\nproject: PROJ\n---\n\nB\n";
        let err = resolve_jira_create(doc, None, None, None, vec![]).unwrap_err();
        assert_eq!(err.to_string(), SUMMARY_REQUIRED);
    }

    #[test]
    fn jira_rejects_confluence_frontmatter() {
        let doc = "---\ntype: confluence\nspace_key: ENG\ntitle: T\n---\n\nB\n";
        let err = resolve_jira_create(doc, None, None, None, vec![]).unwrap_err();
        assert!(err.to_string().contains("Confluence"));
    }

    const CONF_DOC: &str =
        "---\ntype: confluence\ninstance: https://org.atlassian.net\npage_id: '7'\ntitle: Page\nspace_key: ENG\n---\n\nBody\n";

    #[test]
    fn confluence_resolves_from_frontmatter() {
        let r = resolve_confluence_create(ConfluenceContentType::Page, CONF_DOC, None, None, None)
            .unwrap();
        assert_eq!(r.space_key, "ENG");
        assert_eq!(r.title, "Page");
        assert!(r.shadowed.is_empty());
    }

    #[test]
    fn confluence_create_follows_the_frontmatter_status() {
        for (line, expected) in [
            ("", PageStatus::Current),
            ("status: current\n", PageStatus::Current),
            ("status: draft\n", PageStatus::Draft),
            ("status: Draft\n", PageStatus::Draft),
            ("status: historical\n", PageStatus::Current),
        ] {
            let doc = CONF_DOC.replace("space_key: ENG\n", &format!("space_key: ENG\n{line}"));
            let r = resolve_confluence_create(ConfluenceContentType::Page, &doc, None, None, None)
                .unwrap();
            assert_eq!(r.status, expected, "{line:?}");
        }
    }

    #[test]
    fn confluence_create_rejects_other_statuses() {
        for status in ["trashed", "archived", "published"] {
            let doc = CONF_DOC.replace(
                "space_key: ENG\n",
                &format!("space_key: ENG\nstatus: {status}\n"),
            );
            let err =
                resolve_confluence_create(ConfluenceContentType::Page, &doc, None, None, None)
                    .unwrap_err();
            assert!(err.to_string().contains(status), "{err}");
        }
    }

    #[test]
    fn confluence_override_records_shadowed() {
        let r = resolve_confluence_create(
            ConfluenceContentType::Page,
            CONF_DOC,
            Some("NEW"),
            None,
            None,
        )
        .unwrap();
        assert_eq!(r.space_key, "NEW");
        assert_eq!(r.shadowed.len(), 1);
        assert_eq!(r.shadowed[0].field, "space_key");
    }

    #[test]
    fn confluence_rejects_jira_frontmatter() {
        let doc = "---\ntype: jira\nkey: PROJ-1\nsummary: T\ninstance: https://o.net\n---\n\nB\n";
        let err = resolve_confluence_create(ConfluenceContentType::Page, doc, None, None, None)
            .unwrap_err();
        assert!(err.to_string().contains("JIRA"));
    }

    #[test]
    fn confluence_missing_space_errors() {
        // Empty `space_key:` with no override → space-required error.
        let doc =
            "---\ntype: confluence\ninstance: https://o.net\ntitle: T\nspace_key: ''\n---\n\nB\n";
        let err = resolve_confluence_create(ConfluenceContentType::Page, doc, None, None, None)
            .unwrap_err();
        assert!(err.to_string().contains("Space key is required"));
    }

    #[test]
    fn confluence_missing_title_errors() {
        // Space present, empty `title:` with no override → title-required error.
        let doc =
            "---\ntype: confluence\ninstance: https://o.net\ntitle: ''\nspace_key: ENG\n---\n\nB\n";
        let err = resolve_confluence_create(ConfluenceContentType::Page, doc, None, None, None)
            .unwrap_err();
        assert!(err.to_string().contains("Title is required"));
    }

    #[test]
    fn confluence_missing_values_name_the_flag_and_the_parameter() {
        let doc = "---\ntype: confluence\ntitle: T\n---\n\nB\n";
        let err = resolve_confluence_create(ConfluenceContentType::Page, doc, None, None, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`--space`"), "{err}");
        assert!(err.contains("`space_key` parameter"), "{err}");

        let doc = "---\ntype: confluence\nspace_key: ENG\n---\n\nB\n";
        let err = resolve_confluence_create(ConfluenceContentType::Page, doc, None, None, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Title is required"), "{err}");
        assert!(err.contains("`--title`"), "{err}");
    }

    #[test]
    fn confluence_omitted_keys_come_from_the_overrides() {
        // Neither `instance`, `title` nor `space_key` is needed in the document
        // when the overrides supply them; none of them is then shadowed.
        let doc = "---\ntype: confluence\n---\n\nBody\n";
        let r = resolve_confluence_create(
            ConfluenceContentType::Page,
            doc,
            Some("ENG"),
            Some("New page"),
            None,
        )
        .unwrap();
        assert_eq!(r.space_key, "ENG");
        assert_eq!(r.title, "New page");
        assert!(r.shadowed.is_empty());

        let doc = "---\ntype: confluence\ninstance: https://o.net\n---\n\nBody\n";
        let r = resolve_confluence_create(
            ConfluenceContentType::Page,
            doc,
            Some("ENG"),
            Some("New page"),
            None,
        )
        .unwrap();
        assert_eq!(r.title, "New page");
    }

    #[test]
    fn confluence_creates_from_a_body_without_frontmatter() {
        for document in ["just body\n", "---\n---\n\njust body\n"] {
            let r = resolve_confluence_create(
                ConfluenceContentType::Page,
                document,
                Some("ENG"),
                Some("New page"),
                Some("123"),
            )
            .unwrap();
            assert_eq!(r.space_key, "ENG", "{document:?}");
            assert_eq!(r.title, "New page");
            assert_eq!(r.parent_id.as_deref(), Some("123"));
            assert_eq!(r.status, PageStatus::Current);
            let adf = serde_json::to_string(&r.adf).unwrap();
            assert!(adf.contains("just body"), "{adf}");
        }

        let blog = resolve_confluence_create(
            ConfluenceContentType::BlogPost,
            "just body\n",
            Some("ENG"),
            Some("News"),
            None,
        )
        .unwrap();
        assert_eq!(blog.title, "News");

        let err = resolve_confluence_create(
            ConfluenceContentType::Page,
            "just body\n",
            None,
            Some("T"),
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("Space key is required"), "{err}");
    }

    #[test]
    fn confluence_refuses_adf_json_given_as_markdown() {
        let adf = r#"{"version":1,"type":"doc","content":[]}"#;
        let err = resolve_confluence_create(
            ConfluenceContentType::Page,
            adf,
            Some("ENG"),
            Some("T"),
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("--format adf"), "{err}");
        // Other JSON is markdown text like any other.
        for body in [r#"{"type":"note"}"#, "[1, 2]", "{not json"] {
            resolve_confluence_create(
                ConfluenceContentType::Page,
                body,
                Some("ENG"),
                Some("T"),
                None,
            )
            .unwrap();
        }
    }

    #[test]
    fn confluence_create_takes_integer_ids() {
        let doc = "---\ntype: confluence\npage_id: 7\nparent_id: 42\nversion: '3'\ntitle: T\nspace_key: ENG\n---\n\nB\n";
        let r =
            resolve_confluence_create(ConfluenceContentType::Page, doc, None, None, None).unwrap();
        assert_eq!(r.parent_id.as_deref(), Some("42"));
        // An integer `page_id` still marks a page's document.
        let err = resolve_confluence_create(ConfluenceContentType::BlogPost, doc, None, None, None)
            .unwrap_err();
        assert!(err.to_string().contains("page's"), "{err}");
    }

    #[test]
    fn confluence_create_frontmatter_must_be_a_confluence_mapping() {
        for doc in [
            "---\ntitle: T\nspace_key: ENG\n---\n\nB\n",
            "---\n- a list\n---\n\nB\n",
            "---\ntype: confluence\n: [\n---\n\nB\n",
        ] {
            let err = resolve_confluence_create(
                ConfluenceContentType::Page,
                doc,
                Some("ENG"),
                Some("T"),
                None,
            )
            .unwrap_err();
            assert!(
                err.to_string()
                    .contains("Failed to parse JFM frontmatter YAML"),
                "{doc:?}: {err:#}"
            );
        }
    }

    #[test]
    fn confluence_create_rejects_an_unknown_frontmatter_key() {
        // Issue #264: `parent: 42` was dropped, and the page made at the
        // space root.
        let doc = "---\ntype: confluence\ntitle: T\nspace_key: ENG\nparent: 42\n---\n\nB\n";
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let err = resolve_confluence_create(content_type, doc, None, None, None)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(
                    "Unknown Confluence frontmatter key(s): parent (did you mean `parent_id`?)"
                ),
                "{content_type}: {err}"
            );
        }
        // Overrides do not excuse the key, nor does an empty value.
        let doc = "---\ntype: confluence\nlabels:\n---\n\nB\n";
        let err = resolve_confluence_create(
            ConfluenceContentType::Page,
            doc,
            Some("ENG"),
            Some("T"),
            Some("42"),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("key(s): labels."), "{err}");
        // Nor is the key hidden behind an error in another value.
        let doc = "---\ntype: confluence\nparent: 42\nversion: v3\n---\n\nB\n";
        let err = resolve_confluence_create(
            ConfluenceContentType::Page,
            doc,
            Some("ENG"),
            Some("T"),
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("key(s): parent"), "{err}");
    }

    #[test]
    fn confluence_create_takes_every_key_a_read_writes() {
        let doc =
            "---\ntype: confluence\ncontent_type: page\ninstance: https://org.atlassian.net\n\
                   page_id: '7'\ntitle: T\nspace_key: ENG\nstatus: current\nversion: 3\n\
                   parent_id: '42'\n---\n\nB\n";
        let r =
            resolve_confluence_create(ConfluenceContentType::Page, doc, None, None, None).unwrap();
        assert_eq!(r.parent_id.as_deref(), Some("42"));
    }

    #[test]
    fn confluence_create_records_the_document_site() {
        // Issue #277: what the document says about its site is kept for the
        // check made once the client is built.
        let doc = "---\ntype: confluence\ninstance: ' https://a.example.net '\ntitle: T\n\
                   space_key: ENG\nparent_id: 42\n---\n\nB\n";
        let resolve = |parent: Option<&str>, doc: &str| {
            resolve_confluence_create(ConfluenceContentType::Page, doc, None, None, parent)
                .unwrap()
                .site
        };
        assert_eq!(
            resolve(None, doc),
            DocumentSite {
                creates: Creates::Page,
                instance: "https://a.example.net".to_string(),
                parent: Some("42".to_string()),
            }
        );
        // An explicit parent is not the document's.
        assert_eq!(resolve(Some("7"), doc).parent, None);
        // Nor is a blank one any parent.
        let blank = doc.replace("parent_id: 42", "parent_id: ' '");
        assert_eq!(resolve(None, &blank).parent, None);
        // A document without frontmatter says nothing about its site.
        assert_eq!(
            resolve_confluence_create(
                ConfluenceContentType::Page,
                "B\n",
                Some("E"),
                Some("T"),
                None
            )
            .unwrap()
            .site,
            DocumentSite::default()
        );
    }

    #[test]
    fn the_document_site_must_be_the_target_for_its_parent() {
        let site = |instance: &str, parent: Option<&str>| DocumentSite {
            creates: Creates::Page,
            instance: instance.to_string(),
            parent: parent.map(ToString::to_string),
        };
        let check = |site: DocumentSite| {
            crate::atlassian::warnings::collect_sync(|| site.check("https://a.example.net"))
        };
        // The same site, spelt differently, or no site, is silent.
        for instance in ["", "https://a.example.net", "HTTPS://A.example.net/wiki/"] {
            let (result, warnings) = check(site(instance, Some("42")));
            result.unwrap();
            assert!(warnings.is_empty(), "{instance}: {warnings:?}");
        }
        // Another site is reported.
        let (result, warnings) = check(site("https://b.example.net", None));
        result.unwrap();
        assert_eq!(
            warnings,
            [
                "the document's `instance` is https://b.example.net, but it is being created on \
              https://a.example.net"
            ]
        );
        // And refused when the parent is the document's.
        let (result, warnings) = check(site("https://b.example.net", Some("42")));
        assert_eq!(
            result.unwrap_err().to_string(),
            "Refusing to create the page under parent 42: the document's `instance` is \
             https://b.example.net, but the page is being created on https://a.example.net, and \
             a page ID names a page only on its own site. Create it on that site, pass the \
             parent explicitly (`--parent`, the `parent_id` parameter over MCP), or change or \
             remove the `instance` and `parent_id` lines"
        );
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn jira_create_records_the_document_site() {
        // Issue #291: what a JIRA document says about its site is kept for
        // the check made once the client is built.
        let doc = "---\ntype: jira\ninstance: ' https://a.example.net '\nproject: PROJ\n\
                   summary: S\nparent: PROJ-48\n---\n\nB\n";
        let resolve = |doc: &str, fields: Vec<(String, serde_norway::Value)>| {
            resolve_jira_create(doc, None, None, None, fields)
                .unwrap()
                .site
        };
        assert_eq!(
            resolve(doc, vec![]),
            DocumentSite {
                creates: Creates::Issue,
                instance: "https://a.example.net".to_string(),
                parent: Some("PROJ-48".to_string()),
            }
        );
        // A `--set-field` for the parent overrides the document's, by its ID
        // or its name.
        for name in ["parent", "Parent"] {
            let fields = vec![(name.to_string(), "PROJ-7".into())];
            assert_eq!(resolve(doc, fields).parent, None, "{name}");
        }
        // A blank parent is none, and other fields leave the parent alone.
        let blank = doc.replace("parent: PROJ-48", "parent: ' '");
        assert_eq!(resolve(&blank, vec![]).parent, None);
        let fields = vec![("Story Points".to_string(), 3.into())];
        assert_eq!(resolve(doc, fields).parent.as_deref(), Some("PROJ-48"));
        // A document without frontmatter says nothing about its site.
        let site = resolve_jira_create("B\n", Some("PROJ"), Some("S"), None, vec![])
            .unwrap()
            .site;
        assert_eq!((site.instance.as_str(), site.parent), ("", None));
    }

    #[test]
    fn an_issue_from_another_site_is_refused_for_its_parent() {
        let site = DocumentSite {
            creates: Creates::Issue,
            instance: "https://b.example.net".to_string(),
            parent: Some("PROJ-48".to_string()),
        };
        let (result, warnings) =
            crate::atlassian::warnings::collect_sync(|| site.check("https://a.example.net"));
        assert_eq!(
            result.unwrap_err().to_string(),
            "Refusing to create the issue under parent PROJ-48: the document's `instance` is \
             https://b.example.net, but the issue is being created on https://a.example.net, and \
             an issue key names an issue only on its own site. Create it on that site, pass the \
             parent explicitly (`--set-field parent=<KEY>` on the CLI), or change or remove the \
             `instance` and `parent` lines"
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        // Without the parent, it is reported as a page is.
        let site = DocumentSite {
            parent: None,
            ..site
        };
        let (result, warnings) =
            crate::atlassian::warnings::collect_sync(|| site.check("https://a.example.net"));
        result.unwrap();
        assert_eq!(
            warnings,
            [
                "the document's `instance` is https://b.example.net, but it is being created on \
                 https://a.example.net"
            ]
        );
    }

    #[test]
    fn jira_create_reads_a_numeric_summary_as_written() {
        // Issue #291: these failed with "invalid type: integer" (or floating
        // point), and must not read as other digits.
        for summary in ["2024", "1.10", "0x10", "+1", "True"] {
            let doc = format!("---\ntype: jira\nproject: PROJ\nsummary: {summary}\n---\n\nB\n");
            let r = resolve_jira_create(&doc, None, None, None, vec![]).unwrap();
            assert_eq!(r.summary.as_deref(), Some(summary));
        }
        // A null summary is none, and a list is still refused.
        let doc = "---\ntype: jira\nproject: PROJ\nsummary:\n---\n\nB\n";
        let err = resolve_jira_create(doc, None, None, None, vec![]).unwrap_err();
        assert_eq!(err.to_string(), SUMMARY_REQUIRED);
        let doc = "---\ntype: jira\nproject: PROJ\nsummary: [a]\n---\n\nB\n";
        let err = resolve_jira_create(doc, None, None, None, vec![]).unwrap_err();
        assert!(format!("{err:#}").contains("a summary, as text"), "{err:#}");
    }

    #[test]
    fn jira_create_reads_numeric_text_fields_and_labels_as_written() {
        // Issue #299: these failed with "invalid type: integer".
        let doc = "---\ntype: jira\nproject: 0x10\nsummary: S\nlabels: [2024, 0x10]\n\
                   issue_type: 10001\npriority: 1\nassignee: 2024\nparent: 1.10\n---\n\nB\n";
        let r = resolve_jira_create(doc, None, None, None, vec![]).unwrap();
        assert_eq!(r.project, "0x10");
        assert_eq!(r.labels, ["2024", "0x10"]);
        assert_eq!(r.issue_type, "10001");
        assert_eq!(r.priority.as_deref(), Some("1"));
        assert_eq!(r.assignee.as_deref(), Some("2024"));
        assert_eq!(r.parent.as_deref(), Some("1.10"));
        // A numeric key is read as written too, and gives the project.
        let doc = "---\ntype: jira\nkey: 0x10\nsummary: S\n---\n\nB\n";
        let r = resolve_jira_create(doc, None, None, None, vec![]).unwrap();
        assert_eq!(r.project, "0x10");
        // A null label is empty, which the label check refuses.
        let doc = "---\ntype: jira\nproject: P\nsummary: S\nlabels: [a, ~]\n---\n\nB\n";
        let err = resolve_jira_create(doc, None, None, None, vec![]).unwrap_err();
        assert!(format!("{err:#}").contains("must not be empty"), "{err:#}");
    }

    #[test]
    fn confluence_create_reads_a_numeric_title_and_space_key_as_written() {
        // Issue #277: these failed with "invalid type: integer", and must not
        // read as other digits.
        for (title, space_key) in [("2024", "42"), ("1.10", "0x10"), ("True", "+1")] {
            let doc = format!(
                "---\ntype: confluence\ntitle: {title}\nspace_key: {space_key}\n---\n\nB\n"
            );
            let r = resolve_confluence_create(ConfluenceContentType::Page, &doc, None, None, None)
                .unwrap();
            assert_eq!((r.title.as_str(), r.space_key.as_str()), (title, space_key));
        }
    }

    #[test]
    fn confluence_create_keeps_its_errors_for_other_frontmatter() {
        // The key check is for a Confluence document: a Jira one, or one with
        // no `type`, fails as before.
        let doc = "---\ntype: jira\nkey: PROJ-2\nsummary: S\ninstance: https://o.net\nparent: PROJ-1\n---\n\nB\n";
        let err = resolve_confluence_create(ConfluenceContentType::Page, doc, None, None, None)
            .unwrap_err();
        assert!(err.to_string().contains("JIRA frontmatter"), "{err}");
        let doc = "---\nparent: 42\n---\n\nB\n";
        let err = resolve_confluence_create(
            ConfluenceContentType::Page,
            doc,
            Some("ENG"),
            Some("T"),
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("Failed to parse JFM frontmatter YAML"),
            "{err:#}"
        );
    }

    #[test]
    fn prepend_warnings_noop_when_empty() {
        assert_eq!(prepend_warnings(&[], "body".to_string()), "body");
    }

    #[test]
    fn prepend_warnings_puts_one_line_per_field_before_the_body() {
        let shadowed = ShadowedField {
            field: "title",
            frontmatter_value: "A".to_string(),
            override_value: "B".to_string(),
        };
        assert_eq!(
            prepend_warnings(&[shadowed.clone(), shadowed], "12345".to_string()),
            "warning: frontmatter `title` (\"A\") was overridden by an explicit `title` \
             argument (\"B\")\nwarning: frontmatter `title` (\"A\") was overridden by an \
             explicit `title` argument (\"B\")\n12345"
        );
    }

    // ── frontmatter handled as `jira write` handles it ──────────────

    fn resolve(frontmatter: &str) -> Result<ResolvedJiraCreate> {
        let doc = format!("---\ntype: jira\nproject: PROJ\nsummary: S\n{frontmatter}---\n\nB\n");
        resolve_jira_create(&doc, None, None, None, vec![])
    }

    #[test]
    fn jira_create_reads_priority_and_assignee() {
        let r = resolve("priority: Major\nassignee: Alice\n").unwrap();
        assert_eq!(r.priority.as_deref(), Some("Major"));
        assert_eq!(r.assignee.as_deref(), Some("Alice"));
        assert!(r.needs_lookup());
        assert!(r.warnings().is_empty());
        assert_eq!(
            offline_create_fields(&r)["priority"],
            serde_json::json!({"name": "Major"})
        );
    }

    /// An invented account ID.
    const BOB_ID: &str = "123456:00000000-0000-0000-0000-00000000000b";

    #[test]
    fn jira_create_takes_the_assignee_account_id_over_the_name() {
        let r = resolve(&format!("assignee: Alice\nassignee_account_id: {BOB_ID}\n")).unwrap();
        assert_eq!(r.assignee, None);
        assert_eq!(r.assignee_account_id.as_deref(), Some(BOB_ID));
        // Nothing is looked up: the ID is sent as it is.
        assert!(!r.needs_lookup());
        assert!(r.warnings().is_empty());
        assert_eq!(
            serde_json::to_value(offline_create_fields(&r)).unwrap(),
            serde_json::json!({"assignee": {"accountId": BOB_ID}})
        );
        // An emptied ID leaves the name to decide.
        let r = resolve("assignee: Alice\nassignee_account_id: ''\n").unwrap();
        assert_eq!(
            (r.assignee.as_deref(), r.assignee_account_id),
            (Some("Alice"), None)
        );
    }

    #[test]
    fn jira_create_refuses_an_assignee_account_id_that_is_not_one() {
        let err = resolve("assignee_account_id: Alice Smith\n").unwrap_err();
        assert!(
            err.to_string()
                .contains(r#"`assignee_account_id` "Alice Smith" is not an account ID"#),
            "{err}"
        );
    }

    #[test]
    fn jira_create_takes_the_reporter_account_id_and_ignores_the_name() {
        let r = resolve(&format!("reporter: Bob\nreporter_account_id: {BOB_ID}\n")).unwrap();
        assert_eq!(r.reporter_account_id.as_deref(), Some(BOB_ID));
        assert!(r.warnings().is_empty(), "{:?}", r.warnings());
        // The create screen decides whether it can be sent.
        assert!(r.needs_lookup());
        // An emptied ID is an absent one.
        let r = resolve("reporter_account_id: ''\n").unwrap();
        assert_eq!(r.reporter_account_id, None);
        assert!(!r.needs_lookup());
    }

    #[test]
    fn jira_create_notes_that_a_reporter_name_alone_is_not_applied() {
        let r = resolve("reporter: Bob\nreporter_account_id: ''\n").unwrap();
        assert_eq!(
            r.warnings(),
            [
                "`reporter` is not applied: a reporter is set by account ID, so give it in \
              `reporter_account_id`; without one Jira gives the new issue its default reporter"
            ]
        );
        assert!(!r.needs_lookup());
    }

    #[test]
    fn jira_create_notes_what_it_cannot_set() {
        let r = resolve("key: PROJ-9\nstatus: Done\n").unwrap();
        let lines = r.warnings();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].starts_with("`key: PROJ-9` is not applied"),
            "{lines:?}"
        );
        assert_eq!(
            lines[1],
            "`status` is read-only here: the new issue starts in its workflow's first status; \
             use `jira transition` (MCP: `jira_transition`) to move it to \"Done\""
        );
    }

    #[test]
    fn jira_create_refuses_a_reporter_account_id_that_is_not_one() {
        let err = resolve("reporter_account_id: Bob Example\n").unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "`reporter_account_id` \"Bob Example\" is not an account ID: \
                 {ACCOUNT_ID_FORMS}. Find the account ID with `jira user search` (MCP: \
                 `jira_user_search`)"
            )
        );
    }

    #[test]
    fn jira_create_treats_emptied_values_as_absent() {
        let r = resolve(
            "priority:\nassignee: ''\nstatus:\nlabels:\ncustom_fields:\nissue_type:\nkey:\n",
        )
        .unwrap();
        assert_eq!(r.priority, None);
        assert_eq!(r.assignee, None);
        assert_eq!(r.issue_type, "Task");
        assert!(r.labels.is_empty());
        assert!(!r.needs_lookup());
        assert!(r.warnings().is_empty());
    }

    #[test]
    fn jira_create_rejects_unknown_frontmatter() {
        let error = resolve("due_date: 2026-01-01\nissuetype: Bug\n")
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("Unknown JIRA frontmatter key(s): due_date, issuetype."),
            "{error}"
        );
        let error = resolve_jira_create(
            "---\ntype: story\nsummary: S\n---\n",
            Some("P"),
            None,
            None,
            vec![],
        )
        .unwrap_err();
        assert!(error.to_string().contains("type: story"), "{error}");
    }

    /// A site whose `PROJ` Task create screen has a due date, a labels field, a
    /// text field, an attachment field, a reporter and the parent, and which
    /// also has a `Created` field that is not on that screen.
    async fn create_site() -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        let field = |name: &str, kind: &str, items: Option<&str>| {
            let mut schema = serde_json::json!({"type": kind});
            if let Some(items) = items {
                schema["items"] = items.into();
            }
            serde_json::json!({"name": name, "schema": schema})
        };
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "summary": field("Summary", "string", None),
                "description": field("Description", "string", None),
                "priority": field("Priority", "priority", None),
                "labels": field("Labels", "array", Some("string")),
                "duedate": field("Due date", "date", None),
                "attachment": field("Attachment", "array", Some("attachment")),
                "reporter": field("Reporter", "user", None),
                "customfield_1": field("Team notes", "string", None),
                "parent": field("Parent", "issuelink", None),
                "customfield_20": {"name": "Reviewer", "schema": {"type": "user",
                    "custom": "com.atlassian.jira.plugin.system.customfieldtypes:userpicker"}},
                "customfield_21": {"name": "Approvers", "schema": {"type": "array",
                    "items": "user",
                    "custom": "com.atlassian.jira.plugin.system.customfieldtypes:multiuserpicker"}},
            }),
        )
        .await;
        let site: Vec<_> = [
            ("created", "Created"),
            ("comment", "Comment"),
            ("customfield_9", "Elsewhere"),
        ]
        .iter()
        .map(|(id, name)| serde_json::json!({"id": id, "name": name, "custom": false}))
        .collect();
        wiremock::Mock::given(wiremock::matchers::path("/rest/api/3/field"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(site))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::path(
            "/rest/api/3/user/assignable/search",
        ))
        .and(wiremock::matchers::query_param("project", "PROJ"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"accountId": "abc", "displayName": "Alice", "active": true}
            ])),
        )
        .mount(&server)
        .await;
        // No one else on the site, for an assignee the search above misses.
        wiremock::Mock::given(wiremock::matchers::path("/rest/api/3/user/search"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        crate::test_support::mount_project_priorities(&server, "PROJ", &["Major", "Minor"]).await;
        server
    }

    fn client(server: &wiremock::MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap()
    }

    async fn plan(
        frontmatter: &str,
        set_fields: &[(&str, &str)],
    ) -> Result<(CreateFields, wiremock::MockServer)> {
        let mut create = resolve(frontmatter)?;
        create.set_fields = set_fields
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).into()))
            .collect();
        let server = create_site().await;
        let plan = plan_create_fields(&client(&server), &create).await?;
        Ok((plan, server))
    }

    #[tokio::test]
    async fn plan_sets_what_it_can_and_skips_the_rest_with_a_warning() {
        let (plan, _server) = plan(
            "priority: Major\nassignee: Alice\ncustom_fields:\n  Due date: 2026-01-01\n  \
             Team notes: ''\n  Attachment:\n  - id: '1'\n    filename: a.txt\n  \
             Reporter: Alice\n  Comment:\n    total: 0\n  Created: 2026-01-01T00:00:00.000+0000\n",
            &[],
        )
        .await
        .unwrap();

        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({
                "priority": {"name": "Major"},
                "assignee": {"accountId": "abc"},
                "duedate": "2026-01-01"
            })
        );
        assert_eq!(
            plan.warnings,
            [
                "not set, as the create screen of PROJ Task does not have them: \
                 `Comment`, `Created`",
                "not set, as a document cannot set fields of their types: \
                 `Attachment`, `Reporter`",
            ]
        );
    }

    /// A site whose `PROJ` Task create screen has the rich-text fields
    /// `Notes`, of the whole site, and `Plan`, of the project, and which also
    /// has fields of those names that the screen lacks.
    async fn namesake_site() -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        let textarea = "com.atlassian.jira.plugin.system.customfieldtypes:textarea";
        let schema = serde_json::json!({"type": "string", "custom": textarea});
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "customfield_30": {"name": "Notes", "schema": schema},
                "customfield_40": {"name": "Plan", "schema": schema},
            }),
        )
        .await;
        let site: Vec<_> = [
            ("customfield_30", "Notes", None),
            ("customfield_31", "Notes", None),
            ("customfield_32", "Notes", Some("10002")),
            ("customfield_40", "Plan", Some("10001")),
            ("customfield_41", "Plan", Some("10001")),
            ("customfield_42", "Plan", Some("10002")),
            ("customfield_43", "Plan", None),
            ("customfield_44", "Former name", None),
        ]
        .into_iter()
        .map(|(id, name, project)| {
            let mut field = serde_json::json!({"id": id, "name": name, "custom": true});
            if let Some(project) = project {
                field["scope"] = serde_json::json!({"type": "PROJECT", "project": {"id": project}});
            }
            field
        })
        .collect();
        wiremock::Mock::given(wiremock::matchers::path("/rest/api/3/field"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(site))
            .mount(&server)
            .await;
        server
    }

    /// The plan of a create from a document of the site `instance` (none when
    /// empty) with a body section, `text`, under each `(name, id)` tag.
    async fn plan_sections(
        instance: &str,
        sections: &[(&str, &str)],
        set_fields: &[(&str, &str)],
    ) -> Result<CreateFields> {
        let server = namesake_site().await;
        let instance = if instance == "this" {
            server.uri()
        } else {
            instance.to_string()
        };
        let mut document =
            format!("---\ntype: jira\ninstance: '{instance}'\nproject: PROJ\nsummary: S\n---\n");
        for (name, id) in sections {
            document.push_str(&format!(
                "\n---\n<!-- field: {name} ({id}) -->\n\nFrom {id}\n"
            ));
        }
        let set_fields = set_fields
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).into()))
            .collect();
        let create = resolve_jira_create(&document, None, None, None, set_fields)?;
        plan_create_fields(&client(&server), &create).await
    }

    /// The text each field of `plan` is sent, as `(field ID, text)`.
    fn sent_texts(plan: &CreateFields) -> Vec<(&str, &str)> {
        plan.fields
            .iter()
            .map(|(id, value)| {
                let text = value["content"][0]["content"][0]["text"].as_str().unwrap();
                (id.as_str(), text)
            })
            .collect()
    }

    fn not_set(names: &str) -> String {
        format!("not set, as the create screen of PROJ Task does not have them: {names}")
    }

    #[tokio::test]
    async fn plan_does_not_put_a_section_of_a_field_off_the_screen_into_its_namesake() {
        // Issue #626: two fields of the whole site, or of one project.
        for (instance, name, id) in [
            ("", "Notes", "customfield_31"),
            ("this", "Notes", "customfield_31"),
            ("", "Plan", "customfield_41"),
        ] {
            let plan = plan_sections(instance, &[(name, id)], &[]).await.unwrap();
            assert!(plan.fields.is_empty(), "{id}: {:?}", plan.fields);
            assert_eq!(plan.warnings, [not_set(&format!("`{name} ({id})`"))]);
        }
        // Beside the namesake's own section, which it used to clash with.
        let plan = plan_sections(
            "",
            &[("Notes", "customfield_30"), ("Notes", "customfield_31")],
            &[],
        )
        .await
        .unwrap();
        assert_eq!(
            sent_texts(&plan),
            [("customfield_30", "From customfield_30")]
        );
        assert_eq!(plan.warnings, [not_set("`Notes (customfield_31)`")]);
        // An explicit value of the namesake is its own.
        let plan = plan_sections("", &[("Notes", "customfield_31")], &[("Notes", "Mine")])
            .await
            .unwrap();
        assert_eq!(sent_texts(&plan), [("customfield_30", "Mine")]);
        assert_eq!(plan.warnings, [not_set("`Notes (customfield_31)`")]);
    }

    #[tokio::test]
    async fn plan_matches_a_section_by_name_when_its_tag_names_no_namesake() {
        for (instance, name, id, sent) in [
            // A field of a team-managed project, into one of the site's or of
            // another project, and the other way about.
            ("", "Notes", "customfield_32", "customfield_30"),
            ("", "Plan", "customfield_42", "customfield_40"),
            ("", "Plan", "customfield_43", "customfield_40"),
            // No field of the site.
            ("", "Notes", "customfield_99", "customfield_30"),
            // The ID is another site's.
            (
                "https://other.atlassian.net",
                "Notes",
                "customfield_31",
                "customfield_30",
            ),
        ] {
            let plan = plan_sections(instance, &[(name, id)], &[]).await.unwrap();
            assert_eq!(sent_texts(&plan), [(sent, format!("From {id}").as_str())]);
            assert!(plan.warnings.is_empty(), "{id}: {:?}", plan.warnings);
        }
        // No field of the screen has the name: the field the tag names is off
        // it, and an unknown one is refused.
        let plan = plan_sections("", &[("Former name", "customfield_44")], &[])
            .await
            .unwrap();
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert_eq!(plan.warnings, [not_set("`Former name`")]);
        let err = plan_sections("", &[("Nothing", "customfield_99")], &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Unknown custom field"), "{err}");
    }

    #[tokio::test]
    async fn plan_does_not_trust_a_tagged_id_of_another_site() {
        // Issue #729: `customfield_30` is another field here than the one the
        // other site's document tagged.
        let other = "https://other.atlassian.net";
        let plan = plan_sections(other, &[("Plan", "customfield_30")], &[])
            .await
            .unwrap();
        assert_eq!(
            sent_texts(&plan),
            [("customfield_40", "From customfield_30")]
        );
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        // A name the screen lacks is that of a field off it, and one no field
        // of the site has is refused, though the screen has the ID.
        let plan = plan_sections(other, &[("Former name", "customfield_30")], &[])
            .await
            .unwrap();
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert_eq!(plan.warnings, [not_set("`Former name`")]);
        let err = plan_sections(other, &[("Nothing", "customfield_30")], &[])
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Unknown custom field 'Nothing'"),
            "{err}"
        );
        // The screen's field of that ID and name is taken, and so is a
        // namesake of an ID that is not the screen's: both name `Notes`.
        for id in ["customfield_30", "customfield_31"] {
            let plan = plan_sections(other, &[("Notes", id)], &[]).await.unwrap();
            assert_eq!(
                sent_texts(&plan),
                [("customfield_30", format!("From {id}").as_str())]
            );
        }
        // A tag with no name but the ID leaves nothing to find the field by.
        let tag = [("customfield_30", "customfield_30")];
        let plan = plan_sections(other, &tag, &[]).await.unwrap();
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert_eq!(plan.warnings, [other_site_ids("`customfield_30`")]);
        // An empty one asks for nothing.
        let empty = format!(
            "---\ntype: jira\ninstance: '{other}'\nproject: PROJ\nsummary: S\n---\n\n---\n\
             <!-- field: customfield_30 (customfield_30) -->\n"
        );
        let server = namesake_site().await;
        let create = resolve_jira_create(&empty, None, None, None, Vec::new()).unwrap();
        assert_eq!(create.custom_sections.len(), 1);
        let plan = plan_create_fields(&client(&server), &create).await.unwrap();
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        // An explicit value of that ID is meant for this site.
        let plan = plan_sections(other, &tag, &[("customfield_30", "Mine")])
            .await
            .unwrap();
        assert_eq!(sent_texts(&plan), [("customfield_30", "Mine")]);
        assert_eq!(plan.warnings, [overridden_warning("customfield_30")]);
        // On this site it is the field.
        let plan = plan_sections("this", &tag, &[]).await.unwrap();
        assert_eq!(
            sent_texts(&plan),
            [("customfield_30", "From customfield_30")]
        );
    }

    fn other_site_ids(ids: &str) -> String {
        format!(
            "not set, as the document's `instance` is another site, where these IDs may name \
             other fields: {ids}"
        )
    }

    #[tokio::test]
    async fn plan_does_not_set_an_entry_given_only_by_another_sites_id() {
        // Issue #729: as a read keys fields that share a name.
        let document = |instance: &str| {
            format!(
                "---\ntype: jira\ninstance: '{instance}'\nproject: PROJ\nsummary: S\ncustom_fields:\n  \
                 customfield_30: Theirs\n  customfield_31: ''\n---\n"
            )
        };
        let other = document("https://other.atlassian.net");
        for (set, sent, warning) in [
            (None, None, Some(other_site_ids("`customfield_30`"))),
            // An explicit value of the ID is meant for this site.
            (
                Some("customfield_30"),
                Some("Mine"),
                Some(overridden_warning("customfield_30")),
            ),
        ] {
            let server = namesake_site().await;
            let set_fields = set.map(|id| (id.to_string(), "Mine".into()));
            let create =
                resolve_jira_create(&other, None, None, None, set_fields.into_iter().collect())
                    .unwrap();
            let plan = plan_create_fields(&client(&server), &create).await.unwrap();
            let expected: Vec<_> = sent.iter().map(|text| ("customfield_30", *text)).collect();
            assert_eq!(sent_texts(&plan), expected);
            assert_eq!(plan.warnings, warning.into_iter().collect::<Vec<_>>());
        }
        // A document of this site, or of none, gives its own fields.
        for instance in ["", "this"] {
            let server = namesake_site().await;
            let instance = if instance == "this" {
                server.uri()
            } else {
                String::new()
            };
            let create =
                resolve_jira_create(&document(&instance), None, None, None, Vec::new()).unwrap();
            let plan = plan_create_fields(&client(&server), &create).await.unwrap();
            assert_eq!(sent_texts(&plan), [("customfield_30", "Theirs")]);
            assert_eq!(plan.warnings, [not_set("`customfield_31`")]);
        }
    }

    /// Invented account IDs of the users in the create tests (issue #374).
    const CAROL_ID: &str = "123456:00000000-0000-0000-0000-00000000000d";
    const DAN_ID: &str = "123456:00000000-0000-0000-0000-00000000000e";

    #[tokio::test]
    async fn plan_sets_user_fields_by_account_id() {
        // Issue #374: as a read of another issue writes them.
        let (plan, _server) = plan(
            &format!(
                "custom_fields:\n  Reviewer:\n    name: Carol Example\n    account_id: \
                 {CAROL_ID}\n  Approvers:\n  - name: Dan Example\n    account_id: {DAN_ID}\n"
            ),
            &[],
        )
        .await
        .unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({
                "customfield_20": {"accountId": CAROL_ID},
                "customfield_21": [{"accountId": DAN_ID}]
            })
        );
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    }

    #[tokio::test]
    async fn plan_skips_a_user_named_without_an_account_id_with_a_warning() {
        let (plan, _server) = plan(
            "custom_fields:\n  Reviewer: Carol Example\n  Approvers:\n  - name: Dan Example\n",
            &[],
        )
        .await
        .unwrap();
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert_eq!(
            plan.warnings,
            ["Approvers", "Reviewer"].map(user_without_account_id_warning)
        );
    }

    #[tokio::test]
    async fn a_set_field_user_must_be_an_account_id() {
        let (planned, _server) = plan(
            "custom_fields:\n  Reviewer: Carol Example\n",
            &[
                ("Reviewer", CAROL_ID),
                ("Approvers", &format!("{CAROL_ID},{DAN_ID}")),
            ],
        )
        .await
        .unwrap();
        assert_eq!(
            serde_json::to_value(&planned.fields).unwrap(),
            serde_json::json!({
                "customfield_20": {"accountId": CAROL_ID},
                "customfield_21": [{"accountId": CAROL_ID}, {"accountId": DAN_ID}]
            })
        );
        // Only the replaced entry is reported, not the name it held.
        assert_eq!(planned.warnings, replaced(&["Reviewer"]));

        // An explicit value must apply, so a name is an error, not a warning.
        let err = plan("", &[("Reviewer", "Carol Example")])
            .await
            .unwrap_err();
        assert!(
            err.downcast_ref::<UserWithoutAccountId>().is_some(),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn a_malformed_user_value_in_a_create_document_is_an_error() {
        let err = plan("custom_fields:\n  Reviewer: [a, b]\n", &[])
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("expected an account ID, or a mapping with `account_id`"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn plan_sets_the_reporter_when_the_create_screen_has_it() {
        let (plan, _server) = plan(
            &format!("reporter: Bob\nreporter_account_id: {BOB_ID}\n"),
            &[],
        )
        .await
        .unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({"reporter": {"accountId": BOB_ID}})
        );
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    }

    #[tokio::test]
    async fn plan_skips_the_reporter_when_the_create_screen_lacks_it() {
        // Jira leaves the Reporter field off the create screen of a caller
        // without the Modify Reporter permission.
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "summary": {"name": "Summary", "schema": {"type": "string"}},
            }),
        )
        .await;
        let create = resolve(&format!("reporter_account_id: {BOB_ID}\n")).unwrap();
        let plan = plan_create_fields(&client(&server), &create).await.unwrap();
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert_eq!(
            plan.warnings,
            ["`reporter_account_id` is not set, as the create screen of PROJ Task does not have \
              the Reporter field (setting the reporter needs the Modify Reporter permission); \
              Jira gives the new issue its default reporter"]
        );
    }

    #[tokio::test]
    async fn plan_skips_the_reporter_when_the_create_screen_cannot_be_read() {
        // A create that needs nothing else from the screen still goes ahead.
        let server = wiremock::MockServer::start().await;
        let create = resolve(&format!("reporter_account_id: {BOB_ID}\n")).unwrap();
        let plan = plan_create_fields(&client(&server), &create).await.unwrap();
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
        assert!(
            plan.warnings[0].starts_with(
                "`reporter_account_id` is not set, as the create screen of PROJ Task could not \
                 be read ("
            ),
            "{:?}",
            plan.warnings
        );
        assert!(
            plan.warnings[0].ends_with("; Jira gives the new issue its default reporter"),
            "{:?}",
            plan.warnings
        );

        // When another value needs the screen, failing to read it still fails.
        let create = resolve(&format!(
            "reporter_account_id: {BOB_ID}\ncustom_fields:\n  Due date: 2026-01-01\n"
        ))
        .unwrap();
        plan_create_fields(&client(&server), &create)
            .await
            .unwrap_err();
    }

    #[tokio::test]
    async fn plan_rejects_a_name_no_field_has() {
        let error = plan("custom_fields:\n  Due dat: 2026-01-01\n", &[])
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Unknown custom field 'Due dat'. Fields on the create screen:"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn plan_skips_a_section_for_a_field_the_screen_lacks() {
        let create = resolve_jira_create(
            "---\nproject: PROJ\nsummary: S\n---\n\nB\n\n---\n<!-- field: Elsewhere \
             (customfield_9) -->\n\ntext\n",
            None,
            None,
            None,
            vec![],
        )
        .unwrap();
        assert_eq!(create.custom_sections.len(), 1);
        let server = create_site().await;

        let plan = plan_create_fields(&client(&server), &create).await.unwrap();

        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert!(
            plan.warnings[0].contains("`Elsewhere`"),
            "{:?}",
            plan.warnings
        );
    }

    #[tokio::test]
    async fn plan_rejects_a_section_for_a_field_no_one_has() {
        let create = resolve_jira_create(
            "---\nproject: PROJ\nsummary: S\n---\n\nB\n\n---\n<!-- field: Nowhere \
             (customfield_404) -->\n\ntext\n",
            None,
            None,
            None,
            vec![],
        )
        .unwrap();
        let server = create_site().await;

        let error = plan_create_fields(&client(&server), &create)
            .await
            .unwrap_err();

        assert!(
            error
                .to_string()
                .starts_with("Unknown custom field 'Nowhere'. Fields on the create screen:"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn an_explicit_value_must_apply() {
        // Unlike a document's, these are not skipped.
        for name in ["Reporter", "Created", "Nothing"] {
            let error = plan("", &[(name, "x")]).await.unwrap_err();
            assert!(format!("{error:#}").contains(name), "{error:#}");
        }
    }

    #[tokio::test]
    async fn an_explicit_value_overrides_the_document() {
        let (plan, _server) = plan(
            "labels: [a]\npriority: Major\ncustom_fields:\n  Due date: 2026-01-01\n",
            &[("Labels", "b"), ("duedate", "2027-02-02")],
        )
        .await
        .unwrap();

        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({
                "priority": {"name": "Major"},
                "labels": ["b"],
                "duedate": "2027-02-02"
            })
        );
        assert_eq!(plan.warnings.len(), 2, "{:?}", plan.warnings);
        assert!(plan.warnings[0].contains("`labels`"), "{:?}", plan.warnings);
        assert!(
            plan.warnings[1].contains("`Due date`"),
            "{:?}",
            plan.warnings
        );
    }

    /// The warnings for the document values `names`, replaced by explicit
    /// ones.
    fn replaced(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| overridden_warning(name)).collect()
    }

    #[tokio::test]
    async fn a_set_field_replacing_a_custom_fields_entry_warns_however_each_names_it() {
        // Issue #507: an entry spelled as the `--set-field` is was dropped
        // without a word. `jira write` warns of it, by name or ID.
        for (entry, flag) in [
            ("Team notes", "Team notes"),
            ("customfield_1", "customfield_1"),
            ("Team notes", "customfield_1"),
            ("customfield_1", "Team notes"),
        ] {
            // The same value warns too, as on a write.
            for value in ["theirs", "mine"] {
                let (planned, _server) = plan(
                    &format!("custom_fields:\n  {entry}: theirs\n"),
                    &[(flag, value)],
                )
                .await
                .unwrap();
                assert_eq!(
                    serde_json::to_value(&planned.fields).unwrap(),
                    serde_json::json!({"customfield_1": value}),
                    "{entry} / {flag}"
                );
                assert_eq!(
                    planned.warnings,
                    [format!(
                        "the document's `{entry}` was not applied: an explicitly supplied value \
                         overrides it"
                    )],
                    "{entry} / {flag}"
                );
            }
        }
    }

    #[tokio::test]
    async fn every_entry_a_set_field_replaces_is_warned_of() {
        // Two entries for one field are no conflict once both are replaced,
        // and a standard field is one like any other.
        let (planned, _server) = plan(
            "custom_fields:\n  Team notes: a\n  customfield_1: b\n  Labels: a\n  \
             Due date: 2026-01-01\n",
            &[
                ("Team notes", "mine"),
                ("Labels", "c"),
                ("Due date", "2027-02-02"),
            ],
        )
        .await
        .unwrap();
        assert_eq!(
            serde_json::to_value(&planned.fields).unwrap(),
            serde_json::json!({
                "customfield_1": "mine",
                "labels": ["c"],
                "duedate": "2027-02-02"
            })
        );
        assert_eq!(
            planned.warnings,
            replaced(&["Due date", "Labels", "Team notes", "customfield_1"])
        );
    }

    #[tokio::test]
    async fn an_empty_value_a_set_field_replaces_is_not_warned_of() {
        // As a template that leaves a field for the flag to fill: an empty
        // value is the same as an absent one, however the field is named.
        for entry in [
            "Team notes:",
            "Team notes: ''",
            "customfield_1: []",
            "customfield_1: {}",
        ] {
            let mut create = resolve(&format!("custom_fields:\n  {entry}\n")).unwrap();
            create.set_fields = BTreeMap::from([("Team notes".to_string(), "mine".into())]);
            let server = create_site().await;
            let plan = plan_create_fields(&client(&server), &create).await.unwrap();
            assert_eq!(plan.fields["customfield_1"], "mine", "{entry}");
            assert!(plan.warnings.is_empty(), "{entry}: {:?}", plan.warnings);
            let unchecked = create.unchecked();
            assert!(unchecked.warnings.is_empty(), "{entry}");
        }
    }

    #[tokio::test]
    async fn a_priority_or_assignee_the_screen_lets_a_set_field_set_replaces_the_documents() {
        // Jira describes both with types a `--set-field` cannot set. A screen
        // that gave them settable ones would be followed.
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "priority": {"name": "Priority", "schema": {"type": "string"}},
                "assignee": {"name": "Assignee", "schema": {"type": "user",
                    "custom": "com.atlassian.jira.plugin.system.customfieldtypes:userpicker"}},
            }),
        )
        .await;
        let mut create = resolve("priority: Major\nassignee: Alice\n").unwrap();
        create.set_fields = [("priority", "Minor"), ("assignee", CAROL_ID)]
            .into_iter()
            .map(|(name, value)| (name.to_string(), value.into()))
            .collect();
        let plan = plan_create_fields(&client(&server), &create).await.unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({
                "priority": "Minor",
                "assignee": {"accountId": CAROL_ID}
            })
        );
        assert_eq!(plan.warnings, replaced(&["priority", "assignee"]));
        // Only the create screen was read: neither document value is looked up.
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_set_field_replacing_a_body_section_warns() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "customfield_30": {"name": "Criteria", "schema": {"type": "string",
                    "custom": "com.atlassian.jira.plugin.system.customfieldtypes:textarea"}},
            }),
        )
        .await;
        let doc = "---\nproject: PROJ\nsummary: S\n---\n\nB\n\n---\n\
                   <!-- field: Criteria (customfield_30) -->\n\nTheirs\n";
        for flag in ["Criteria", "customfield_30"] {
            let create = resolve_jira_create(
                doc,
                None,
                None,
                None,
                vec![(flag.to_string(), "Mine".into())],
            )
            .unwrap();
            let plan = plan_create_fields(&client(&server), &create).await.unwrap();
            assert_eq!(
                plan.fields["customfield_30"]["content"][0]["content"][0]["text"], "Mine",
                "{flag}"
            );
            assert_eq!(plan.warnings, replaced(&["Criteria"]), "{flag}");

            // An empty section holds nothing to lose.
            let empty = doc.replace("\n\nTheirs\n", "\n");
            let create = resolve_jira_create(
                &empty,
                None,
                None,
                None,
                vec![(flag.to_string(), "Mine".into())],
            )
            .unwrap();
            assert_eq!(create.custom_sections.len(), 1);
            let plan = plan_create_fields(&client(&server), &create).await.unwrap();
            assert!(plan.warnings.is_empty(), "{flag}: {:?}", plan.warnings);
            let unchecked = create.unchecked();
            assert!(unchecked.warnings.is_empty(), "{flag}");
            assert!(unchecked.sections.is_empty(), "{flag}");
        }
    }

    /// A create replacing a body section that could not be sent: invalid
    /// nesting, or a tag for a field that does not take rich text (issue #600).
    #[tokio::test]
    async fn a_replaced_body_section_is_not_converted() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "customfield_30": {"name": "Criteria", "schema": {"type": "string",
                    "custom": "com.atlassian.jira.plugin.system.customfieldtypes:textarea"}},
                "customfield_31": {"name": "Points", "schema": {"type": "number"}},
            }),
        )
        .await;
        let invalid = ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::";
        for (name, id, body, value, error) in [
            (
                "Criteria",
                "customfield_30",
                invalid,
                "Mine",
                "failed ADF nesting validation",
            ),
            (
                "Points",
                "customfield_31",
                "Theirs",
                "5",
                "is not a rich-text field",
            ),
        ] {
            let doc = format!(
                "---\nproject: PROJ\nsummary: S\n---\n\nB\n\n---\n\
                 <!-- field: {name} ({id}) -->\n\n{body}\n"
            );
            let kept = resolve_jira_create(&doc, None, None, None, Vec::new()).unwrap();
            let err = plan_create_fields(&client(&server), &kept)
                .await
                .unwrap_err();
            assert!(format!("{err:#}").contains(error), "{err:#}");

            for flag in [name, id] {
                let create = resolve_jira_create(
                    &doc,
                    None,
                    None,
                    None,
                    vec![(flag.to_string(), value.into())],
                )
                .unwrap();
                let plan = plan_create_fields(&client(&server), &create).await.unwrap();
                assert!(plan.fields.contains_key(id), "{flag}");
                assert_eq!(plan.warnings, replaced(&[name]), "{flag}");
            }
        }
    }

    #[tokio::test]
    async fn a_body_section_nothing_replaces_is_sent() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "customfield_30": {"name": "Criteria", "schema": {"type": "string",
                    "custom": "com.atlassian.jira.plugin.system.customfieldtypes:textarea"}},
            }),
        )
        .await;
        let doc = "---\nproject: PROJ\nsummary: S\n---\n\nB\n\n---\n\
                   <!-- field: Criteria (customfield_30) -->\n\nTheirs\n";
        let create = resolve_jira_create(doc, None, None, None, Vec::new()).unwrap();
        let plan = plan_create_fields(&client(&server), &create).await.unwrap();
        assert_eq!(
            plan.fields["customfield_30"]["content"][0]["content"][0]["text"],
            "Theirs"
        );
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    }

    #[tokio::test]
    async fn an_explicit_summary_replaces_a_summary_body_section_with_a_warning() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "summary": {"name": "Summary", "schema": {"type": "string", "system": "summary"}},
            }),
        )
        .await;
        let doc = "---\nproject: PROJ\nsummary: S\n---\n\nB\n\n---\n\
                   <!-- field: Summary (summary) -->\n\nTheirs\n";
        let create = resolve_jira_create(doc, None, Some("Mine"), None, Vec::new()).unwrap();
        let plan = plan_create_fields(&client(&server), &create).await.unwrap();
        assert!(plan.fields.is_empty(), "{:?}", plan.fields);
        assert_eq!(plan.warnings, replaced(&["Summary"]));
    }

    #[tokio::test]
    async fn an_explicit_summary_replaces_a_summary_in_custom_fields_with_a_warning() {
        // The flag overrides the document, wherever it gives the summary.
        for frontmatter in ["", "summary: S\n"] {
            let doc = format!(
                "---\nproject: PROJ\n{frontmatter}custom_fields:\n  Summary: Theirs\n---\n\nB\n"
            );
            let create = resolve_jira_create(&doc, None, Some("Mine"), None, vec![]).unwrap();
            let server = create_site().await;
            let plan = plan_create_fields(&client(&server), &create).await.unwrap();
            assert!(plan.fields.is_empty(), "{:?}", plan.fields);
            assert_eq!(plan.warnings, replaced(&["Summary"]), "{frontmatter:?}");
            assert_eq!(create.summary_for(&plan.fields), Some("Mine"));

            // Without the site, the entry is known by its name or ID.
            let unchecked = create.unchecked();
            assert_eq!(unchecked.warnings, replaced(&["Summary"]));
            assert!(unchecked.values.is_empty(), "{:?}", unchecked.values);
        }
    }

    #[tokio::test]
    async fn a_create_that_does_not_warn_of_overrides_is_silent_about_them() {
        // As a clone, whose document is the original issue.
        let mut create =
            resolve("labels: [a]\ncustom_fields:\n  Team notes: theirs\n  Due date: 2026-01-01\n")
                .unwrap();
        create.warn_overrides = false;
        create.set_fields = [
            ("Labels", "b"),
            ("Team notes", "mine"),
            ("duedate", "2027-02-02"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.into()))
        .collect();
        let server = create_site().await;
        let plan = plan_create_fields(&client(&server), &create).await.unwrap();
        assert_eq!(plan.fields["customfield_1"], "mine");
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        let unchecked = create.unchecked();
        assert!(unchecked.warnings.is_empty(), "{:?}", unchecked.warnings);
        assert_eq!(unchecked.values["Team notes"], "mine");
    }

    #[test]
    fn labels_for_leaves_out_labels_a_field_replaces() {
        let create = resolve("labels: [a]\n").unwrap();
        assert_eq!(create.labels_for(&BTreeMap::new()), ["a"]);
        let fields = BTreeMap::from([("labels".to_string(), serde_json::json!(["b"]))]);
        assert!(create.labels_for(&fields).is_empty());
    }

    // ── a dry run that could not read the site (issue #507) ───────────

    /// A document giving every value a create takes besides its type.
    fn full_doc(set_fields: &[(&str, &str)]) -> ResolvedJiraCreate {
        let doc = format!(
            "---\nproject: PROJ\nsummary: S\nlabels: [a]\npriority: Major\n\
             parent: PROJ-1\nassignee: Alice\nreporter_account_id: {BOB_ID}\n\
             custom_fields:\n  Team notes: theirs\n  Points: 1\n---\n\nB\n\n---\n\
             <!-- field: Criteria (customfield_30) -->\n\nTheirs\n"
        );
        let set_fields = set_fields
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).into()))
            .collect();
        resolve_jira_create(&doc, None, None, None, set_fields).unwrap()
    }

    #[test]
    fn an_unchecked_create_shows_the_values_as_given_when_none_is_replaced() {
        // A name spelled another way may be the same field, which only the
        // site can say.
        let unchecked = full_doc(&[("customfield_1", "mine")]).unchecked();
        assert!(unchecked.warnings.is_empty(), "{:?}", unchecked.warnings);
        assert_eq!(unchecked.labels, ["a"]);
        assert_eq!(unchecked.sections.len(), 1);
        assert_eq!(
            serde_json::to_value(&unchecked.values).unwrap(),
            serde_json::json!({
                "Points": 1,
                "Team notes": "theirs",
                "assignee": "Alice",
                "customfield_1": "mine",
                "parent": "PROJ-1",
                "priority": "Major",
                "reporter_account_id": BOB_ID
            })
        );
    }

    #[test]
    fn an_unchecked_create_replaces_what_a_set_field_certainly_names() {
        for section in ["Criteria", "customfield_30"] {
            let unchecked = full_doc(&[
                ("Summary", "Mine"),
                ("Labels", "b"),
                ("Parent", "PROJ-2"),
                ("Team notes", "mine"),
                (section, "Mine"),
            ])
            .unchecked();
            assert_eq!(
                unchecked.warnings,
                replaced(&["summary", "labels", "parent", "Team notes", "Criteria"]),
                "{section}"
            );
            assert!(unchecked.labels.is_empty(), "{section}");
            assert!(unchecked.sections.is_empty(), "{section}");
            let values = serde_json::to_value(&unchecked.values).unwrap();
            let mut wanted = serde_json::json!({
                "Labels": "b",
                "Parent": "PROJ-2",
                "Points": 1,
                "Summary": "Mine",
                "Team notes": "mine",
                "assignee": "Alice",
                "priority": "Major",
                "reporter_account_id": BOB_ID
            });
            wanted[section] = "Mine".into();
            assert_eq!(values, wanted, "{section}");
        }
    }

    #[tokio::test]
    async fn an_unchecked_create_keeps_what_a_set_field_cannot_replace() {
        // The create refuses these fields, so no value of theirs is replaced.
        for (name, key) in [
            ("priority", "priority: Major"),
            ("reporter", "reporter_account_id: 0000000000000000000000a1"),
        ] {
            let error = plan(&format!("{key}\n"), &[(name, "x")]).await.unwrap_err();
            assert!(format!("{error:#}").contains("Unsupported"), "{error:#}");
            let mut create = resolve(&format!("{key}\n")).unwrap();
            create.set_fields = BTreeMap::from([(name.to_string(), "x".into())]);
            let unchecked = create.unchecked();
            assert!(unchecked.warnings.is_empty(), "{:?}", unchecked.warnings);
        }
    }

    #[tokio::test]
    async fn plan_rejects_two_values_for_one_field() {
        for (frontmatter, name) in [
            (
                "priority: Major\ncustom_fields:\n  Team notes: a\n  customfield_1: b\n",
                "customfield_1",
            ),
            ("labels: [a]\ncustom_fields:\n  Labels: b\n", "Labels"),
            ("custom_fields:\n  Summary: other\n", "Summary"),
        ] {
            let error = plan(frontmatter, &[]).await.unwrap_err().to_string();
            assert!(error.contains("both set field"), "{name}: {error}");
        }
        let error = plan("custom_fields:\n  Description: other\n", &[])
            .await
            .unwrap_err();
        assert!(error.to_string().contains("document body"), "{error}");
    }

    #[tokio::test]
    async fn plan_points_to_the_account_id_when_an_email_is_not_shown() {
        // The search finds a user by the address but shows no email for them.
        let error = plan("assignee: alice@example.com\n", &[])
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            format!(
                "assignee `alice@example.com` matches 0 active users who can be assigned \
                 issues in PROJ, so it cannot be applied; `jira user assignable --project PROJ` \
                 (`jira_user_assignable`) lists them. Give their account ID instead, in \
                 `assignee_account_id:` (`jira user search`, MCP `jira_user_search`, finds it), \
                 or create the issue without `assignee:` and assign it with `jira assign`: \
                 {MATCH_RULE}"
            )
        );
    }

    // ── the parent (issue #182) ───────────────────────────────────────

    #[tokio::test]
    async fn a_parent_on_the_create_screen_is_sent_as_its_key() {
        let create = resolve("parent: PROJ-48\n").unwrap();
        assert_eq!(create.parent.as_deref(), Some("PROJ-48"));
        assert!(create.needs_lookup());
        let server = create_site().await;
        let plan = plan_create_fields(&client(&server), &create).await.unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({"parent": {"key": "PROJ-48"}})
        );
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);

        // An empty value is no parent.
        assert!(resolve("parent: ''\n").unwrap().parent.is_none());
    }

    #[tokio::test]
    async fn a_parent_the_create_screen_lacks_is_skipped_with_a_warning() {
        let create = resolve("parent: PROJ-48\npriority: Major\n").unwrap();
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({"summary": {"name": "Summary", "schema": {"type": "string"}}}),
        )
        .await;
        crate::test_support::mount_project_priorities(&server, "PROJ", &["Major"]).await;
        let plan = plan_create_fields(&client(&server), &create).await.unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({"priority": {"name": "Major"}})
        );
        assert_eq!(
            plan.warnings,
            ["`parent` is not set, as the create screen of PROJ Task does not have it"]
        );
    }

    #[tokio::test]
    async fn an_explicit_parent_overrides_the_document_one() {
        let (plan, _server) = plan("parent: PROJ-48\n", &[("Parent", "PROJ-49")])
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({"parent": {"key": "PROJ-49"}})
        );
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
        assert!(plan.warnings[0].contains("`parent`"), "{:?}", plan.warnings);
    }

    #[tokio::test]
    async fn a_parent_and_a_parent_custom_field_are_rejected_together() {
        let error = plan("parent: PROJ-48\ncustom_fields:\n  Parent: PROJ-49\n", &[])
            .await
            .unwrap_err();
        assert!(error.to_string().contains("both set field"), "{error}");
    }

    // ── the description given twice (issue #200) ──────────────────────

    #[test]
    fn a_body_and_a_set_field_description_are_rejected_before_any_read() {
        for name in ["Description", "description"] {
            let error = resolve_jira_create(
                "---\nproject: PROJ\nsummary: S\n---\n\nThe body\n",
                None,
                None,
                None,
                vec![(name.to_string(), "From the flag".into())],
            )
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("which the document body already supplies"),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn a_field_that_resolves_to_the_description_is_rejected_with_a_body() {
        // The plan resolves names (a localized one included) against the
        // create screen, and checks again.
        let error = plan("", &[("description", "From the flag")])
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("which the document body already supplies"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn without_a_body_a_set_field_description_is_the_description() {
        let create = resolve_jira_create(
            "---\nproject: PROJ\nsummary: S\n---\n",
            None,
            None,
            None,
            vec![("Description".to_string(), "From the flag".into())],
        )
        .unwrap();
        assert!(!create.has_body());
        let server = create_site().await;
        let plan = plan_create_fields(&client(&server), &create).await.unwrap();
        assert!(plan.fields.contains_key("description"), "{:?}", plan.fields);
        // The empty body is not sent, so the field is not overwritten.
        assert!(create.description_adf(&plan.fields).is_none());
        // With no description field, the (empty) body is sent as before.
        assert!(create.description_adf(&BTreeMap::new()).is_some());
    }

    // ── the summary given as a field (issue #219) ─────────────────────

    /// Resolves a document with no `summary:` plus `set_fields`, and
    /// optionally an explicit summary.
    fn resolve_set_fields(
        summary: Option<&str>,
        set_fields: &[(&str, &str)],
    ) -> Result<ResolvedJiraCreate> {
        resolve_jira_create(
            "---\nproject: PROJ\n---\n\nB\n",
            None,
            summary,
            None,
            set_fields
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).into()))
                .collect(),
        )
    }

    #[test]
    fn an_explicit_summary_and_a_set_field_summary_are_rejected_before_any_read() {
        for name in ["Summary", "summary", "SUMMARY"] {
            let error = resolve_set_fields(Some("Base"), &[(name, "Fix it")]).unwrap_err();
            assert_eq!(error.to_string(), SUMMARY_TWICE, "{name}");
        }
    }

    #[tokio::test]
    async fn a_field_that_resolves_to_the_summary_is_rejected_with_an_explicit_summary() {
        // A localized name is known to be the summary once the create screen
        // is read.
        let create = resolve_set_fields(Some("Base"), &[("Zusammenfassung", "Fix it")]).unwrap();
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "summary": {"name": "Zusammenfassung", "schema": {"type": "string", "system": "summary"}}
            }),
        )
        .await;
        let error = plan_create_fields(&client(&server), &create)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), SUMMARY_TWICE);
    }

    #[tokio::test]
    async fn a_set_field_summary_alone_is_the_summary() {
        let create = resolve_set_fields(None, &[("Summary", "Fix it")]).unwrap();
        assert_eq!(create.summary, None);
        assert!(!create.summary_explicit);
        let server = create_site().await;
        let plan = plan_create_fields(&client(&server), &create).await.unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({"summary": "Fix it"})
        );
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        // The field is sent, and no summary beside it.
        assert_eq!(create.summary_for(&plan.fields), None);
    }

    #[tokio::test]
    async fn a_set_field_summary_overrides_the_documents_with_a_warning() {
        let (plan, _server) = plan("", &[("Summary", "Fix it")]).await.unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({"summary": "Fix it"})
        );
        assert_eq!(
            plan.warnings,
            [
                "the document's `summary` was not applied: an explicitly supplied value overrides \
                 it"
            ]
        );
        let create = resolve("").unwrap();
        assert!(!create.summary_explicit);
        assert_eq!(create.summary_for(&plan.fields), None);
        assert_eq!(create.summary_for(&BTreeMap::new()), Some("S"));
    }

    #[tokio::test]
    async fn without_a_summary_a_set_field_must_be_the_summary() {
        let create = resolve_set_fields(None, &[("Labels", "a")]).unwrap();
        let server = create_site().await;
        let error = plan_create_fields(&client(&server), &create)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), SUMMARY_NOT_A_FIELD);
    }

    #[tokio::test]
    async fn an_empty_summary_field_is_rejected() {
        // It would clear the summary, the document's included.
        for frontmatter in ["", "summary: S\n"] {
            let doc = format!("---\nproject: PROJ\n{frontmatter}---\n\nB\n");
            let create =
                resolve_jira_create(&doc, None, None, None, vec![("Summary".into(), "".into())])
                    .unwrap();
            let server = create_site().await;
            let error = plan_create_fields(&client(&server), &create)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("is empty"), "{error}");
        }
    }

    #[test]
    fn summary_field_reads_the_resolved_fields() {
        let fields = |value: serde_json::Value| BTreeMap::from([("summary".to_string(), value)]);
        assert!(!summary_field(&BTreeMap::new()).unwrap());
        assert!(summary_field(&fields("Fix it".into())).unwrap());
        assert!(summary_field(&fields(serde_json::json!(5))).unwrap());
        for empty in [serde_json::Value::Null, " ".into()] {
            assert!(summary_field(&fields(empty)).is_err());
        }
    }

    #[tokio::test]
    async fn plan_without_site_values_reads_nothing() {
        let create = resolve("labels: [a]\n").unwrap();
        assert!(!create.needs_lookup());
        let server = wiremock::MockServer::start().await;
        plan_create_fields(&client(&server), &create).await.unwrap();
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    const BLOG_DOC: &str =
        "---\ntype: confluence\ncontent_type: blogpost\ninstance: https://org.atlassian.net\npage_id: '7'\ntitle: Post\nspace_key: ENG\n---\n\nBody\n";

    #[test]
    fn a_blog_post_is_created_from_its_document() {
        let r =
            resolve_confluence_create(ConfluenceContentType::BlogPost, BLOG_DOC, None, None, None)
                .unwrap();
        assert_eq!(r.space_key, "ENG");
        assert_eq!(r.title, "Post");
        assert_eq!(r.parent_id, None);
    }

    #[test]
    fn a_page_is_not_created_from_a_blog_posts_document() {
        let err =
            resolve_confluence_create(ConfluenceContentType::Page, BLOG_DOC, None, None, None)
                .unwrap_err();
        assert!(err.to_string().contains("confluence blog create"), "{err}");
    }

    /// [`CONF_DOC`] without its `page_id`: a document naming no content.
    fn fresh_doc() -> String {
        CONF_DOC.replace("page_id: '7'\n", "")
    }

    #[test]
    fn a_blog_post_is_not_created_from_a_pages_document() {
        let err =
            resolve_confluence_create(ConfluenceContentType::BlogPost, CONF_DOC, None, None, None)
                .unwrap_err();
        assert!(
            err.to_string().contains("The document is a page's"),
            "{err}"
        );
    }

    #[test]
    fn a_blog_post_takes_a_document_naming_no_content() {
        let r = resolve_confluence_create(
            ConfluenceContentType::BlogPost,
            &fresh_doc(),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(r.title, "Page");
        let blank = fresh_doc().replace("space_key: ENG\n", "space_key: ENG\nparent_id: ''\n");
        assert!(resolve_confluence_create(
            ConfluenceContentType::BlogPost,
            &blank,
            None,
            None,
            None
        )
        .unwrap()
        .parent_id
        .is_none());
    }

    #[test]
    fn a_blog_post_has_no_parent() {
        let with_parent =
            fresh_doc().replace("space_key: ENG\n", "space_key: ENG\nparent_id: '5'\n");
        let err = resolve_confluence_create(
            ConfluenceContentType::BlogPost,
            &with_parent,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("no parent page"), "{err}");
        let err = resolve_confluence_create(
            ConfluenceContentType::BlogPost,
            &fresh_doc(),
            None,
            None,
            Some("5"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("no parent page"), "{err}");
    }

    // ── priority and labels (rust-works/jiraiya#135) ──────────────────

    #[tokio::test]
    async fn a_priority_is_checked_against_the_project_and_sent_as_spelled_there() {
        let create = resolve("priority: major\n").unwrap();
        assert!(create.needs_lookup());
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_project_priorities(&server, "PROJ", &["Blocker", "Major"]).await;
        let plan = plan_create_fields(&client(&server), &create).await.unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({"priority": {"name": "Major"}})
        );
        // Only the priorities are read: the create screen is not needed.
        let requests = server.received_requests().await.unwrap();
        assert!(
            requests
                .iter()
                .all(|r| !r.url.path().contains("createmeta")),
            "{requests:?}"
        );

        let create = resolve("priority: High\n").unwrap();
        let error = plan_create_fields(&client(&server), &create)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "`priority: High` is not a priority of project PROJ; use one of: Blocker, Major"
        );
    }

    #[test]
    fn labels_with_spaces_are_rejected_before_any_read() {
        for labels in ["[a, two words]", "['']"] {
            let error = resolve(&format!("labels: {labels}\n")).unwrap_err();
            assert!(
                format!("{error:#}").contains("Invalid frontmatter `labels`"),
                "{error:#}"
            );
        }
    }

    #[test]
    fn a_blank_summary_is_none_to_the_create_check() {
        let document = "---\ntype: jira\nproject: PROJ\nsummary: S\n---\n";
        let fields = std::collections::BTreeMap::new();
        for (summary, sent) in [(None, true), (Some("  "), false)] {
            let create = resolve_jira_create(document, None, summary, None, Vec::new()).unwrap();
            assert_eq!(create.new_issue(&fields, None).summary, sent, "{summary:?}");
        }
    }

    #[tokio::test]
    async fn a_create_refuses_a_component_or_version_the_project_lacks() {
        // Issue #576: Jira refuses another project's ID, which only the POST
        // found out.
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            crate::test_support::named_lists_screen(),
        )
        .await;
        crate::test_support::mount_project_values(&server).await;
        let client = client(&server);
        let refused = "project PROJ has no version with the ID 99";

        // As a document read in another project gives an archived version.
        let create =
            resolve("custom_fields:\n  Fix versions:\n  - name: '0.1'\n    id: '99'\n").unwrap();
        let err = plan_create_fields(&client, &create).await.unwrap_err();
        assert!(err.to_string().contains(refused), "{err:#}");

        let mut create = resolve("").unwrap();
        create.set_fields = BTreeMap::from([("Components".to_string(), "99".into())]);
        let err = plan_create_fields(&client, &create).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("project PROJ has no component with the ID 99"),
            "{err:#}"
        );

        let scalars = BTreeMap::from([("Affects versions".to_string(), "99".into())]);
        let err = resolve_create_custom_fields(&client, "PROJ", "Task", &scalars, &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains(refused), "{err:#}");

        // The project's archived version, which its screen leaves out: Jira
        // refuses it on a new issue.
        let create =
            resolve("custom_fields:\n  Fix versions:\n  - name: '0.9'\n    id: '10'\n").unwrap();
        let err = plan_create_fields(&client, &create).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("the version \"0.9\" (ID 10) is archived"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn a_create_says_that_a_version_it_names_is_archived() {
        // rust-works/jiraiya#760: the create screen leaves it out, so it was
        // refused only as none of the field's options.
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            crate::test_support::named_lists_screen(),
        )
        .await;
        crate::test_support::mount_project_values(&server).await;
        let client = client(&server);
        let said = "Field 'Fix versions' (fixVersions): the version \"0.9\" (ID 10) is archived";

        let scalars = BTreeMap::from([("Fix versions".to_string(), "0.9".into())]);
        let by_flag = resolve_create_custom_fields(&client, "PROJ", "Task", &scalars, &[])
            .await
            .unwrap_err();

        let mut create = resolve("").unwrap();
        create.set_fields = scalars;
        let explicit = plan_create_fields(&client, &create).await.unwrap_err();

        // As a clone into another project gives the names alone.
        let create = resolve("custom_fields:\n  Fix versions:\n  - '0.9'\n").unwrap();
        let document = plan_create_fields(&client, &create).await.unwrap_err();

        for err in [by_flag, explicit, document] {
            let err = format!("{err:#}");
            assert!(err.starts_with(said), "{err}");
            assert!(err.contains("is not one of its options"), "{err}");
        }
    }

    #[tokio::test]
    async fn create_plans_timetracking_cascading_and_sprint_and_skips_closed_or_spent_only() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "timetracking": {
                    "name": "Time tracking",
                    "schema": {"type": "timetracking", "system": "timetracking"}
                },
                "customfield_10055": {
                    "name": "Region",
                    "schema": {
                        "type": "option-with-child",
                        "custom": "com.atlassian.jira.plugin.system.customfieldtypes:cascadingselect"
                    },
                    "allowedValues": [{
                        "id": "10100",
                        "value": "Europe",
                        "children": [{"id": "10101", "value": "France"}]
                    }]
                },
                "customfield_10020": {
                    "name": "Sprint",
                    "schema": {
                        "type": "array",
                        "items": "json",
                        "custom": "com.pyxis.greenhopper.jira:gh-sprint"
                    }
                }
            }),
        )
        .await;
        let client = client(&server);

        // Full set from a read document.
        let create = resolve(
            "custom_fields:\n  Time tracking:\n    originalEstimate: 2h\n    remainingEstimate: 1h\n    timeSpent: 1h\n  Region:\n    value: Europe\n    child: France\n  Sprint:\n  - id: 12\n    name: Sprint 1\n    state: closed\n  - id: 15\n    name: Sprint 2\n    state: active\n",
        )
        .unwrap();
        let planned = plan_create_fields(&client, &create).await.unwrap();
        assert_eq!(
            planned.fields,
            BTreeMap::from([
                (
                    "timetracking".to_string(),
                    serde_json::json!({"originalEstimate": "2h", "remainingEstimate": "1h"}),
                ),
                (
                    "customfield_10055".to_string(),
                    serde_json::json!({"value": "Europe", "child": {"value": "France"}}),
                ),
                ("customfield_10020".to_string(), serde_json::json!(15)),
            ])
        );
        assert!(planned.warnings.is_empty(), "{:?}", planned.warnings);

        // Read-only `timeSpent` without estimates is skipped quietly; closed-only
        // sprints are skipped with a warning.
        let skipped = resolve(
            "custom_fields:\n  Time tracking:\n    timeSpent: 1h\n    timeSpentSeconds: 3600\n  Sprint:\n  - id: 12\n    name: Sprint 1\n    state: closed\n",
        )
        .unwrap();
        let planned = plan_create_fields(&client, &skipped).await.unwrap();
        assert!(planned.fields.is_empty(), "{:?}", planned.fields);
        assert_eq!(
            planned.warnings,
            ["`Sprint` only lists closed sprints, which a new issue cannot be put into; skipped"]
        );
    }

    // ── Team field (rust-works/jiraiya#516) ──────────────────

    use crate::atlassian::jira_team::test_support::{team_meta, team_read, TEAM_ID};
    use crate::atlassian::jql_reference::test_support::mount_suggestions;

    /// A create screen with a Team field.
    async fn team_site() -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen(
            &server,
            "PROJ",
            "Task",
            serde_json::json!({
                "summary": {"name": "Summary", "schema": {"type": "string"}},
                "customfield_10500": team_meta(),
            }),
        )
        .await;
        server
    }

    fn platform() -> serde_json::Value {
        serde_json::json!([{"value": TEAM_ID, "displayName": "<b>Platform</b>"}])
    }

    #[tokio::test]
    async fn a_create_looks_an_explicit_team_name_up() {
        let server = team_site().await;
        mount_suggestions(&server, platform()).await;
        let mut create = resolve("").unwrap();
        create.set_fields = BTreeMap::from([("Team".to_string(), "Platform".into())]);
        let plan = plan_create_fields(&client(&server), &create).await.unwrap();
        assert_eq!(plan.fields["customfield_10500"], TEAM_ID);
    }

    #[tokio::test]
    async fn a_create_sends_the_team_of_a_read_document_by_its_id() {
        // As a clone gives it: nothing is looked up.
        let server = team_site().await;
        let read = serde_json::to_string(&team_read(TEAM_ID, "Platform")).unwrap();
        let create = resolve(&format!("custom_fields:\n  Team: {read}\n")).unwrap();
        let plan = plan_create_fields(&client(&server), &create).await.unwrap();
        assert_eq!(plan.fields["customfield_10500"], TEAM_ID);
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    }

    #[tokio::test]
    async fn a_create_looks_a_documents_team_name_up() {
        let server = team_site().await;
        mount_suggestions(&server, platform()).await;
        let create = resolve("custom_fields:\n  Team: Platform\n").unwrap();
        let plan = plan_create_fields(&client(&server), &create).await.unwrap();
        assert_eq!(plan.fields["customfield_10500"], TEAM_ID);
    }

    #[tokio::test]
    async fn create_custom_fields_look_a_team_name_up() {
        let server = team_site().await;
        mount_suggestions(&server, platform()).await;
        let scalars = BTreeMap::from([("Team".to_string(), "Platform".into())]);
        let fields = resolve_create_custom_fields(&client(&server), "PROJ", "Task", &scalars, &[])
            .await
            .unwrap();
        assert_eq!(fields.fields["customfield_10500"], TEAM_ID);
    }

    #[tokio::test]
    async fn a_create_skips_a_team_id_of_another_sites_document() {
        let server = team_site().await;
        let read = serde_json::to_string(&team_read(TEAM_ID, "Platform")).unwrap();
        let create = resolve(&format!(
            "instance: https://other.atlassian.net\ncustom_fields:\n  Team: {read}\n"
        ))
        .unwrap();
        let plan = plan_create_fields(&client(&server), &create).await.unwrap();
        assert!(!plan.fields.contains_key("customfield_10500"));
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
        assert!(plan.warnings[0].contains("`Team` was not set"));
    }

    #[tokio::test]
    async fn a_create_looks_a_team_name_of_another_sites_document_up() {
        let server = team_site().await;
        mount_suggestions(&server, platform()).await;
        let create =
            resolve("instance: https://other.atlassian.net\ncustom_fields:\n  Team: Platform\n")
                .unwrap();
        let plan = plan_create_fields(&client(&server), &create).await.unwrap();
        assert_eq!(plan.fields["customfield_10500"], TEAM_ID);
    }

    /// [`team_site`] with its type a sub-task type.
    async fn team_subtask_site() -> wiremock::MockServer {
        let server = team_site().await;
        wiremock::Mock::given(wiremock::matchers::path(
            "/rest/api/3/issue/createmeta/PROJ/issuetypes",
        ))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0, "maxResults": 100, "total": 1,
                "issueTypes": [{
                    "id": crate::test_support::CREATE_SCREEN_ISSUE_TYPE_ID,
                    "name": "Task",
                    "subtask": true
                }]
            })),
        )
        .with_priority(1)
        .mount(&server)
        .await;
        server
    }

    #[tokio::test]
    async fn a_team_given_for_a_sub_task_is_reported() {
        // Jira takes it and gives the sub-task its parent's team.
        let given = BTreeMap::from([("Team".to_string(), TEAM_ID.into())]);
        for (server, warned) in [
            (team_subtask_site().await, true),
            (team_site().await, false),
        ] {
            let mut create = resolve("").unwrap();
            create.set_fields = given.clone();
            let (plan, warnings) =
                crate::atlassian::warnings::collect(plan_create_fields(&client(&server), &create))
                    .await;
            assert_eq!(plan.unwrap().fields["customfield_10500"], TEAM_ID);
            assert_eq!(
                warnings.iter().any(|w| w == INHERITED_TEAM_WARNING),
                warned,
                "{warnings:?}"
            );

            let (fields, warnings) = crate::atlassian::warnings::collect(
                resolve_create_custom_fields(&client(&server), "PROJ", "Task", &given, &[]),
            )
            .await;
            fields.unwrap();
            assert_eq!(!warnings.is_empty(), warned, "{warnings:?}");
        }
    }

    #[tokio::test]
    async fn a_copied_or_cleared_team_of_a_sub_task_is_not_reported() {
        let server = team_subtask_site().await;
        // As a clone gives its sub-tasks: copied values are not asked for.
        let mut copied = resolve(&format!("custom_fields:\n  Team: {TEAM_ID}\n")).unwrap();
        copied.warn_overrides = false;
        let mut cleared = resolve("").unwrap();
        cleared.set_fields = BTreeMap::from([("Team".to_string(), serde_norway::Value::Null)]);
        for create in [copied, cleared] {
            let (plan, warnings) =
                crate::atlassian::warnings::collect(plan_create_fields(&client(&server), &create))
                    .await;
            plan.unwrap();
            assert!(warnings.is_empty(), "{warnings:?}");
        }
    }

    // ── the assignee on Server and Data Center (issue #986) ──

    fn pat(server: &wiremock::MockServer) -> AtlassianClient {
        AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    /// A Server/Data Center site whose assignable search of project `PROJ`
    /// answers `users` for the `username` text `query`.
    async fn dc_site(query: &str, users: serde_json::Value) -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path(
            "/rest/api/2/user/assignable/search",
        ))
        .and(wiremock::matchers::query_param("project", "PROJ"))
        .and(wiremock::matchers::query_param("username", query))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(users))
        .mount(&server)
        .await;
        server
    }

    fn dc_user(name: &str, display_name: &str, email: &str) -> serde_json::Value {
        serde_json::json!({
            "name": name, "key": format!("JIRAUSER-{name}"), "displayName": display_name,
            "emailAddress": email, "active": true
        })
    }

    #[tokio::test]
    async fn on_server_the_assignee_is_looked_up_and_sent_by_user_name() {
        for requested in ["Alice Example", "alice@example.com", "ALICE"] {
            let server = dc_site(
                requested,
                serde_json::json!([
                    dc_user("alice", "Alice Example", "alice@example.com"),
                    dc_user("alicia", "Alice Examples", "alicia@example.com")
                ]),
            )
            .await;
            let create = resolve(&format!("assignee: {requested}\n")).unwrap();
            let plan = plan_create_fields(&pat(&server), &create).await.unwrap();
            assert_eq!(
                serde_json::to_value(&plan.fields).unwrap(),
                serde_json::json!({"assignee": {"name": "alice"}}),
                "{requested}"
            );
            let sent: Vec<_> = server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .map(|r| r.url.path().to_string())
                .collect();
            assert_eq!(sent, ["/rest/api/2/user/assignable/search"], "{requested}");
        }
    }

    #[tokio::test]
    async fn on_server_an_ambiguous_assignee_is_refused_with_user_names_listed() {
        let server = dc_site(
            "Sam Example",
            serde_json::json!([
                dc_user("sam1", "Sam Example", "sam1@example.com"),
                dc_user("sam2", "Sam Example", "sam2@example.com")
            ]),
        )
        .await;
        let create = resolve("assignee: Sam Example\n").unwrap();
        let err = plan_create_fields(&pat(&server), &create)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(
                "assignee `Sam Example` matches 2 active users who can be assigned issues in PROJ"
            ),
            "{err}"
        );
        assert!(err.contains("sam1") && err.contains("sam2"), "{err}");
        assert!(
            err.contains("Give their user name in `assignee:` instead"),
            "{err}"
        );
        assert!(err.contains("`jira assign`"), "{err}");
    }

    #[tokio::test]
    async fn on_server_a_user_without_a_user_name_is_refused_not_sent_empty() {
        let server = dc_site(
            "Ghost",
            serde_json::json!([{"displayName": "Ghost", "active": true}]),
        )
        .await;
        let create = resolve("assignee: Ghost\n").unwrap();
        let err = plan_create_fields(&pat(&server), &create)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("with no user name"), "{err}");
    }

    #[tokio::test]
    async fn on_server_an_account_id_in_the_document_is_refused_before_any_request() {
        let server = wiremock::MockServer::start().await;
        let create = resolve(&format!("assignee_account_id: {BOB_ID}\n")).unwrap();
        let err = plan_create_fields(&pat(&server), &create)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(err, NO_ACCOUNT_IDS_ON_SERVER);
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn on_server_an_assignee_that_is_a_user_name_not_in_the_shape_of_an_account_id_is_looked_up(
    ) {
        // `assignee_account_id:` keeps its check of the shape of an account
        // ID, since a document is read before the deployment is known; a
        // user name goes in `assignee:`.
        let err = resolve("assignee_account_id: jdoe\n").unwrap_err();
        assert!(
            err.to_string()
                .contains(r#"`assignee_account_id` "jdoe" is not an account ID"#),
            "{err}"
        );
        let server = dc_site(
            "jdoe",
            serde_json::json!([dc_user("jdoe", "John Doe", "jdoe@example.com")]),
        )
        .await;
        let create = resolve("assignee: jdoe\n").unwrap();
        let plan = plan_create_fields(&pat(&server), &create).await.unwrap();
        assert_eq!(plan.fields["assignee"], serde_json::json!({"name": "jdoe"}));
    }

    #[tokio::test]
    async fn on_server_an_explicit_assignee_replaces_the_documents_account_id() {
        // As on `jira write`: the explicit value wins, and the document's
        // `assignee_account_id` is then not refused.
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen_in(
            &server,
            2,
            "PROJ",
            "Task",
            serde_json::json!({
                "assignee": {"name": "Assignee", "schema": {"type": "user",
                    "custom": "com.atlassian.jira.plugin.system.customfieldtypes:userpicker"}},
            }),
        )
        .await;
        let mut create = resolve(&format!("assignee_account_id: {BOB_ID}\n")).unwrap();
        create.set_fields = BTreeMap::from([("assignee".to_string(), CAROL_ID.into())]);
        let plan = plan_create_fields(&pat(&server), &create).await.unwrap();
        assert_eq!(
            serde_json::to_value(&plan.fields).unwrap(),
            serde_json::json!({"assignee": {"accountId": CAROL_ID}})
        );
        // Without the explicit value it is refused, after the screen is read.
        create.set_fields.clear();
        let err = plan_create_fields(&pat(&server), &create).await;
        assert_eq!(err.unwrap_err().to_string(), NO_ACCOUNT_IDS_ON_SERVER);
    }

    #[tokio::test]
    async fn on_server_a_reporter_account_id_is_refused() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_create_screen_in(
            &server,
            2,
            "PROJ",
            "Task",
            serde_json::json!({
                "reporter": {"name": "Reporter", "schema": {"type": "user", "system": "reporter"}},
            }),
        )
        .await;
        let create = resolve(&format!("reporter_account_id: {BOB_ID}\n")).unwrap();
        let err = plan_create_fields(&pat(&server), &create)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(err, NO_REPORTER_ACCOUNT_IDS_ON_SERVER);
        // Cloud sends it as it always has.
        let site = create_site().await;
        let plan = plan_create_fields(&client(&site), &create).await.unwrap();
        assert_eq!(
            plan.fields["reporter"],
            serde_json::json!({"accountId": BOB_ID})
        );
    }
}
