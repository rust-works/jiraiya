//! Creating, updating, deleting, archiving and restoring a Jira Cloud project
//! (rust-works/jiraiya#472):
//! - `POST /rest/api/3/project`
//! - `PUT /rest/api/3/project/{projectIdOrKey}`
//! - `DELETE /rest/api/3/project/{projectIdOrKey}?enableUndo=…`
//! - `POST /rest/api/3/project/{projectIdOrKey}/archive`
//! - `POST /rest/api/3/project/{projectIdOrKey}/restore`, from the trash or the
//!   archive
//!
//! A delete moves the project to Jira's trash, which keeps it for 60 days,
//! unless it is asked to be permanent. `GET /rest/api/3/project/{key}` answers
//! 404 for a trashed project, so a delete and a restore read their target with
//! `GET /rest/api/3/project/search`, which can list the trash. Jira answers a
//! repeated move to the trash with success, so one that would do nothing is
//! refused here.
//!
//! Jira Cloud answers an update naming a lead it does not know with HTTP 200,
//! saves the rest of it and keeps the old lead. So a lead is looked up before
//! it is sent, and the answer of an update is checked for it.
//!
//! A create may name existing schemes for the project to use, by ID or taken
//! from another project (rust-works/jiraiya#954). That shares them and copies
//! nothing. The new project's schemes are read back afterwards.
//!
//! Jira does not delete an archived project, so it is restored first. Archiving
//! needs a Premium or Enterprise plan, so archiving a project and restoring an
//! archived one are tested against mocks only. Atlassian's `OpenAPI` document
//! says both that the restore request restores an archived project and, under
//! the archive request, to restore one in the Jira UI.
//!
//! Server and Data Center are not supported: they have no project trash, so a
//! delete there is permanent, and they name a lead by user name. Every method
//! refuses a personal access token before sending anything.

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::atlassian::account_id::ACCOUNT_ID_FORMS;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::delete_target::UNREAD_AFTER_ANSWER;
use crate::atlassian::error::AtlassianError;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_scheme::{JiraProjectSchemeRefs, FIELD_SCHEMES_UNSERVED};
use crate::atlassian::request_url::{path_segment, query_value};
use crate::atlassian::unconfirmed_create::Create;
use crate::utils::terminal;

/// How long Jira's trash keeps a project before deleting it permanently.
const TRASH_DAYS: u32 = 60;

/// The lengths of a project name Jira Cloud takes, in UTF-16 code units.
const NAME_UNITS: std::ops::RangeInclusive<usize> = 2..=80;

/// The kind of a project (`projectTypeKey`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JiraProjectType {
    /// A business project.
    Business,
    /// A software project.
    Software,
    /// A Jira Service Management project.
    ServiceDesk,
    /// A Jira Customer Service Management project.
    CustomerService,
}

impl JiraProjectType {
    /// Jira's spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Business => "business",
            Self::Software => "software",
            Self::ServiceDesk => "service_desk",
            Self::CustomerService => "customer_service",
        }
    }
}

/// Whom Jira assigns a project's new issues by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JiraProjectAssigneeType {
    /// The project's lead.
    ProjectLead,
    /// Nobody.
    Unassigned,
}

impl JiraProjectAssigneeType {
    /// Jira's spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProjectLead => "PROJECT_LEAD",
            Self::Unassigned => "UNASSIGNED",
        }
    }
}

/// Existing schemes a new project is to use, by ID. `None` leaves the choice
/// to the project its schemes are shared with, or else to Jira.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JiraNewProjectSchemes {
    /// The workflow scheme (`workflowScheme`).
    pub workflow: Option<u64>,
    /// The issue type scheme (`issueTypeScheme`).
    pub issue_type: Option<u64>,
    /// The issue type screen scheme (`issueTypeScreenScheme`).
    pub issue_type_screen: Option<u64>,
    /// The field scheme (`fieldScheme`).
    pub field: Option<u64>,
    /// The permission scheme (`permissionScheme`).
    pub permission: Option<u64>,
    /// The notification scheme (`notificationScheme`).
    pub notification: Option<u64>,
    /// The issue security scheme (`issueSecurityScheme`).
    pub issue_security: Option<u64>,
}

/// What is said wherever a new project is given existing schemes.
pub(crate) const SHARING_IS_NOT_COPYING: &str =
    "Sharing is not copying: the new project uses the same schemes, so a later change to one of \
     them, or to a workflow or screen it uses, changes every project that shares it.";

/// One of the schemes a project create takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SchemeKind {
    Workflow,
    IssueType,
    IssueTypeScreen,
    Field,
    Permission,
    Notification,
    IssueSecurity,
}

impl SchemeKind {
    const ALL: [Self; 7] = [
        Self::Workflow,
        Self::IssueType,
        Self::IssueTypeScreen,
        Self::Field,
        Self::Permission,
        Self::Notification,
        Self::IssueSecurity,
    ];

    /// Its field in the body of `POST /rest/api/3/project`.
    const fn body_key(self) -> &'static str {
        match self {
            Self::Workflow => "workflowScheme",
            Self::IssueType => "issueTypeScheme",
            Self::IssueTypeScreen => "issueTypeScreenScheme",
            Self::Field => "fieldScheme",
            Self::Permission => "permissionScheme",
            Self::Notification => "notificationScheme",
            Self::IssueSecurity => "issueSecurityScheme",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Workflow => "workflow scheme",
            Self::IssueType => "issue type scheme",
            Self::IssueTypeScreen => "issue type screen scheme",
            Self::Field => "field scheme",
            Self::Permission => "permission scheme",
            Self::Notification => "notification scheme",
            Self::IssueSecurity => "issue security scheme",
        }
    }

    /// Whether Jira refuses a project template beside it.
    const fn excludes_template(self) -> bool {
        matches!(
            self,
            Self::Workflow | Self::IssueType | Self::IssueTypeScreen | Self::Field
        )
    }

    /// Whether a project may have no scheme of this kind.
    const fn is_optional(self) -> bool {
        matches!(self, Self::Notification | Self::IssueSecurity)
    }

    const fn given(self, schemes: &JiraNewProjectSchemes) -> Option<u64> {
        match self {
            Self::Workflow => schemes.workflow,
            Self::IssueType => schemes.issue_type,
            Self::IssueTypeScreen => schemes.issue_type_screen,
            Self::Field => schemes.field,
            Self::Permission => schemes.permission,
            Self::Notification => schemes.notification,
            Self::IssueSecurity => schemes.issue_security,
        }
    }

    /// The scheme of this kind that `refs` names, if any. Only Jira's default
    /// workflow scheme has no ID.
    fn of(self, refs: &JiraProjectSchemeRefs) -> Option<FoundScheme> {
        let scheme = match self {
            Self::Workflow => {
                return refs.workflow_scheme.as_ref().map(|s| FoundScheme {
                    id: s.id,
                    name: Some(s.name.clone()),
                })
            }
            Self::IssueType => &refs.issue_type_scheme,
            Self::IssueTypeScreen => &refs.issue_type_screen_scheme,
            Self::Field => &refs.field_scheme,
            Self::Permission => &refs.permission_scheme,
            Self::Notification => &refs.notification_scheme,
            Self::IssueSecurity => &refs.issue_security_scheme,
        };
        scheme.as_ref().map(|s| FoundScheme {
            id: Some(s.id),
            name: s.name.clone(),
        })
    }
}

/// A scheme as a project was read to use it.
struct FoundScheme {
    id: Option<u64>,
    name: Option<String>,
}

/// `ID (name)`, the ID alone, or for no ID Jira's default.
fn scheme_text(id: Option<u64>, name: Option<&str>) -> String {
    match (id, name) {
        (Some(id), Some(name)) => format!("{id} ({})", terminal::line(name)),
        (Some(id), None) => id.to_string(),
        (None, _) => "Jira's default".to_string(),
    }
}

/// What a create does about one kind of scheme.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlannedScheme {
    /// Sent by the ID the caller gave.
    Given(u64),
    /// Sent: the one the source project uses.
    Source { id: u64, name: Option<String> },
    /// The source uses Jira's default workflow scheme, which has no ID, so
    /// none is sent.
    DefaultWorkflow,
    /// The source has none, so none is sent.
    SourceHasNone,
}

/// What reading a new project's schemes back showed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SchemesConfirmation {
    /// Whether every scheme asked for was seen in use.
    pub confirmed: bool,
    /// What else there is to say.
    pub notes: Vec<String>,
}

/// The existing schemes a project create is to give the new project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectSchemesPlan {
    /// The key and name of the project they are shared with, if any.
    pub source: Option<(String, String)>,
    /// What is done about each.
    pub schemes: Vec<(SchemeKind, PlannedScheme)>,
}

impl ProjectSchemesPlan {
    /// Ends the sentence that says a project is created.
    pub fn heading(&self) -> String {
        match &self.source {
            Some((key, name)) => format!(
                "sharing schemes with {} ({})",
                terminal::line(key),
                terminal::line(name)
            ),
            None => "using existing schemes".to_string(),
        }
    }

    fn source_key(&self) -> &str {
        self.source.as_ref().map_or("the source", |(key, _)| key)
    }

    fn line(&self, kind: SchemeKind, planned: &PlannedScheme) -> String {
        let label = kind.label();
        match planned {
            PlannedScheme::Given(id) => format!("{label}: {id}, as given"),
            PlannedScheme::Source { id, name } => {
                format!("{label}: {}", scheme_text(Some(*id), name.as_deref()))
            }
            PlannedScheme::DefaultWorkflow => {
                format!("{label}: Jira's default, which has no ID, so none is sent")
            }
            PlannedScheme::SourceHasNone => format!(
                "{label}: none is sent, as {} has none",
                terminal::line(self.source_key())
            ),
        }
    }

    /// One line for each scheme.
    pub fn lines(&self) -> Vec<String> {
        self.schemes
            .iter()
            .map(|(kind, planned)| self.line(*kind, planned))
            .collect()
    }

    /// The lines for the schemes that the request does not name.
    #[cfg_attr(not(feature = "mcp"), allow(dead_code))]
    pub fn unsent_lines(&self) -> Vec<String> {
        self.schemes
            .iter()
            .filter(|(_, planned)| {
                matches!(
                    planned,
                    PlannedScheme::DefaultWorkflow | PlannedScheme::SourceHasNone
                )
            })
            .map(|(kind, planned)| self.line(*kind, planned))
            .collect()
    }
}

/// A project to create.
#[derive(Debug, Clone, Copy, Default)]
pub struct JiraNewProject<'a> {
    /// Its key.
    pub key: &'a str,
    /// Its name.
    pub name: &'a str,
    /// Its type; Jira takes it from the template when there is none.
    pub project_type: Option<JiraProjectType>,
    /// The key of the template to make it from (`projectTemplateKey`).
    pub template: Option<&'a str>,
    /// A company-managed project whose schemes the new one is to use; the
    /// type is then that project's, unless one is given.
    pub shared_with: Option<&'a str>,
    /// Existing schemes for it to use, which win over those of `shared_with`.
    pub schemes: JiraNewProjectSchemes,
    /// Its lead: an account ID or `me`, which is also the default.
    pub lead: Option<&'a str>,
    /// Its description.
    pub description: Option<&'a str>,
    /// A link to information about it.
    pub url: Option<&'a str>,
    /// Whom its new issues are assigned by default.
    pub assignee_type: Option<JiraProjectAssigneeType>,
}

/// The changes to make to a project. `None` leaves a value as it is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JiraProjectEdit<'a> {
    /// A new name.
    pub name: Option<&'a str>,
    /// A new description; empty clears it.
    pub description: Option<&'a str>,
    /// A new link; empty clears it.
    pub url: Option<&'a str>,
    /// A new lead: an account ID or `me`.
    pub lead: Option<&'a str>,
    /// Whom new issues are assigned by default.
    pub assignee_type: Option<JiraProjectAssigneeType>,
}

/// A project Jira created.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraCreatedProject {
    /// Project ID.
    pub id: String,
    /// Project key.
    pub key: String,
}

/// The `POST` that would create a project.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProjectCreatePlan {
    /// The key asked for.
    pub key: String,
    /// The name asked for.
    pub name: String,
    /// The request's path.
    pub path: String,
    /// The request's body.
    pub body: serde_json::Value,
    /// The existing schemes the body and the source give it, if any.
    pub sharing: Option<ProjectSchemesPlan>,
}

impl ProjectCreatePlan {
    /// What a dry run of it has not checked.
    pub fn not_checked(&self) -> &'static str {
        match (&self.sharing, self.body.get("projectTemplateKey")) {
            (None, _) => {
                "that you may create projects, and that the site has this type and template"
            }
            (Some(_), Some(_)) => {
                "that you may create projects, that the site has this type and template, and that \
                 Jira takes these schemes for it"
            }
            (Some(_), None) => {
                "that you may create projects, that the site has this type, and that Jira takes \
                 these schemes for it"
            }
        }
    }
}

/// The `PUT` that would update a project, which was read to name it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProjectUpdatePlan {
    /// The project's key.
    pub key: String,
    /// The project's name before the update.
    pub name: String,
    /// The request's path.
    pub path: String,
    /// The request's body.
    pub body: serde_json::Value,
}

/// Where a project is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProjectState {
    /// In use.
    Live,
    /// In the trash.
    Trashed,
    /// Archived.
    Archived,
}

/// A project as read before a delete, an archive or a restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FoundProject {
    /// Project ID, which the request names it by.
    pub id: String,
    /// Project key.
    pub key: String,
    /// Project name.
    pub name: String,
    /// Its description.
    description: Option<String>,
    /// Its lead's account ID.
    lead: Option<String>,
    /// Where it is.
    pub state: ProjectState,
    /// How many issues Jira counts in it, when it says.
    pub issues: Option<u64>,
}

impl FoundProject {
    /// `project KEY (Name)`.
    pub fn named(&self) -> String {
        format!("project {} ({})", self.key, terminal::line(&self.name))
    }

    /// Jira's count of its issues as a sentence and a space, or nothing.
    fn counted(&self) -> String {
        match self.issues {
            Some(1) => "Jira counts 1 issue in it. ".to_string(),
            Some(count) => format!("Jira counts {count} issues in it. "),
            None => String::new(),
        }
    }

    /// Fails when `found`, read after a question was answered, is not as this
    /// was when the question named it. `done` is what was not done.
    fn ensure_unchanged(&self, found: &Self, done: &str) -> Result<()> {
        let changed: Vec<&str> = [
            ("ID", self.id != found.id),
            ("key", self.key != found.key),
            ("name", self.name != found.name),
            ("description", self.description != found.description),
            ("lead", self.lead != found.lead),
            ("state", self.state != found.state),
        ]
        .into_iter()
        .filter_map(|(label, changed)| changed.then_some(label))
        .collect();
        if changed.is_empty() {
            return Ok(());
        }
        bail!(
            "Nothing was {done}: the {} of project {} changed while you were asked. Look at it, \
             then run the command again",
            changed.join(", "),
            self.key
        )
    }
}

/// A delete of a project that may go ahead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectDeletePlan {
    /// The project.
    pub project: FoundProject,
    /// Whether it is deleted for good rather than moved to the trash.
    pub permanent: bool,
    /// The request's path.
    pub path: String,
}

impl ProjectDeletePlan {
    /// What the delete does, for a question or a dry run to follow with
    /// [`Self::consequences`]: `move project KEY (Name) to the trash`.
    pub fn action(&self) -> String {
        let named = self.project.named();
        match (self.permanent, &self.project.state) {
            (false, _) => format!("move {named} to the trash"),
            (true, ProjectState::Trashed) => {
                format!("permanently delete {named}, which is in the trash")
            }
            (true, _) => format!("permanently delete {named}"),
        }
    }

    /// What the delete takes with it, and whether it can be taken back.
    /// `restore` names what brings a project back from the trash, quoted.
    pub fn consequences(&self, restore: &str) -> String {
        let counted = self.project.counted();
        if self.permanent {
            format!("{counted}Everything in it is lost and cannot be restored.")
        } else {
            format!(
                "{counted}Jira keeps it in the trash for {TRASH_DAYS} days, where {restore} can \
                 bring it back, then deletes it for good."
            )
        }
    }

    /// What was done, once it is.
    pub fn done(&self) -> String {
        let named = self.project.named();
        if self.permanent {
            format!("Permanently deleted {named}.")
        } else {
            format!(
                "Moved {named} to the trash. `jira project restore {}` brings it back.",
                self.project.key
            )
        }
    }

    /// Checks `now`, the same read made after a question was answered,
    /// against what the question named.
    ///
    /// # Errors
    ///
    /// When the second read failed or found something else.
    pub fn recheck(&self, now: Result<Self>) -> Result<()> {
        let now = now.context(UNREAD_AFTER_ANSWER)?;
        self.project.ensure_unchanged(&now.project, "deleted")
    }
}

/// An archive of a project that may go ahead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectArchivePlan {
    /// The project.
    pub project: FoundProject,
    /// The request's path.
    pub path: String,
}

impl ProjectArchivePlan {
    /// What archiving does. `restore` names what brings the project back,
    /// quoted.
    pub fn consequences(&self, restore: &str) -> String {
        format!(
            "{}The project and its issues are taken out of use until {restore} (or the Jira UI) \
             brings it back.",
            self.project.counted()
        )
    }

    /// Checks `now`, the same read made after a question was answered,
    /// against what the question named.
    ///
    /// # Errors
    ///
    /// When the second read failed or found something else.
    pub fn recheck(&self, now: Result<Self>) -> Result<()> {
        let now =
            now.context("Nothing was archived: the read made again after your answer failed")?;
        self.project.ensure_unchanged(&now.project, "archived")
    }
}

/// A restore of a project from the trash or the archive that may go ahead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectRestorePlan {
    /// The project.
    pub project: FoundProject,
    /// The request's path.
    pub path: String,
}

/// The wire shape of a page of `GET /rest/api/3/project/search`.
#[derive(Deserialize)]
struct SearchPage {
    values: Vec<SearchEntry>,
}

#[derive(Deserialize)]
struct SearchEntry {
    id: String,
    key: String,
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    lead: Option<Lead>,
    #[serde(default)]
    deleted: bool,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    insight: Option<Insight>,
}

#[derive(Deserialize)]
struct Lead {
    #[serde(rename = "accountId", default)]
    account_id: Option<String>,
}

#[derive(Deserialize)]
struct Insight {
    #[serde(rename = "totalIssueCount", default)]
    total_issue_count: Option<u64>,
}

impl From<SearchEntry> for FoundProject {
    fn from(entry: SearchEntry) -> Self {
        let state = if entry.deleted {
            ProjectState::Trashed
        } else if entry.archived {
            ProjectState::Archived
        } else {
            ProjectState::Live
        };
        Self {
            id: entry.id,
            key: entry.key,
            name: entry.name,
            description: entry.description,
            lead: entry.lead.and_then(|lead| lead.account_id),
            state,
            issues: entry.insight.and_then(|insight| insight.total_issue_count),
        }
    }
}

/// The wire shape of the `201` answer of a create.
#[derive(Deserialize)]
struct CreatedEntry {
    id: serde_json::Number,
    key: String,
}

/// What `GET /rest/api/3/projectvalidate/key` answers: empty when the key is
/// free and well formed.
#[derive(Deserialize)]
struct KeyErrors {
    #[serde(rename = "errorMessages", default)]
    messages: Vec<String>,
    #[serde(default)]
    errors: std::collections::BTreeMap<String, String>,
}

/// The wire shape of the answer of an update, as far as it is checked.
#[derive(Deserialize)]
struct UpdatedEntry {
    #[serde(default)]
    lead: Option<Lead>,
}

/// Fails for a project argument that is blank, such as an unset shell
/// variable: Jira ignores an empty `keys=` and lists every project.
fn require_project(project: &str) -> Result<()> {
    if project.trim().is_empty() {
        bail!("The project key or ID is blank, so nothing was changed");
    }
    Ok(())
}

/// Fails for a name that is blank.
fn require_name(name: &str) -> Result<()> {
    if name.trim().is_empty() {
        bail!("The project name is blank, so nothing was changed");
    }
    Ok(())
}

/// What a delete takes.
const DELETE_PERMISSION: &str = "the Administer Jira permission";

/// What an archive takes.
const ARCHIVE_PERMISSION: &str = "the Administer Jira permission";

/// What a restore takes.
const RESTORE_PERMISSION: &str =
    "the Administer Jira permission, or for a team-managed project its Administer Projects \
     permission";

/// Explains a delete, archive or restore Jira answered with `404` for a project that
/// was just read, which it also answers without the permission to do it,
/// named by `permission`.
fn refused_for_permission(error: anyhow::Error, what: &str, permission: &str) -> anyhow::Error {
    let not_found = matches!(
        error.downcast_ref::<AtlassianError>(),
        Some(AtlassianError::ApiRequestFailed { status: 404, .. })
    );
    if not_found {
        error.context(format!(
            "Jira would not {what}; it answers as for a missing project when you lack \
             {permission}"
        ))
    } else {
        error
    }
}

impl AtlassianClient {
    fn require_cloud_project_admin(&self, what: &'static str) -> Result<()> {
        self.require_jira_cloud(what, ServerDcGap::ProjectAdmin)
    }

    /// `/rest/api/3/project/{project}`.
    fn project_url(&self, project: &str) -> Result<String> {
        Ok(self.jira_api_url(&format!(
            "project/{}",
            path_segment("project key", project)?
        )))
    }

    /// The account ID that `who` names as a project's lead: `me` (in any
    /// case) is looked up as the current user; anything else must have the
    /// form of an account ID and not be one Jira says it has no user for.
    async fn resolve_project_lead(&self, who: &str) -> Result<String> {
        let who = who.trim();
        if who.eq_ignore_ascii_case("me") {
            let me = self.get_myself().await?;
            if me.account_id.is_empty() {
                bail!(
                    "Jira did not give the current user's account ID, so `me` cannot be the lead"
                );
            }
            return Ok(me.account_id);
        }
        if !self.could_name_a_user(who) {
            bail!(
                "The project lead {who:?} is not an account ID or `me`: {ACCOUNT_ID_FORMS}. \
                 `jira user search` (MCP: `jira_user_search`) finds a user's."
            );
        }
        let exists = self
            .jira_account_exists(who)
            .await
            .context("Failed to look up the project lead, so nothing was changed")?;
        if exists == Some(false) {
            bail!(
                "Jira has no user with the account ID {who:?} that you can see, so nothing was \
                 changed. `jira user search` (MCP: `jira_user_search`) finds users."
            );
        }
        Ok(who.to_string())
    }

    /// Builds the request that would create `new`, looking its lead up.
    ///
    /// # Errors
    ///
    /// When a value is refused or the lead cannot be resolved.
    pub(crate) async fn plan_project_create(
        &self,
        new: &JiraNewProject<'_>,
    ) -> Result<ProjectCreatePlan> {
        self.require_cloud_project_admin("Creating a project")?;
        require_name(new.name)?;
        if new.key.trim().is_empty() {
            bail!("The project key is blank, so nothing was changed");
        }
        if new.project_type.is_none() && new.template.is_none() && new.shared_with.is_none() {
            bail!("Give the project a type, a template, or both, so Jira knows what to create");
        }
        let excludes_template = new.shared_with.is_some()
            || SchemeKind::ALL
                .iter()
                .any(|kind| kind.excludes_template() && kind.given(&new.schemes).is_some());
        if new.template.is_some() && excludes_template {
            bail!(
                "Jira takes no project template beside a workflow, issue type, issue type screen \
                 or field scheme, so `--template` (MCP: `template`) cannot go with those or with \
                 `--shared-with` (MCP: `shared_with`). Nothing was changed"
            );
        }
        // Jira answers a template that is no module key with a 500, which
        // would read as a project that may have been created.
        if let Some(template) = new.template {
            if !template.contains(':') {
                bail!(
                    "{template:?} is not a project template key: one has a `:`, such as \
                     `com.pyxis.greenhopper.jira:gh-simplified-agility-scrum`, so nothing was \
                     changed"
                );
            }
        }
        let lead = self.resolve_project_lead(new.lead.unwrap_or("me")).await?;
        let (source_type, sharing) = self.plan_project_schemes(new).await?;
        let mut body = serde_json::json!({
            "key": new.key,
            "name": new.name,
            "leadAccountId": lead,
        });
        if let Some(project_type) = new.project_type {
            body["projectTypeKey"] = project_type.as_str().into();
        } else if let Some(source_type) = source_type {
            body["projectTypeKey"] = source_type.into();
        }
        for (kind, planned) in sharing.iter().flat_map(|plan| &plan.schemes) {
            if let PlannedScheme::Given(id) | PlannedScheme::Source { id, .. } = planned {
                body[kind.body_key()] = (*id).into();
            }
        }
        if let Some(template) = new.template {
            body["projectTemplateKey"] = template.into();
        }
        if let Some(description) = new.description {
            body["description"] = description.into();
        }
        if let Some(url) = new.url {
            body["url"] = url.into();
        }
        if let Some(assignee_type) = new.assignee_type {
            body["assigneeType"] = assignee_type.as_str().into();
        }
        Ok(ProjectCreatePlan {
            key: new.key.to_string(),
            name: new.name.to_string(),
            path: self.jira_api_path("project"),
            body,
            sharing,
        })
    }

    /// The schemes `new` is to be created with, reading those of the project
    /// it shares them with, and that project's type where `new` needs it.
    ///
    /// # Errors
    ///
    /// When the source's schemes cannot all be read: a create without one
    /// would give the new project a scheme of its own.
    async fn plan_project_schemes(
        &self,
        new: &JiraNewProject<'_>,
    ) -> Result<(Option<String>, Option<ProjectSchemesPlan>)> {
        let Some(source) = new.shared_with else {
            let schemes: Vec<_> = SchemeKind::ALL
                .iter()
                .filter_map(|&kind| Some((kind, PlannedScheme::Given(kind.given(&new.schemes)?))))
                .collect();
            let plan = (!schemes.is_empty()).then_some(ProjectSchemesPlan {
                source: None,
                schemes,
            });
            return Ok((None, plan));
        };
        if source.trim().is_empty() {
            bail!("The project to share the schemes of is blank, so nothing was changed");
        }
        let (source_type, refs) =
            self.get_jira_sharing_source(source)
                .await
                .with_context(|| {
                    format!("Cannot share the schemes of {source}, so nothing was changed")
                })?;
        let key = &refs.project_key;
        let mut schemes = Vec::new();
        let mut missing = Vec::new();
        for kind in SchemeKind::ALL {
            let planned = if let Some(id) = kind.given(&new.schemes) {
                PlannedScheme::Given(id)
            } else {
                match kind.of(&refs) {
                    Some(FoundScheme { id: Some(id), name }) => PlannedScheme::Source { id, name },
                    Some(FoundScheme { id: None, .. }) => PlannedScheme::DefaultWorkflow,
                    None if kind.is_optional() => PlannedScheme::SourceHasNone,
                    None => {
                        missing.push(kind.label());
                        continue;
                    }
                }
            };
            schemes.push((kind, planned));
        }
        // Such a site has no field scheme ID to give either.
        if missing.contains(&SchemeKind::Field.label())
            && refs.notes.iter().any(|note| note == FIELD_SCHEMES_UNSERVED)
        {
            bail!(
                "`--shared-with` (MCP: `shared_with`) is not supported on a site that does not \
                 serve field schemes (HTTP 404), so nothing was changed. Leave it out and give the \
                 other schemes by ID; the new project then gets the default field configuration."
            );
        }
        if !missing.is_empty() {
            bail!(
                "Could not read the {} of {key}, so nothing was changed: a project created \
                 without {} would not share it. {}\nGive each by ID beside `--shared-with` (MCP: \
                 `shared_with`), or leave that out and give the schemes by ID.",
                missing.join(" or the "),
                if missing.len() == 1 { "it" } else { "them" },
                refs.notes.join(" ")
            );
        }
        let source_type = match (new.project_type, source_type) {
            (Some(_), _) => None,
            (None, Some(source_type)) => Some(source_type),
            (None, None) => bail!(
                "Jira did not say what type of project {key} is, so nothing was changed: give \
                 the type"
            ),
        };
        Ok((
            source_type,
            Some(ProjectSchemesPlan {
                source: Some((refs.project_key, refs.project_name)),
                schemes,
            }),
        ))
    }

    /// Reads the schemes of the project `created` from `plan`, to see that it
    /// uses those asked for. A plan that asked for none is confirmed without
    /// a read.
    ///
    /// # Errors
    ///
    /// When the new project uses another scheme than one asked for. The
    /// project exists all the same, which the error says.
    pub(crate) async fn confirm_project_schemes(
        &self,
        plan: &ProjectCreatePlan,
        created: &JiraCreatedProject,
    ) -> Result<SchemesConfirmation> {
        let Some(sharing) = &plan.sharing else {
            return Ok(SchemesConfirmation {
                confirmed: true,
                notes: Vec::new(),
            });
        };
        let key = &created.key;
        let check =
            format!("Check with `jira project schemes {key}` (MCP: `jira_project_schemes`).");
        let refs = match self.get_jira_project_scheme_refs(key).await {
            Ok(refs) => refs,
            Err(error) => {
                return Ok(SchemesConfirmation {
                    confirmed: false,
                    notes: vec![format!(
                        "The schemes of {key} could not be read back to confirm them: {error:#}. \
                         {check}"
                    )],
                })
            }
        };
        let mut confirmed = true;
        let mut wrong = Vec::new();
        let mut notes = Vec::new();
        for (kind, planned) in &sharing.schemes {
            let label = kind.label();
            let found = kind.of(&refs);
            let reported = found.as_ref().map_or_else(
                || "none".to_string(),
                |found| scheme_text(found.id, found.name.as_deref()),
            );
            let wanted = match planned {
                PlannedScheme::Given(id) | PlannedScheme::Source { id, .. } => Some(*id),
                PlannedScheme::DefaultWorkflow => None,
                PlannedScheme::SourceHasNone => {
                    if found.is_some() {
                        notes.push(format!(
                            "{} has no {label}, but Jira gave {key} {reported}.",
                            sharing.source_key()
                        ));
                    }
                    continue;
                }
            };
            match found {
                Some(found) if found.id == wanted => {}
                // Jira saying nothing of a scheme every project has does not
                // show that another one is in use.
                None if !kind.is_optional() => {
                    confirmed = false;
                    notes.push(format!(
                        "Jira did not report the {label} of {key}, so it is not confirmed. {check}"
                    ));
                }
                _ => wrong.push(format!(
                    "the {label} asked for is {}, and Jira reports {reported}",
                    scheme_text(wanted, None)
                )),
            }
        }
        if wrong.is_empty() {
            return Ok(SchemesConfirmation { confirmed, notes });
        }
        bail!(
            "Project {key} (id: {}) was created, but does not use every scheme asked for: {}. \
             {check} `jira project delete {key}` (MCP: `jira_project_delete`) moves it to the \
             trash.",
            created.id,
            wrong.join("; ")
        )
    }

    /// Fails when Jira says that `plan`'s key or name cannot be used, by
    /// reading only. For a dry run: Jira itself refuses the create. Whether
    /// the caller may create projects, and whether the site has the type and
    /// template, are not checked.
    ///
    /// # Errors
    ///
    /// When the key or name is refused, or a check cannot be made.
    pub(crate) async fn check_project_create(&self, plan: &ProjectCreatePlan) -> Result<()> {
        let mut refusals = Vec::new();
        let url = self.jira_api_url(&format!(
            "projectvalidate/key?key={}",
            query_value(&plan.key)
        ));
        let found: KeyErrors = Self::parse_json(
            Self::ensure_success(self.get_json(&url).await?).await?,
            "Failed to parse the project key check",
        )
        .await?;
        refusals.extend(found.messages);
        refusals.extend(found.errors.into_values());

        refusals.extend(self.project_name_refusal(&plan.name).await?);
        if refusals.is_empty() {
            return Ok(());
        }
        bail!(
            "Creating project {} would be refused: {}",
            plan.key,
            refusals.join(" ")
        )
    }

    /// Why Jira would refuse `name` for a new project, when it would.
    async fn project_name_refusal(&self, name: &str) -> Result<Option<String>> {
        let units = name.encode_utf16().count();
        if !NAME_UNITS.contains(&units) {
            return Ok(Some(format!(
                "The name is {units} characters long; Jira takes {} to {}.",
                NAME_UNITS.start(),
                NAME_UNITS.end()
            )));
        }
        // Answers with the name itself when it is free, and with another one,
        // or 404 when it can make none, when it is taken.
        let url = self.jira_api_url(&format!(
            "projectvalidate/validProjectName?name={}",
            query_value(name)
        ));
        let response = self.get_json(&url).await?;
        let free = if response.status().as_u16() == 404 {
            false
        } else {
            // The name comes back as plain text, although it is labelled JSON.
            let body = Self::ensure_success(response)
                .await?
                .text()
                .await
                .context("Failed to read the project name check")?;
            let same = |other: &str| other.trim().to_lowercase() == name.trim().to_lowercase();
            same(&body) || serde_json::from_str::<String>(&body).is_ok_and(|text| same(&text))
        };
        Ok((!free).then(|| format!("A project named {name:?} already exists.")))
    }

    /// Creates the project of `plan` (`POST /rest/api/3/project`).
    ///
    /// # Errors
    ///
    /// When the create fails.
    pub(crate) async fn send_project_create(
        &self,
        plan: &ProjectCreatePlan,
    ) -> Result<JiraCreatedProject> {
        let url = self.jira_api_url("project");
        let key = &plan.key;
        let create = Create::new(
            format!("Project {key} may have been created"),
            format!("with `jira project read {key}` (MCP: `jira_project_read`)"),
        );
        let response = self.post_create(&url, &plan.body, &create).await?;
        let response = Self::ensure_created(response, &create).await?;
        let entry: CreatedEntry =
            Self::parse_created(response, "Failed to parse project create response", &create)
                .await?;
        Ok(JiraCreatedProject {
            id: entry.id.to_string(),
            key: entry.key,
        })
    }

    /// Reads `project` and builds the request that would make `edit`'s changes
    /// to it, looking a new lead up.
    ///
    /// # Errors
    ///
    /// When there is nothing to change, a value is refused, or the project or
    /// lead cannot be read.
    pub(crate) async fn plan_project_update(
        &self,
        project: &str,
        edit: &JiraProjectEdit<'_>,
    ) -> Result<ProjectUpdatePlan> {
        self.require_cloud_project_admin("Updating a project")?;
        require_project(project)?;
        if *edit == JiraProjectEdit::default() {
            bail!("Nothing to update: give a name, description, URL, lead or assignee type");
        }
        if let Some(name) = edit.name {
            require_name(name)?;
        }
        let url = self.project_url(project)?;
        let current = self.get_project(project).await?;
        let mut body = serde_json::Map::new();
        if let Some(name) = edit.name {
            body.insert("name".to_string(), name.into());
        }
        if let Some(description) = edit.description {
            body.insert("description".to_string(), description.into());
        }
        if let Some(link) = edit.url {
            body.insert("url".to_string(), link.into());
        }
        if let Some(who) = edit.lead {
            let lead = self.resolve_project_lead(who).await?;
            body.insert("leadAccountId".to_string(), lead.into());
        }
        if let Some(assignee_type) = edit.assignee_type {
            body.insert("assigneeType".to_string(), assignee_type.as_str().into());
        }
        Ok(ProjectUpdatePlan {
            key: current.key,
            name: current.name,
            path: self.path_of(&url),
            body: body.into(),
        })
    }

    /// Sends the `PUT` of `plan`.
    ///
    /// # Errors
    ///
    /// When the update fails, or its answer does not show a new lead.
    pub(crate) async fn send_project_update(&self, plan: &ProjectUpdatePlan) -> Result<()> {
        let url = format!("{}{}", self.instance_url(), plan.path);
        let response = Self::ensure_success(self.put_json(&url, &plan.body).await?).await?;
        if let Some(wanted) = plan.body.get("leadAccountId").and_then(|v| v.as_str()) {
            let key = &plan.key;
            let unshown = || {
                anyhow!(
                    "Jira answered the update of project {key} with success, but its answer does \
                     not show the new lead; the rest may have been saved. Check with `jira \
                     project read {key}` (MCP: `jira_project_read`)"
                )
            };
            let saved: UpdatedEntry = response.json().await.map_err(|_| unshown())?;
            if saved.lead.and_then(|lead| lead.account_id).as_deref() != Some(wanted) {
                return Err(unshown());
            }
        }
        Ok(())
    }

    /// Reads the project `project` names, by key or ID, wherever it is: in
    /// use, in the trash or archived. Only a project whose own key (in any
    /// case) or ID is `project` is taken, never whatever else the search
    /// answers with. `nothing_done` ends the message for one that is not
    /// found.
    async fn find_project(&self, project: &str, nothing_done: &str) -> Result<FoundProject> {
        require_project(project)?;
        // A key starts with a letter, so digits are an ID.
        let by_id = project.bytes().all(|b| b.is_ascii_digit());
        let by = if by_id { "id" } else { "keys" };
        let url = self.jira_api_url(&format!(
            "project/search?{by}={}&status=live&status=archived&status=deleted\
             &expand=description,lead,insight",
            query_value(project)
        ));
        let page: SearchPage = Self::parse_json(
            Self::ensure_success(self.get_json(&url).await?).await?,
            "Failed to parse JIRA project search response",
        )
        .await?;
        let mut found = page.values.into_iter().filter(|entry| {
            if by_id {
                entry.id == project
            } else {
                entry.key.eq_ignore_ascii_case(project)
            }
        });
        match (found.next(), found.next()) {
            (Some(entry), None) => Ok(FoundProject::from(entry)),
            (None, _) => bail!(
                "Project {project} does not exist under that key or ID, or you cannot see it, so \
                 nothing was {nothing_done}"
            ),
            (Some(_), Some(_)) => bail!(
                "Jira found more than one project for {project}, so nothing was {nothing_done}"
            ),
        }
    }

    /// Reads `project` and builds the request that would delete it, for good
    /// when `permanent`, else into the trash.
    ///
    /// # Errors
    ///
    /// When the project is not found, is archived, or is already in the trash
    /// and the delete is not permanent.
    pub(crate) async fn plan_project_delete(
        &self,
        project: &str,
        permanent: bool,
    ) -> Result<ProjectDeletePlan> {
        self.require_cloud_project_admin("Deleting a project")?;
        let found = self.find_project(project, "deleted").await?;
        match found.state {
            ProjectState::Archived => bail!(
                "Project {} is archived, and Jira does not delete an archived project; restore it \
                 first with `jira project restore` (MCP: `jira_project_restore`). Nothing was \
                 deleted",
                found.key
            ),
            ProjectState::Trashed if !permanent => bail!(
                "Project {} is already in the trash, so nothing was changed. Delete it for good \
                 with `--permanent` (MCP: `permanent: true`), or bring it back with `jira project \
                 restore` (MCP: `jira_project_restore`)",
                found.key
            ),
            ProjectState::Trashed | ProjectState::Live => {}
        }
        let path = format!(
            "{}?enableUndo={}",
            self.jira_api_path(&format!(
                "project/{}",
                path_segment("project ID", &found.id)?
            )),
            !permanent
        );
        Ok(ProjectDeletePlan {
            project: found,
            permanent,
            path,
        })
    }

    /// Sends the `DELETE` of `plan`.
    ///
    /// # Errors
    ///
    /// When the delete fails. A failure that may have deleted the project all
    /// the same says so.
    pub(crate) async fn send_project_delete(&self, plan: &ProjectDeletePlan) -> Result<()> {
        let url = format!("{}{}", self.instance_url(), plan.path);
        let key = &plan.project.key;
        let delete = if plan.permanent {
            Create::new(
                format!("Project {key} may have been permanently deleted"),
                format!(
                    "with `jira project delete {key} --permanent --dry-run` (MCP: \
                     `jira_project_delete` with `permanent` and `dry_run`), which does not find \
                     a project that is gone"
                ),
            )
        } else {
            Create::new(
                format!("Project {key} may have been moved to the trash"),
                format!(
                    "with `jira project restore {key} --dry-run` (MCP: `jira_project_restore` \
                     with `dry_run`), which refuses a project that is not in the trash"
                ),
            )
        };
        let response = self
            .delete(&url)
            .await
            .map_err(|error| delete.send_failed(error))?;
        Self::ensure_created(response, &delete)
            .await
            .map_err(|error| {
                refused_for_permission(error, "delete the project", DELETE_PERMISSION)
            })?;
        Ok(())
    }

    /// Reads `project` and builds the request that would archive it.
    ///
    /// # Errors
    ///
    /// When the project is not found, is in the trash or is already archived.
    pub(crate) async fn plan_project_archive(&self, project: &str) -> Result<ProjectArchivePlan> {
        self.require_jira_cloud("Archiving a project", ServerDcGap::Archiving)?;
        let found = self.find_project(project, "archived").await?;
        match found.state {
            ProjectState::Live => {}
            ProjectState::Trashed => bail!(
                "Project {} is in the trash, so it cannot be archived; restore it first. Nothing \
                 was archived",
                found.key
            ),
            ProjectState::Archived => bail!(
                "Project {} is already archived, so nothing was changed",
                found.key
            ),
        }
        let path = self.jira_api_path(&format!(
            "project/{}/archive",
            path_segment("project ID", &found.id)?
        ));
        Ok(ProjectArchivePlan {
            project: found,
            path,
        })
    }

    /// Sends the `POST` of `plan`.
    ///
    /// # Errors
    ///
    /// When the archive fails. A failure that may have archived the project all
    /// the same says so.
    pub(crate) async fn send_project_archive(&self, plan: &ProjectArchivePlan) -> Result<()> {
        let url = format!("{}{}", self.instance_url(), plan.path);
        let key = &plan.project.key;
        let archive = Create::new(
            format!("Project {key} may have been archived"),
            format!(
                "with `jira project archive {key} --dry-run` (MCP: `jira_project_archive` with \
                 `dry_run`), which refuses a project that is already archived"
            ),
        );
        let response = self
            .post_json(&url, &serde_json::json!({}))
            .await
            .map_err(|error| archive.send_failed(error))?;
        Self::ensure_created(response, &archive)
            .await
            .map_err(|error| {
                refused_for_permission(error, "archive the project", ARCHIVE_PERMISSION)
            })?;
        Ok(())
    }

    /// Reads `project` and builds the request that would take it out of the
    /// trash or the archive.
    ///
    /// # Errors
    ///
    /// When the project is not found or is in neither.
    pub(crate) async fn plan_project_restore(&self, project: &str) -> Result<ProjectRestorePlan> {
        self.require_cloud_project_admin("Restoring a project")?;
        let found = self.find_project(project, "restored").await?;
        match found.state {
            ProjectState::Trashed | ProjectState::Archived => {}
            ProjectState::Live => bail!(
                "Project {} is not in the trash or archived, so there is nothing to restore",
                found.key
            ),
        }
        let path = self.jira_api_path(&format!(
            "project/{}/restore",
            path_segment("project ID", &found.id)?
        ));
        Ok(ProjectRestorePlan {
            project: found,
            path,
        })
    }

    /// Sends the `POST` of `plan`.
    ///
    /// # Errors
    ///
    /// When the restore fails. A failure that may have restored the project
    /// all the same says so.
    pub(crate) async fn send_project_restore(&self, plan: &ProjectRestorePlan) -> Result<()> {
        let url = format!("{}{}", self.instance_url(), plan.path);
        let key = &plan.project.key;
        let check = if plan.project.state == ProjectState::Archived {
            format!(
                "with `jira project restore {key} --dry-run` (MCP: `jira_project_restore` with \
                 `dry_run`), which refuses a project that has been restored"
            )
        } else {
            format!(
                "with `jira project read {key}` (MCP: `jira_project_read`), which finds it only \
                 once it is out of the trash"
            )
        };
        let restore = Create::new(format!("Project {key} may have been restored"), check);
        let response = self
            .post_json(&url, &serde_json::json!({}))
            .await
            .map_err(|error| restore.send_failed(error))?;
        Self::ensure_created(response, &restore)
            .await
            .map_err(|error| {
                refused_for_permission(error, "restore the project", RESTORE_PERMISSION)
            })?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod tests {
    use serde_json::{json, Value};
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::jira_scheme::tests::{mount_get, mount_schemes};
    use crate::test_support::writes_sent;

    const ME: &str = "123456:00000000-0000-0000-0000-00000000000a";

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
    }

    fn ok(body: &Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(body)
    }

    async fn mount_myself(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/myself"))
            .respond_with(ok(&json!({"accountId": ME, "displayName": "Alice"})))
            .mount(server)
            .await;
    }

    fn entry(extra: &Value) -> Value {
        let mut entry = json!({
            "id": "10005", "key": "NEW", "name": "New thing",
            "lead": {"accountId": ME}, "insight": {"totalIssueCount": 3},
        });
        for (name, value) in extra.as_object().unwrap() {
            entry[name] = value.clone();
        }
        entry
    }

    async fn mount_found(server: &MockServer, extra: Value) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/search"))
            .and(query_param("keys", "NEW"))
            .respond_with(ok(&json!({"values": [entry(&extra)]})))
            .mount(server)
            .await;
    }

    fn new_project() -> JiraNewProject<'static> {
        JiraNewProject {
            key: "NEW",
            name: "New thing",
            project_type: Some(JiraProjectType::Software),
            ..JiraNewProject::default()
        }
    }

    // ── create with existing schemes ─────────────────────────────────

    /// A source `PROJ` with every scheme, a create that answers with `NEW`
    /// (10005), and what `NEW` reads back as, with these optional schemes.
    pub(crate) async fn server_for_sharing(
        notification: Option<u64>,
        security: Option<u64>,
    ) -> MockServer {
        let server = MockServer::start().await;
        mount_myself(&server).await;
        // Mounted first, to win over the source's answer at the same path.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/config/fieldschemes/projects"))
            .and(query_param("projectId", "10005"))
            .respond_with(ok(&json!({
                "isLast": true, "values": [{"projectId": 10005, "schemeId": 800}]
            })))
            .mount(&server)
            .await;
        mount_schemes(&server).await;
        mount_get(
            &server,
            "/rest/api/3/project/NEW",
            ok(&json!({"id": "10005", "key": "NEW", "name": "New thing", "style": "classic"})),
        )
        .await;
        for (resource, id) in [
            ("permissionscheme", Some(900)),
            ("notificationscheme", notification),
            ("issuesecuritylevelscheme", security),
        ] {
            if let Some(id) = id {
                mount_get(
                    &server,
                    &format!("/rest/api/3/project/NEW/{resource}"),
                    ok(&json!({"id": id, "name": "Read back"})),
                )
                .await;
            }
        }
        Mock::given(method("POST"))
            .and(path("/rest/api/3/project"))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(json!({"id": 10005, "key": "NEW"})),
            )
            .mount(&server)
            .await;
        server
    }

    fn sharing_project() -> JiraNewProject<'static> {
        JiraNewProject {
            key: "NEW",
            name: "New thing",
            shared_with: Some("PROJ"),
            ..JiraNewProject::default()
        }
    }

    fn created() -> JiraCreatedProject {
        JiraCreatedProject {
            id: "10005".to_string(),
            key: "NEW".to_string(),
        }
    }

    #[tokio::test]
    async fn a_shared_create_names_every_scheme_of_the_source_and_takes_its_type() {
        let server = server_for_sharing(Some(901), Some(902)).await;
        let client = client(&server);
        let plan = client
            .plan_project_create(&sharing_project())
            .await
            .unwrap();
        assert_eq!(
            plan.body,
            json!({
                "key": "NEW", "name": "New thing", "leadAccountId": ME,
                "projectTypeKey": "software",
                "workflowScheme": 500, "issueTypeScheme": 600,
                "issueTypeScreenScheme": 700, "fieldScheme": 800,
                "permissionScheme": 900, "notificationScheme": 901,
                "issueSecurityScheme": 902,
            })
        );
        let sharing = plan.sharing.as_ref().unwrap();
        assert_eq!(sharing.heading(), "sharing schemes with PROJ (Project)");
        assert_eq!(sharing.lines()[0], "workflow scheme: 500 (PROJ workflows)");
        assert!(sharing.unsent_lines().is_empty());
        assert!(plan.not_checked().contains("takes these schemes"));
        assert!(!plan.not_checked().contains("template"));
        assert!(writes_sent(&server)
            .await
            .iter()
            .all(|sent| sent.ends_with("/workflowscheme/read")));

        let created = client.send_project_create(&plan).await.unwrap();
        let check = client
            .confirm_project_schemes(&plan, &created)
            .await
            .unwrap();
        assert!(check.confirmed);
        assert!(check.notes.is_empty(), "{:?}", check.notes);
    }

    #[tokio::test]
    async fn a_given_scheme_and_type_win_over_the_sources() {
        let server = server_for_sharing(Some(901), Some(902)).await;
        let new = JiraNewProject {
            project_type: Some(JiraProjectType::Business),
            schemes: JiraNewProjectSchemes {
                workflow: Some(501),
                notification: Some(11),
                ..JiraNewProjectSchemes::default()
            },
            ..sharing_project()
        };
        let plan = client(&server).plan_project_create(&new).await.unwrap();
        assert_eq!(plan.body["projectTypeKey"], "business");
        assert_eq!(plan.body["workflowScheme"], 501);
        assert_eq!(plan.body["notificationScheme"], 11);
        assert_eq!(plan.body["issueTypeScheme"], 600);
        let lines = plan.sharing.unwrap().lines();
        assert_eq!(lines[0], "workflow scheme: 501, as given");
    }

    #[tokio::test]
    async fn given_schemes_alone_read_no_project_and_may_keep_a_template() {
        let server = MockServer::start().await;
        mount_myself(&server).await;
        let new = JiraNewProject {
            template: Some("a:b"),
            schemes: JiraNewProjectSchemes {
                permission: Some(900),
                notification: Some(901),
                issue_security: Some(902),
                ..JiraNewProjectSchemes::default()
            },
            ..new_project()
        };
        let plan = client(&server).plan_project_create(&new).await.unwrap();
        assert_eq!(plan.body["permissionScheme"], 900);
        assert_eq!(plan.body["projectTemplateKey"], "a:b");
        assert_eq!(
            plan.sharing.as_ref().unwrap().heading(),
            "using existing schemes"
        );
        assert!(plan.not_checked().contains("type and template, and that"));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_template_or_blank_source_is_refused_before_any_request() {
        let server = MockServer::start().await;
        let client = client(&server);
        let shared = JiraNewProject {
            template: Some("a:b"),
            ..sharing_project()
        };
        let given = [
            JiraNewProjectSchemes {
                workflow: Some(1),
                ..JiraNewProjectSchemes::default()
            },
            JiraNewProjectSchemes {
                issue_type: Some(1),
                ..JiraNewProjectSchemes::default()
            },
            JiraNewProjectSchemes {
                issue_type_screen: Some(1),
                ..JiraNewProjectSchemes::default()
            },
            JiraNewProjectSchemes {
                field: Some(1),
                ..JiraNewProjectSchemes::default()
            },
        ]
        .map(|schemes| JiraNewProject {
            template: Some("a:b"),
            schemes,
            ..new_project()
        });
        for new in given.iter().chain([&shared]) {
            let err = client.plan_project_create(new).await.unwrap_err();
            assert!(err.to_string().contains("no project template"), "{err}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());

        mount_myself(&server).await;
        let blank = JiraNewProject {
            shared_with: Some("  "),
            ..sharing_project()
        };
        let err = client.plan_project_create(&blank).await.unwrap_err();
        assert!(err.to_string().contains("is blank"), "{err}");
    }

    #[tokio::test]
    async fn a_source_of_no_known_type_needs_one_given() {
        let server = MockServer::start().await;
        mount_myself(&server).await;
        // Mounted first, to win over the project `mount_schemes` serves.
        mount_get(
            &server,
            "/rest/api/3/project/PROJ",
            ok(&json!({"id": "10001", "key": "PROJ", "name": "Project", "style": "classic"})),
        )
        .await;
        mount_schemes(&server).await;
        let client = client(&server);
        let err = client
            .plan_project_create(&sharing_project())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("what type of project PROJ is"),
            "{err}"
        );

        let new = JiraNewProject {
            project_type: Some(JiraProjectType::Software),
            ..sharing_project()
        };
        client.plan_project_create(&new).await.unwrap();
    }

    #[tokio::test]
    async fn a_create_without_schemes_reads_nothing_back() {
        let server = MockServer::start().await;
        let plan = ProjectCreatePlan {
            key: "NEW".to_string(),
            name: "New thing".to_string(),
            path: String::new(),
            body: json!({}),
            sharing: None,
        };
        let check = client(&server)
            .confirm_project_schemes(&plan, &created())
            .await
            .unwrap();
        assert!(check.confirmed && check.notes.is_empty());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn what_the_source_does_not_have_is_left_out_and_said() {
        let server = MockServer::start().await;
        mount_myself(&server).await;
        // Jira's default workflow scheme, and no notification or security
        // scheme (an unmounted path answers 404).
        mount_get(
            &server,
            "/rest/api/3/workflowscheme/project",
            ok(&json!({"values": [{"workflowScheme": {"defaultWorkflow": "jira"}}]})),
        )
        .await;
        for resource in ["notificationscheme", "issuesecuritylevelscheme"] {
            mount_get(
                &server,
                &format!("/rest/api/3/project/PROJ/{resource}"),
                ResponseTemplate::new(404),
            )
            .await;
        }
        mount_schemes(&server).await;

        let plan = client(&server)
            .plan_project_create(&sharing_project())
            .await
            .unwrap();
        for absent in [
            "workflowScheme",
            "notificationScheme",
            "issueSecurityScheme",
        ] {
            assert!(plan.body.get(absent).is_none(), "{absent}");
        }
        assert_eq!(
            plan.sharing.unwrap().unsent_lines(),
            [
                "workflow scheme: Jira's default, which has no ID, so none is sent",
                "notification scheme: none is sent, as PROJ has none",
                "issue security scheme: none is sent, as PROJ has none",
            ]
        );
    }

    /// Creating without a scheme that could not be read would give the new
    /// project one of its own.
    #[tokio::test]
    async fn a_scheme_that_cannot_be_read_stops_the_create() {
        let server = MockServer::start().await;
        mount_myself(&server).await;
        mount_get(
            &server,
            "/rest/api/3/config/fieldschemes/projects",
            ResponseTemplate::new(404),
        )
        .await;
        mount_schemes(&server).await;
        let client = client(&server);
        let err = client
            .plan_project_create(&sharing_project())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("`--shared-with` (MCP: `shared_with`) is not supported on a site"),
            "{err}"
        );
        assert!(err.contains("the default field configuration"), "{err}");

        // Given by ID, it is not needed from the source.
        let new = JiraNewProject {
            schemes: JiraNewProjectSchemes {
                field: Some(1),
                ..JiraNewProjectSchemes::default()
            },
            ..sharing_project()
        };
        let plan = client.plan_project_create(&new).await.unwrap();
        assert_eq!(plan.body["fieldScheme"], 1);

        // A refused read is no absence.
        let server = MockServer::start().await;
        mount_myself(&server).await;
        mount_get(
            &server,
            "/rest/api/3/project/PROJ/issuesecuritylevelscheme",
            ResponseTemplate::new(403),
        )
        .await;
        mount_schemes(&server).await;
        let err = AtlassianClient::new(&server.uri(), "u@t.com", "tok")
            .unwrap()
            .plan_project_create(&sharing_project())
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").starts_with("Cannot share the schemes of PROJ"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn a_new_project_with_another_scheme_than_asked_for_is_an_error() {
        // Jira took another notification scheme, and dropped the security one.
        let server = server_for_sharing(Some(11), None).await;
        let client = client(&server);
        let plan = client
            .plan_project_create(&sharing_project())
            .await
            .unwrap();
        let err = client
            .confirm_project_schemes(&plan, &created())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("Project NEW (id: 10005) was created, but"),
            "{err}"
        );
        for said in [
            "the notification scheme asked for is 901, and Jira reports 11 (Read back)",
            "the issue security scheme asked for is 902, and Jira reports none",
            "`jira project delete NEW`",
        ] {
            assert!(err.contains(said), "{said}: {err}");
        }
    }

    #[tokio::test]
    async fn the_read_back_reports_what_it_cannot_confirm() {
        let server = server_for_sharing(Some(901), Some(902)).await;
        let client = client(&server);
        let plan = client
            .plan_project_create(&sharing_project())
            .await
            .unwrap();
        // Another project, which Jira cannot be read for.
        let unread = JiraCreatedProject {
            id: "10006".to_string(),
            key: "GONE".to_string(),
        };
        let check = client
            .confirm_project_schemes(&plan, &unread)
            .await
            .unwrap();
        assert!(!check.confirmed);
        let notes = check.notes;
        assert!(
            notes[0].starts_with("The schemes of GONE could not be read back"),
            "{notes:?}"
        );

        // Jira names no field scheme for it, which is no other scheme.
        server.reset().await;
        mount_myself(&server).await;
        mount_get(
            &server,
            "/rest/api/3/config/fieldschemes/projects",
            ResponseTemplate::new(404),
        )
        .await;
        mount_schemes(&server).await;
        mount_get(
            &server,
            "/rest/api/3/project/NEW",
            ok(&json!({"id": "10005", "key": "NEW", "name": "New thing"})),
        )
        .await;
        mount_get(
            &server,
            "/rest/api/3/project/NEW/permissionscheme",
            ok(&json!({"id": 900, "name": "Permissions"})),
        )
        .await;
        for (resource, id) in [
            ("notificationscheme", 901),
            ("issuesecuritylevelscheme", 902),
        ] {
            mount_get(
                &server,
                &format!("/rest/api/3/project/NEW/{resource}"),
                ok(&json!({"id": id})),
            )
            .await;
        }
        let check = client
            .confirm_project_schemes(&plan, &created())
            .await
            .unwrap();
        assert!(!check.confirmed);
        let notes = check.notes;
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].starts_with("Jira did not report the field scheme of NEW"),
            "{notes:?}"
        );
    }

    /// A source with Jira's default workflow scheme and no optional scheme:
    /// the new project must have the default too, and what Jira assigned of
    /// its own accord is said.
    #[tokio::test]
    async fn the_read_back_checks_what_was_not_sent() {
        let source = ProjectSchemesPlan {
            source: Some(("SRC".to_string(), "Source".to_string())),
            schemes: vec![
                (SchemeKind::Workflow, PlannedScheme::DefaultWorkflow),
                (SchemeKind::Notification, PlannedScheme::SourceHasNone),
                (SchemeKind::IssueSecurity, PlannedScheme::SourceHasNone),
            ],
        };
        let plan = ProjectCreatePlan {
            key: "NEW".to_string(),
            name: "New thing".to_string(),
            path: String::new(),
            body: json!({}),
            sharing: Some(source),
        };
        let server = server_for_sharing(Some(901), None).await;
        let err = client(&server)
            .confirm_project_schemes(&plan, &created())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(
                "the workflow scheme asked for is Jira's default, and Jira reports 500 (PROJ \
                 workflows)"
            ),
            "{err}"
        );

        let server = MockServer::start().await;
        mount_get(
            &server,
            "/rest/api/3/workflowscheme/project",
            ok(&json!({"values": [{"workflowScheme": {"defaultWorkflow": "jira"}}]})),
        )
        .await;
        mount_schemes(&server).await;
        mount_get(
            &server,
            "/rest/api/3/project/NEW",
            ok(&json!({"id": "10005", "key": "NEW", "name": "New thing"})),
        )
        .await;
        mount_get(
            &server,
            "/rest/api/3/project/NEW/permissionscheme",
            ok(&json!({"id": 900})),
        )
        .await;
        mount_get(
            &server,
            "/rest/api/3/project/NEW/notificationscheme",
            ok(&json!({"id": 11, "name": "Site default"})),
        )
        .await;
        let check = client(&server)
            .confirm_project_schemes(&plan, &created())
            .await
            .unwrap();
        assert!(check.confirmed);
        assert_eq!(
            check.notes,
            ["SRC has no notification scheme, but Jira gave NEW 11 (Site default)."]
        );
    }

    // ── create ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn a_create_is_led_by_the_caller_unless_told_otherwise() {
        let server = MockServer::start().await;
        mount_myself(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/project"))
            .and(body_json(json!({
                "key": "NEW", "name": "New thing", "leadAccountId": ME,
                "projectTypeKey": "software",
                "projectTemplateKey": "com.pyxis.greenhopper.jira:gh-simplified-basic",
                "description": "d", "url": "https://example.com", "assigneeType": "UNASSIGNED",
            })))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(json!({"id": 10005, "key": "NEW"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = client(&server);
        let new = JiraNewProject {
            template: Some("com.pyxis.greenhopper.jira:gh-simplified-basic"),
            description: Some("d"),
            url: Some("https://example.com"),
            assignee_type: Some(JiraProjectAssigneeType::Unassigned),
            ..new_project()
        };
        let plan = client.plan_project_create(&new).await.unwrap();
        assert_eq!(plan.path, "/rest/api/3/project");
        let created = client.send_project_create(&plan).await.unwrap();
        assert_eq!(
            created,
            JiraCreatedProject {
                id: "10005".to_string(),
                key: "NEW".to_string()
            }
        );
    }

    #[tokio::test]
    async fn a_create_is_refused_before_any_request_for_values_jira_cannot_take() {
        let server = MockServer::start().await;
        let client = client(&server);
        for (new, why) in [
            (
                JiraNewProject {
                    name: " ",
                    ..new_project()
                },
                "name is blank",
            ),
            (
                JiraNewProject {
                    key: "",
                    ..new_project()
                },
                "key is blank",
            ),
            (
                JiraNewProject {
                    project_type: None,
                    ..new_project()
                },
                "a type, a template",
            ),
            (
                JiraNewProject {
                    template: Some("scrum"),
                    ..new_project()
                },
                "not a project template key",
            ),
            (
                JiraNewProject {
                    lead: Some("alice"),
                    ..new_project()
                },
                "not an account ID or `me`",
            ),
        ] {
            let err = client.plan_project_create(&new).await.unwrap_err();
            assert!(err.to_string().contains(why), "{err}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_unknown_lead_is_refused() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let err = client(&server)
            .plan_project_create(&JiraNewProject {
                lead: Some(ME),
                ..new_project()
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Jira has no user"), "{err}");
    }

    #[tokio::test]
    async fn the_check_of_a_create_reports_a_taken_key_and_name() {
        let server = MockServer::start().await;
        mount_myself(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/projectvalidate/key"))
            .and(query_param("key", "NEW"))
            .respond_with(ok(&json!({
                "errorMessages": [],
                "errors": {"projectKey": "Project 'Old' uses this project key."}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/projectvalidate/validProjectName"))
            .and(query_param("name", "New thing"))
            .respond_with(ResponseTemplate::new(200).set_body_string("New thing 1"))
            .mount(&server)
            .await;
        let client = client(&server);
        let plan = client.plan_project_create(&new_project()).await.unwrap();
        let err = client.check_project_create(&plan).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Creating project NEW would be refused: Project 'Old' uses this project key. A \
             project named \"New thing\" already exists."
        );
    }

    #[tokio::test]
    async fn the_check_of_a_create_passes_a_free_key_and_name() {
        let server = MockServer::start().await;
        mount_myself(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/projectvalidate/key"))
            .respond_with(ok(&json!({"errorMessages": [], "errors": {}})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/projectvalidate/validProjectName"))
            .respond_with(ResponseTemplate::new(200).set_body_string("New thing"))
            .mount(&server)
            .await;
        let client = client(&server);
        let plan = client.plan_project_create(&new_project()).await.unwrap();
        client.check_project_create(&plan).await.unwrap();
    }

    #[tokio::test]
    async fn the_check_of_a_name_knows_its_lengths_and_quotes() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/projectvalidate/validProjectName"))
            .respond_with(ResponseTemplate::new(200).set_body_string("Say \"hi\""))
            .expect(1)
            .mount(&server)
            .await;
        let client = client(&server);
        assert_eq!(
            client.project_name_refusal("Say \"hi\"").await.unwrap(),
            None
        );
        for name in ["x".to_string(), "n".repeat(81)] {
            let refusal = client.project_name_refusal(&name).await.unwrap().unwrap();
            assert!(refusal.contains("Jira takes 2 to 80"), "{refusal}");
        }
    }

    #[tokio::test]
    async fn a_create_that_may_have_happened_says_so() {
        let server = MockServer::start().await;
        mount_myself(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/project"))
            .respond_with(ResponseTemplate::new(502))
            .expect(1)
            .mount(&server)
            .await;
        let client = client(&server);
        let plan = client.plan_project_create(&new_project()).await.unwrap();
        let err = client.send_project_create(&plan).await.unwrap_err();
        let said = err.to_string();
        assert!(
            said.starts_with("Project NEW may have been created"),
            "{said}"
        );
        assert!(said.contains("jira project read NEW"), "{said}");
    }

    // ── update ──────────────────────────────────────────────────────

    async fn mount_current(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/NEW"))
            .respond_with(ok(
                &json!({"id": "10005", "key": "NEW", "name": "New thing"}),
            ))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn an_update_sends_only_what_it_changes() {
        let server = MockServer::start().await;
        mount_current(&server).await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/project/NEW"))
            .and(body_json(
                json!({"name": "Renamed", "description": "", "url": ""}),
            ))
            .respond_with(ok(&json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let client = client(&server);
        let edit = JiraProjectEdit {
            name: Some("Renamed"),
            description: Some(""),
            url: Some(""),
            ..JiraProjectEdit::default()
        };
        let plan = client.plan_project_update("NEW", &edit).await.unwrap();
        assert_eq!(plan.name, "New thing");
        client.send_project_update(&plan).await.unwrap();
    }

    #[tokio::test]
    async fn an_update_of_the_lead_is_confirmed_by_the_answer() {
        for (answer, saved) in [
            (json!({"lead": {"accountId": ME}}), true),
            (json!({"lead": {"accountId": "someone-else"}}), false),
            (json!({}), false),
        ] {
            let server = MockServer::start().await;
            mount_current(&server).await;
            mount_myself(&server).await;
            Mock::given(method("PUT"))
                .and(path("/rest/api/3/project/NEW"))
                .and(body_json(json!({"leadAccountId": ME})))
                .respond_with(ok(&answer))
                .expect(1)
                .mount(&server)
                .await;
            let client = client(&server);
            let edit = JiraProjectEdit {
                lead: Some("me"),
                ..JiraProjectEdit::default()
            };
            let plan = client.plan_project_update("NEW", &edit).await.unwrap();
            let result = client.send_project_update(&plan).await;
            assert_eq!(result.is_ok(), saved, "{answer}");
            if let Err(err) = result {
                assert!(err.to_string().contains("does not show the new lead"));
            }
        }
    }

    #[tokio::test]
    async fn an_update_of_nothing_or_to_a_blank_name_sends_nothing() {
        let server = MockServer::start().await;
        let client = client(&server);
        for edit in [
            JiraProjectEdit::default(),
            JiraProjectEdit {
                name: Some(""),
                ..JiraProjectEdit::default()
            },
        ] {
            client.plan_project_update("NEW", &edit).await.unwrap_err();
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    // ── delete ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn a_delete_goes_to_the_trash_unless_permanent() {
        for (permanent, undo) in [(false, "true"), (true, "false")] {
            let server = MockServer::start().await;
            mount_found(&server, json!({})).await;
            Mock::given(method("DELETE"))
                .and(path("/rest/api/3/project/10005"))
                .and(query_param("enableUndo", undo))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;
            let client = client(&server);
            let plan = client.plan_project_delete("NEW", permanent).await.unwrap();
            assert_eq!(
                plan.path,
                format!("/rest/api/3/project/10005?enableUndo={undo}")
            );
            assert!(plan
                .consequences("`restore`")
                .starts_with("Jira counts 3 issues in it."));
            client.send_project_delete(&plan).await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_project_in_the_trash_is_deleted_only_permanently() {
        let server = MockServer::start().await;
        mount_found(&server, json!({"deleted": true})).await;
        let client = client(&server);
        let err = client.plan_project_delete("NEW", false).await.unwrap_err();
        assert!(err.to_string().contains("already in the trash"), "{err}");
        let plan = client.plan_project_delete("NEW", true).await.unwrap();
        assert_eq!(
            plan.action(),
            "permanently delete project NEW (New thing), which is in the trash"
        );
    }

    #[tokio::test]
    async fn an_archived_or_missing_project_is_not_deleted_and_a_missing_one_not_restored() {
        let server = MockServer::start().await;
        mount_found(&server, json!({"archived": true})).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/search"))
            .and(query_param("id", "999"))
            .respond_with(ok(&json!({"values": []})))
            .mount(&server)
            .await;
        let client = client(&server);
        for (project, why) in [("NEW", "is archived"), ("999", "does not exist")] {
            let delete = client.plan_project_delete(project, true).await.unwrap_err();
            assert!(delete.to_string().contains(why), "{delete}");
        }
        let missing = client.plan_project_restore("999").await.unwrap_err();
        assert!(missing.to_string().contains("does not exist"), "{missing}");
        let archived = client.plan_project_restore("NEW").await.unwrap();
        assert_eq!(archived.path, "/rest/api/3/project/10005/restore");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn only_a_live_project_is_archived() {
        for (state, why) in [
            (json!({"archived": true}), "already archived"),
            (json!({"deleted": true}), "in the trash"),
        ] {
            let server = MockServer::start().await;
            mount_found(&server, state).await;
            let err = client(&server)
                .plan_project_archive("NEW")
                .await
                .unwrap_err();
            assert!(err.to_string().contains(why), "{err}");
        }
    }

    #[tokio::test]
    async fn a_failed_archive_says_whether_it_may_have_happened() {
        for (status, said) in [
            (400, "400"),
            (404, "when you lack the Administer Jira permission"),
            (500, "may have been archived"),
        ] {
            let server = MockServer::start().await;
            mount_found(&server, json!({})).await;
            Mock::given(method("POST"))
                .and(path("/rest/api/3/project/10005/archive"))
                .respond_with(ResponseTemplate::new(status))
                .mount(&server)
                .await;
            let client = client(&server);
            let plan = client.plan_project_archive("NEW").await.unwrap();
            assert!(plan
                .consequences("`x`")
                .starts_with("Jira counts 3 issues in it. "));
            let err = format!(
                "{:#}",
                client.send_project_archive(&plan).await.unwrap_err()
            );
            assert!(err.contains(said), "{status}: {err}");
        }
    }

    #[tokio::test]
    async fn a_lost_restore_of_an_archived_project_says_how_to_check() {
        let server = MockServer::start().await;
        mount_found(&server, json!({"archived": true})).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/project/10005/restore"))
            .respond_with(ResponseTemplate::new(502))
            .mount(&server)
            .await;
        let client = client(&server);
        let plan = client.plan_project_restore("NEW").await.unwrap();
        let err = format!(
            "{:#}",
            client.send_project_restore(&plan).await.unwrap_err()
        );
        assert!(err.contains("jira project restore NEW --dry-run"), "{err}");
    }

    #[tokio::test]
    async fn a_blank_project_is_refused_before_any_request() {
        let server = MockServer::start().await;
        let client = client(&server);
        let edit = JiraProjectEdit {
            name: Some("x"),
            ..JiraProjectEdit::default()
        };
        for blank in ["", " ", "\t\n"] {
            for err in [
                client.plan_project_delete(blank, false).await.unwrap_err(),
                client.plan_project_delete(blank, true).await.unwrap_err(),
                client.plan_project_restore(blank).await.unwrap_err(),
                client.plan_project_update(blank, &edit).await.unwrap_err(),
            ] {
                assert!(err.to_string().contains("is blank"), "{blank:?}: {err}");
            }
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// A search Jira answers with another project than the one asked for,
    /// as it does when it ignores the filter.
    #[tokio::test]
    async fn a_project_other_than_the_one_asked_for_is_not_taken() {
        for extra in [json!({}), json!({"deleted": true})] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/rest/api/3/project/search"))
                .respond_with(ok(&json!({"values": [entry(&extra)]})))
                .mount(&server)
                .await;
            let client = client(&server);
            for asked in ["OLD", "NE", "999", "1000", "NEW,OTHER", " NEW"] {
                for err in [
                    client.plan_project_delete(asked, true).await.unwrap_err(),
                    client.plan_project_restore(asked).await.unwrap_err(),
                ] {
                    assert!(
                        err.to_string().contains("does not exist under that key"),
                        "{asked}: {err}"
                    );
                }
            }
            assert!(crate::test_support::writes_sent(&server).await.is_empty());
            // Its own key, in any case, and its ID are taken.
            for asked in ["NEW", "new", "10005"] {
                let plan = client.plan_project_delete(asked, true).await.unwrap();
                assert_eq!(plan.project.key, "NEW", "{asked}");
            }
        }
    }

    #[tokio::test]
    async fn the_read_before_a_delete_lists_the_trash_and_the_archive() {
        let server = MockServer::start().await;
        mount_found(&server, json!({})).await;
        client(&server)
            .plan_project_delete("NEW", false)
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        let mut statuses: Vec<String> = requests[0]
            .url
            .query_pairs()
            .filter(|(name, _)| name == "status")
            .map(|(_, value)| value.into_owned())
            .collect();
        statuses.sort();
        assert_eq!(statuses, ["archived", "deleted", "live"]);
    }

    #[tokio::test]
    async fn a_delete_or_restore_with_no_response_says_it_may_have_happened() {
        for (trashed, permanent, outcome) in [
            (
                false,
                Some(false),
                "Project NEW may have been moved to the trash",
            ),
            (
                false,
                Some(true),
                "Project NEW may have been permanently deleted",
            ),
            (true, None, "Project NEW may have been restored"),
        ] {
            let server = MockServer::start().await;
            mount_found(&server, json!({"deleted": trashed})).await;
            let verb = if permanent.is_some() {
                "DELETE"
            } else {
                "POST"
            };
            Mock::given(method(verb))
                .respond_with_err(|_: &wiremock::Request| {
                    std::io::Error::from(std::io::ErrorKind::ConnectionReset)
                })
                .expect(1)
                .mount(&server)
                .await;
            let client = client(&server);
            let err = if let Some(permanent) = permanent {
                let plan = client.plan_project_delete("NEW", permanent).await.unwrap();
                client.send_project_delete(&plan).await.unwrap_err()
            } else {
                let plan = client.plan_project_restore("NEW").await.unwrap();
                client.send_project_restore(&plan).await.unwrap_err()
            };
            let said = err.to_string();
            assert!(
                said.starts_with(&format!(
                    "{outcome}: the request was sent, but no response came back"
                )),
                "{said}"
            );
        }
    }

    #[tokio::test]
    async fn a_restore_answered_with_a_server_error_says_how_to_check() {
        for status in [500, 502, 504] {
            let server = MockServer::start().await;
            mount_found(&server, json!({"deleted": true})).await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
            let client = client(&server);
            let plan = client.plan_project_restore("NEW").await.unwrap();
            let said = client
                .send_project_restore(&plan)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                said.starts_with("Project NEW may have been restored"),
                "{said}"
            );
            assert!(said.contains("jira project read NEW"), "{said}");
        }
    }

    #[tokio::test]
    async fn a_404_for_a_restore_names_both_permissions() {
        let server = MockServer::start().await;
        mount_found(&server, json!({"deleted": true})).await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let client = client(&server);
        let plan = client.plan_project_restore("NEW").await.unwrap();
        let said = format!(
            "{:#}",
            client.send_project_restore(&plan).await.unwrap_err()
        );
        assert!(said.contains("Administer Jira"), "{said}");
        assert!(said.contains("team-managed"), "{said}");
        assert!(said.contains("Administer Projects"), "{said}");
    }

    #[tokio::test]
    async fn a_delete_that_may_have_happened_says_so() {
        for (permanent, outcome) in [
            (false, "Project NEW may have been moved to the trash"),
            (true, "Project NEW may have been permanently deleted"),
        ] {
            let server = MockServer::start().await;
            mount_found(&server, json!({})).await;
            Mock::given(method("DELETE"))
                .respond_with(ResponseTemplate::new(504))
                .expect(1)
                .mount(&server)
                .await;
            let client = client(&server);
            let plan = client.plan_project_delete("NEW", permanent).await.unwrap();
            let err = client.send_project_delete(&plan).await.unwrap_err();
            assert!(err.to_string().starts_with(outcome), "{err}");
        }
    }

    #[tokio::test]
    async fn a_404_for_a_project_just_read_mentions_the_permission() {
        let server = MockServer::start().await;
        mount_found(&server, json!({})).await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let client = client(&server);
        let plan = client.plan_project_delete("NEW", false).await.unwrap();
        let err = client.send_project_delete(&plan).await.unwrap_err();
        assert!(err.to_string().contains("Administer Jira"), "{err}");
    }

    #[tokio::test]
    async fn a_recheck_names_what_changed() {
        let server = MockServer::start().await;
        mount_found(&server, json!({})).await;
        let client = client(&server);
        let asked = client.plan_project_delete("NEW", false).await.unwrap();
        asked.recheck(Ok(asked.clone())).unwrap();
        let mut now = asked.clone();
        now.project.name = "Other".to_string();
        now.project.state = ProjectState::Archived;
        // The count is Jira's own, and does not stop a delete.
        now.project.issues = Some(9);
        let err = asked.recheck(Ok(now)).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Nothing was deleted: the name, state of project NEW changed"),
            "{err}"
        );
        for (label, change) in [
            (
                "ID",
                (|project| project.id = "10006".to_string()) as fn(&mut FoundProject),
            ),
            ("key", |project| project.key = "OTHER".to_string()),
            ("name", |project| project.name = "Other".to_string()),
            ("description", |project| {
                project.description = Some("d".to_string());
            }),
            ("lead", |project| project.lead = None),
            ("state", |project| project.state = ProjectState::Trashed),
        ] {
            let mut now = asked.clone();
            change(&mut now.project);
            let err = asked.recheck(Ok(now)).unwrap_err().to_string();
            assert!(
                err.starts_with(&format!("Nothing was deleted: the {label} of project NEW")),
                "{label}: {err}"
            );
        }
        let err = asked.recheck(Err(anyhow!("gone"))).unwrap_err();
        assert_eq!(err.to_string(), UNREAD_AFTER_ANSWER);
    }

    // ── restore ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn a_restore_takes_a_project_out_of_the_trash() {
        let server = MockServer::start().await;
        mount_found(&server, json!({"deleted": true})).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/project/10005/restore"))
            .respond_with(ok(&json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let client = client(&server);
        let plan = client.plan_project_restore("NEW").await.unwrap();
        assert_eq!(plan.path, "/rest/api/3/project/10005/restore");
        client.send_project_restore(&plan).await.unwrap();
    }

    #[tokio::test]
    async fn a_live_project_has_nothing_to_restore() {
        let server = MockServer::start().await;
        mount_found(&server, json!({})).await;
        let err = client(&server)
            .plan_project_restore("NEW")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("nothing to restore"), "{err}");
    }

    #[tokio::test]
    async fn server_and_data_center_are_refused_before_any_request() {
        let server = MockServer::start().await;
        let client = AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        let edit = JiraProjectEdit {
            name: Some("x"),
            ..JiraProjectEdit::default()
        };
        for err in [
            client
                .plan_project_create(&new_project())
                .await
                .unwrap_err(),
            client.plan_project_update("NEW", &edit).await.unwrap_err(),
            client.plan_project_delete("NEW", false).await.unwrap_err(),
            client.plan_project_restore("NEW").await.unwrap_err(),
        ] {
            assert!(
                err.to_string().contains("not supported on Jira Server"),
                "{err}"
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
