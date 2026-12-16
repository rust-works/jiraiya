//! Writing Jira Cloud screens, their tabs and the fields on them
//! (rust-works/jiraiya#958):
//! - `POST /rest/api/3/screens`, `PUT` and `DELETE /screens/{screenId}`
//!   (experimental in Atlassian's document)
//! - `POST /screens/{screenId}/tabs`, `PUT` and `DELETE …/tabs/{tabId}`,
//!   `POST …/tabs/{tabId}/move/{pos}`
//! - `POST …/tabs/{tabId}/fields`, `DELETE …/fields/{id}`,
//!   `POST …/fields/{id}/move`
//! - `GET /screens/{screenId}/availableFields`
//!
//! A screen is copied by reading it and making the copy with these calls: Jira
//! has no call that copies one (see `copy`, rust-works/jiraiya#987).
//!
//! Every write is a `ScreenChange`, which
//! `AtlassianClient::plan_screen_change` reads the site for and turns into a
//! `ScreenWrite`: the request, what it reaches, replaces or removes, and
//! whether it is to be confirmed. The CLI and MCP layers show that and then
//! send it, so a dry run, a confirmation and the write itself describe the
//! same thing. Screen schemes and issue type screen schemes are planned in
//! [`super::jira_screen_scheme_write`]; what each reaches is read in
//! [`super::jira_screen_reach`].
//!
//! What Jira does, as seen on a live site:
//! - A new screen has one tab, and nothing uses it.
//! - A screen's only tab can be deleted, which leaves the screen with none.
//!
//! Server and Data Center are not supported: every change is refused for a
//! personal access token before anything is sent. So are the screens of
//! team-managed projects, which these APIs do not change.

use std::collections::BTreeSet;

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_scheme::needs_administer_jira;
use crate::atlassian::jira_screen_reach::{Reach, DEFAULT_ID};
use crate::atlassian::jira_types::string_or_number;
use crate::atlassian::request_url::path_segment;
use crate::atlassian::unconfirmed_create::Create;

mod copy;
pub(crate) use copy::{ScreenCopied, ScreenCopyPlan};

/// Where a field goes within its tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FieldPlacement {
    /// To the top.
    First,
    /// To the bottom.
    Last,
    /// One place up.
    Earlier,
    /// One place down.
    Later,
    /// Directly after this field of the same tab.
    After(String),
}

/// What a screen scheme shows for one of the create, edit and view operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenSlot {
    /// This screen.
    Screen(u64),
    /// No screen of its own, so the scheme's default screen.
    Default,
}

/// A write to a screen, a tab, a screen scheme or an issue type screen scheme.
/// Screens and schemes are named by ID, tabs by ID or name, fields and issue
/// types by ID, projects by key or ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ScreenChange {
    /// Creates a screen.
    CreateScreen {
        name: String,
        description: Option<String>,
    },
    /// Replaces a screen's name or description.
    UpdateScreen {
        screen: u64,
        name: Option<String>,
        description: Option<String>,
    },
    /// Deletes a screen.
    DeleteScreen { screen: u64 },
    /// Adds a tab to a screen.
    AddTab { screen: u64, name: String },
    /// Renames a tab.
    RenameTab {
        screen: u64,
        tab: String,
        name: String,
    },
    /// Deletes a tab and takes its fields off the screen.
    DeleteTab { screen: u64, tab: String },
    /// Moves a tab to a position, 0 being the first.
    MoveTab {
        screen: u64,
        tab: String,
        position: u32,
    },
    /// Puts a field on a tab; the tab may be left out for a screen with one.
    AddField {
        screen: u64,
        tab: Option<String>,
        field: String,
    },
    /// Takes a field off a screen.
    RemoveField {
        screen: u64,
        tab: Option<String>,
        field: String,
    },
    /// Moves a field within its tab.
    MoveField {
        screen: u64,
        tab: Option<String>,
        field: String,
        to: FieldPlacement,
    },
    /// Creates a screen scheme.
    CreateScreenScheme {
        name: String,
        description: Option<String>,
        default: u64,
        create: Option<u64>,
        edit: Option<u64>,
        view: Option<u64>,
    },
    /// Replaces a screen scheme's name, description or screens.
    UpdateScreenScheme {
        scheme: u64,
        name: Option<String>,
        description: Option<String>,
        default: Option<u64>,
        create: Option<ScreenSlot>,
        edit: Option<ScreenSlot>,
        view: Option<ScreenSlot>,
    },
    /// Deletes a screen scheme.
    DeleteScreenScheme { scheme: u64 },
    /// Creates an issue type screen scheme.
    CreateIssueTypeScreenScheme {
        name: String,
        description: Option<String>,
        /// The screen scheme of every issue type not mapped.
        default: u64,
        /// Issue type ID and its screen scheme.
        mappings: Vec<(String, u64)>,
    },
    /// Replaces an issue type screen scheme's name or description.
    UpdateIssueTypeScreenScheme {
        scheme: u64,
        name: Option<String>,
        description: Option<String>,
    },
    /// Changes the screen scheme of the issue types not mapped.
    SetDefaultScreenScheme { scheme: u64, screen_scheme: u64 },
    /// Gives issue types screen schemes of their own.
    MapIssueTypes {
        scheme: u64,
        mappings: Vec<(String, u64)>,
    },
    /// Takes the screen schemes of issue types away, leaving them the default.
    UnmapIssueTypes {
        scheme: u64,
        issue_types: Vec<String>,
    },
    /// Deletes an issue type screen scheme.
    DeleteIssueTypeScreenScheme { scheme: u64 },
    /// Gives a project an issue type screen scheme.
    AssignIssueTypeScreenScheme { scheme: u64, project: String },
}

/// A write that has been checked and not sent.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ScreenWrite {
    /// `POST`, `PUT` or `DELETE`.
    pub(crate) method: &'static str,
    /// The path it is sent to.
    pub(crate) path: String,
    /// The body it sends.
    pub(crate) body: Option<Value>,
    /// What it does, such as `delete screen 10001 "Bug"`.
    pub(crate) action: String,
    /// What says it was done.
    pub(crate) done: String,
    /// What it reaches, replaces or removes: shown before it is sent.
    pub(crate) notes: Vec<String>,
    /// Whether it replaces or removes configuration, or reaches more than
    /// naming one thing can have meant, and so is to be confirmed.
    pub(crate) confirm: bool,
    /// For a `POST` that makes something: what may have happened if its
    /// answer is lost, and how to check.
    create: Option<(String, String)>,
    /// Whether the answer of that `POST` names what was made. A field put on a
    /// screen keeps its own ID, which the caller gave.
    new_id: bool,
}

impl ScreenWrite {
    /// A write of `body` to `path` that needs no confirmation.
    pub(crate) fn new(
        method: &'static str,
        path: String,
        body: Option<Value>,
        action: String,
        done: String,
    ) -> Self {
        Self {
            method,
            path,
            body,
            action,
            done,
            notes: Vec::new(),
            confirm: false,
            create: None,
            new_id: false,
        }
    }

    /// Marks it as replacing or removing configuration.
    pub(crate) fn confirmed(mut self) -> Self {
        self.confirm = true;
        self
    }

    /// Adds a note.
    pub(crate) fn note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    /// Adds what `reach` says, and asks for confirmation where it is broad.
    pub(crate) fn reaching(mut self, reach: &Reach) -> Self {
        self.notes.extend(reach.notes());
        self.confirm |= reach.is_broad();
        self
    }

    /// Says what may have happened if the answer of this `POST` is lost.
    pub(crate) fn creating(mut self, outcome: String, check: String) -> Self {
        self.create = Some((outcome, check));
        self.new_id = true;
        self
    }
}

/// What a write answered with.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct ScreenWritten {
    /// The ID of the screen, tab or scheme created.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<String>,
}

/// A field that can be added to a screen, or is on one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JiraScreenableField {
    /// Field ID, such as `duedate` or `customfield_10001`.
    pub id: String,
    /// Field name.
    #[serde(default)]
    pub name: String,
}

#[derive(Deserialize)]
struct ScreenWire {
    id: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    scope: Option<Value>,
}

/// A company-managed screen.
struct Screen {
    id: u64,
    name: String,
    description: Option<String>,
}

impl Screen {
    /// `screen 10001 "Bug"`.
    fn named(&self) -> String {
        format!("screen {} {:?}", self.id, self.name)
    }

    /// Its path under the API.
    fn path(&self) -> String {
        format!("/rest/api/3/screens/{}", self.id)
    }

    /// What is said of it before any change: that others may use it.
    fn notes(&self) -> Vec<String> {
        let mut notes = vec![
            "It is a global screen: any company-managed project's schemes and workflows can use \
             it."
            .to_string(),
        ];
        if self.id == DEFAULT_ID {
            notes.push(
                "It is the site's Default Screen, which the default screen scheme shows in every \
                 project that was given no screens of its own."
                    .to_string(),
            );
        }
        notes
    }
}

#[derive(Debug, Clone, Deserialize)]
struct Tab {
    id: u64,
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct CreatedWire {
    #[serde(default, deserialize_with = "string_or_number")]
    id: Option<String>,
}

/// `name`, trimmed, unless it is empty.
pub(crate) fn required_name(what: &str, name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        bail!("The {what} name must not be empty.");
    }
    Ok(name.to_string())
}

/// The body of an update of a name or description, with what it replaces.
pub(crate) fn renaming(
    name: Option<&str>,
    description: Option<&str>,
    old_name: &str,
    old_description: Option<&str>,
) -> Result<(Map<String, Value>, Vec<String>)> {
    let mut body = Map::new();
    let mut notes = Vec::new();
    if let Some(name) = name {
        let name = required_name("new", name)?;
        notes.push(format!("Its name {old_name:?} becomes {name:?}."));
        body.insert("name".into(), Value::String(name));
    }
    if let Some(description) = description {
        notes.push(format!(
            "Its description {:?} becomes {description:?}.",
            old_description.unwrap_or_default()
        ));
        body.insert("description".into(), Value::String(description.into()));
    }
    Ok((body, notes))
}

/// A body with `name`, and `description` when there is one.
pub(crate) fn named_body(name: &str, description: Option<&str>) -> Map<String, Value> {
    let mut body = Map::new();
    body.insert("name".into(), Value::String(name.into()));
    if let Some(description) = description {
        body.insert("description".into(), Value::String(description.into()));
    }
    body
}

/// The tab of `tabs` that `wanted` names, by ID or by name ignoring case.
fn find_tab<'a>(screen: &Screen, tabs: &'a [Tab], wanted: &str) -> Result<&'a Tab> {
    let wanted = wanted.trim();
    if let Ok(id) = wanted.parse::<u64>() {
        if let Some(tab) = tabs.iter().find(|t| t.id == id) {
            return Ok(tab);
        }
    }
    let lower = wanted.to_lowercase();
    let matching: Vec<&Tab> = tabs
        .iter()
        .filter(|t| t.name.to_lowercase() == lower)
        .collect();
    match matching.as_slice() {
        [tab] => Ok(tab),
        [] => Err(anyhow!(
            "Tab {wanted:?} was not found on {}. Its tabs: {}",
            screen.named(),
            tab_list(tabs)
        )),
        _ => Err(anyhow!(
            "{} has several tabs named {wanted:?}; name one by ID: {}",
            screen.named(),
            tab_list(tabs)
        )),
    }
}

/// `"Name" (ID)` of each tab.
fn tab_list(tabs: &[Tab]) -> String {
    tabs.iter()
        .map(|t| format!("{:?} ({})", t.name, t.id))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Each field's `name (id)`.
fn field_list(fields: &[JiraScreenableField]) -> String {
    fields
        .iter()
        .map(|f| format!("{} ({})", f.name, f.id))
        .collect::<Vec<_>>()
        .join(", ")
}

impl AtlassianClient {
    /// Refuses a change for a site that does not serve these endpoints.
    pub(crate) fn require_screen_cloud(&self) -> Result<()> {
        self.require_jira_cloud("Changing Jira screens", ServerDcGap::CloudOnly)
    }

    /// Screen `id`, which must be one these APIs change.
    async fn writable_screen(&self, id: u64) -> Result<Screen> {
        let screens: Vec<ScreenWire> = self
            .get_whole_listing(&format!("/rest/api/3/screens?id={id}"))
            .await
            .map_err(needs_administer_jira)?;
        let screen = screens
            .into_iter()
            .find(|s| s.id == id)
            .ok_or_else(|| anyhow!("Screen {id} was not found."))?;
        if screen.scope.is_some() {
            bail!(
                "Screen {id} {:?} belongs to a team-managed project or template, and Jira's API \
                 changes only the screens of company-managed projects.",
                screen.name
            );
        }
        Ok(Screen {
            id,
            name: screen.name,
            description: screen.description,
        })
    }

    /// The names of the screens `ids`, every one of which must exist and be a
    /// company-managed one.
    pub(crate) async fn company_screen_names(
        &self,
        ids: &BTreeSet<u64>,
    ) -> Result<std::collections::BTreeMap<u64, String>> {
        let mut names = std::collections::BTreeMap::new();
        for id in ids {
            let screen = self.writable_screen(*id).await?;
            names.insert(*id, screen.name);
        }
        Ok(names)
    }

    async fn screen_tabs(&self, screen: &Screen) -> Result<Vec<Tab>> {
        self.get_scheme_json(&format!("{}/tabs", screen.path()))
            .await
            .map_err(needs_administer_jira)
    }

    async fn tab_fields(&self, screen: &Screen, tab: &Tab) -> Result<Vec<JiraScreenableField>> {
        self.get_scheme_json(&format!("{}/tabs/{}/fields", screen.path(), tab.id))
            .await
    }

    /// The fields that can be added to screen `screen`: those Jira allows on a
    /// screen that are not on it.
    pub async fn get_jira_screen_available_fields(
        &self,
        screen: u64,
    ) -> Result<Vec<JiraScreenableField>> {
        self.require_jira_cloud("Reading a Jira screen", ServerDcGap::CloudOnly)?;
        self.get_scheme_json(&format!("/rest/api/3/screens/{screen}/availableFields"))
            .await
            .map_err(needs_administer_jira)
    }

    /// The tab that holds `field`, among the one `tab` names or all of them,
    /// with that tab's fields.
    async fn tab_holding(
        &self,
        screen: &Screen,
        tab: Option<&str>,
        field: &str,
    ) -> Result<(Tab, Vec<JiraScreenableField>)> {
        let tabs = self.screen_tabs(screen).await?;
        let wanted: Vec<Tab> = match tab {
            Some(tab) => vec![find_tab(screen, &tabs, tab)?.clone()],
            None => tabs,
        };
        for tab in wanted {
            let fields = self.tab_fields(screen, &tab).await?;
            if fields.iter().any(|f| f.id == field) {
                return Ok((tab, fields));
            }
        }
        bail!(
            "Field {field} is not on {}{}.",
            screen.named(),
            tab.map(|t| format!(", tab {t:?}")).unwrap_or_default()
        )
    }

    /// Reads what `change` touches, refuses what Jira would refuse or misread,
    /// and returns the write to send.
    ///
    /// # Errors
    ///
    /// When what it names cannot be read, or the change cannot be made.
    pub(crate) async fn plan_screen_change(&self, change: &ScreenChange) -> Result<ScreenWrite> {
        self.require_screen_cloud()?;
        match change {
            ScreenChange::CreateScreen { name, description } => {
                let name = required_name("screen", name)?;
                let body = named_body(&name, description.as_deref());
                Ok(ScreenWrite::new(
                    "POST",
                    "/rest/api/3/screens".to_string(),
                    Some(Value::Object(body)),
                    format!("create screen {name:?}"),
                    format!("Created screen {name:?}"),
                )
                .note(
                    "It gets one tab. No project uses it until a screen scheme or a workflow \
                     does.",
                )
                .creating(
                    format!("The screen {name:?} may have been created"),
                    format!("`jira screen list --query` for {name:?}"),
                ))
            }
            ScreenChange::UpdateScreen {
                screen,
                name,
                description,
            } => {
                let screen = self.writable_screen(*screen).await?;
                let (body, changes) = renaming(
                    name.as_deref(),
                    description.as_deref(),
                    &screen.name,
                    screen.description.as_deref(),
                )?;
                if body.is_empty() {
                    bail!("Give a new name or description.");
                }
                let reach = self.screen_reach(screen.id).await;
                let mut write = ScreenWrite::new(
                    "PUT",
                    screen.path(),
                    Some(Value::Object(body)),
                    format!("change {}", screen.named()),
                    format!("Changed {}", screen.named()),
                )
                .confirmed();
                write.notes.extend(changes);
                write.notes.extend(screen.notes());
                Ok(write.reaching(&reach))
            }
            ScreenChange::DeleteScreen { screen } => self.plan_screen_delete(*screen).await,
            ScreenChange::AddTab { screen, name } => {
                let name = required_name("tab", name)?;
                let screen = self.writable_screen(*screen).await?;
                let tabs = self.screen_tabs(&screen).await?;
                if tabs.iter().any(|t| t.name.eq_ignore_ascii_case(&name)) {
                    bail!("{} already has a tab named {name:?}.", screen.named());
                }
                let reach = self.screen_reach(screen.id).await;
                let action = format!("add tab {name:?} to {}", screen.named());
                let mut write = ScreenWrite::new(
                    "POST",
                    format!("{}/tabs", screen.path()),
                    Some(json!({ "name": name })),
                    action,
                    format!("Added tab {name:?} to {}", screen.named()),
                )
                .creating(
                    format!("The tab {name:?} may have been added"),
                    format!("`jira screen show {}`", screen.id),
                );
                write.notes.extend(screen.notes());
                write.confirm = screen.id == DEFAULT_ID;
                Ok(write.reaching(&reach))
            }
            ScreenChange::RenameTab { screen, tab, name } => {
                let name = required_name("tab", name)?;
                let screen = self.writable_screen(*screen).await?;
                let tabs = self.screen_tabs(&screen).await?;
                let tab = find_tab(&screen, &tabs, tab)?;
                if tabs
                    .iter()
                    .any(|t| t.id != tab.id && t.name.eq_ignore_ascii_case(&name))
                {
                    bail!("{} already has a tab named {name:?}.", screen.named());
                }
                let reach = self.screen_reach(screen.id).await;
                let mut write = ScreenWrite::new(
                    "PUT",
                    format!("{}/tabs/{}", screen.path(), tab.id),
                    Some(json!({ "name": name })),
                    format!(
                        "rename tab {:?} of {} to {name:?}",
                        tab.name,
                        screen.named()
                    ),
                    format!("Renamed tab {:?} to {name:?}", tab.name),
                )
                .confirmed();
                write.notes.extend(screen.notes());
                Ok(write.reaching(&reach))
            }
            ScreenChange::DeleteTab { screen, tab } => {
                let screen = self.writable_screen(*screen).await?;
                let tabs = self.screen_tabs(&screen).await?;
                let tab = find_tab(&screen, &tabs, tab)?;
                let fields = self.tab_fields(&screen, tab).await?;
                let reach = self.screen_reach(screen.id).await;
                let mut write = ScreenWrite::new(
                    "DELETE",
                    format!("{}/tabs/{}", screen.path(), tab.id),
                    None,
                    format!("delete tab {:?} of {}", tab.name, screen.named()),
                    format!("Deleted tab {:?} of {}", tab.name, screen.named()),
                )
                .confirmed()
                .note(if fields.is_empty() {
                    "The tab holds no fields.".to_string()
                } else {
                    format!(
                        "Its fields come off the screen: {}. Issues keep their values.",
                        field_list(&fields)
                    )
                });
                if tabs.len() == 1 {
                    write.notes.push(
                        "It is the screen's only tab: the screen is left with no tab, and shows \
                         no field."
                            .to_string(),
                    );
                }
                write.notes.extend(screen.notes());
                Ok(write.reaching(&reach))
            }
            ScreenChange::MoveTab {
                screen,
                tab,
                position,
            } => {
                let screen = self.writable_screen(*screen).await?;
                let tabs = self.screen_tabs(&screen).await?;
                let tab = find_tab(&screen, &tabs, tab)?;
                if *position as usize >= tabs.len() {
                    bail!(
                        "Position {position} is past the end: {} has {} tab(s), and 0 is the \
                         first.",
                        screen.named(),
                        tabs.len()
                    );
                }
                let reach = self.screen_reach(screen.id).await;
                let mut write = ScreenWrite::new(
                    "POST",
                    format!("{}/tabs/{}/move/{position}", screen.path(), tab.id),
                    None,
                    format!(
                        "move tab {:?} of {} to position {position}",
                        tab.name,
                        screen.named()
                    ),
                    format!("Moved tab {:?} to position {position}", tab.name),
                )
                .confirmed()
                .note(format!(
                    "The tabs are now in this order: {}.",
                    tab_list(&tabs)
                ));
                write.notes.extend(screen.notes());
                Ok(write.reaching(&reach))
            }
            ScreenChange::AddField { screen, tab, field } => {
                self.plan_screen_field_add(*screen, tab.as_deref(), field)
                    .await
            }
            ScreenChange::RemoveField { screen, tab, field } => {
                let segment = path_segment("field ID", field)?;
                let screen = self.writable_screen(*screen).await?;
                let (tab, fields) = self.tab_holding(&screen, tab.as_deref(), field).await?;
                let name = fields
                    .iter()
                    .find(|f| &f.id == field)
                    .map_or("", |f| f.name.as_str());
                let reach = self.screen_reach(screen.id).await;
                let mut write = ScreenWrite::new(
                    "DELETE",
                    format!("{}/tabs/{}/fields/{segment}", screen.path(), tab.id),
                    None,
                    format!(
                        "remove field {field} ({name}) from tab {:?} of {}",
                        tab.name,
                        screen.named()
                    ),
                    format!("Removed field {field} from {}", screen.named()),
                )
                .confirmed()
                .note(
                    "Issues keep their values; the screen no longer shows the field, and a \
                     workflow rule that checks it cannot be met there.",
                );
                write.notes.extend(screen.notes());
                Ok(write.reaching(&reach))
            }
            ScreenChange::MoveField {
                screen,
                tab,
                field,
                to,
            } => {
                let segment = path_segment("field ID", field)?;
                let screen = self.writable_screen(*screen).await?;
                let (tab, fields) = self.tab_holding(&screen, tab.as_deref(), field).await?;
                let (body, place) = match to {
                    FieldPlacement::First => (json!({ "position": "First" }), "first".to_string()),
                    FieldPlacement::Last => (json!({ "position": "Last" }), "last".to_string()),
                    FieldPlacement::Earlier => (
                        json!({ "position": "Earlier" }),
                        "one place earlier".to_string(),
                    ),
                    FieldPlacement::Later => (
                        json!({ "position": "Later" }),
                        "one place later".to_string(),
                    ),
                    FieldPlacement::After(other) => {
                        if other == field {
                            bail!("Field {field} cannot be moved after itself.");
                        }
                        if !fields.iter().any(|f| &f.id == other) {
                            bail!(
                                "Field {other} is not on tab {:?}, which holds: {}",
                                tab.name,
                                field_list(&fields)
                            );
                        }
                        (json!({ "after": other }), format!("after {other}"))
                    }
                };
                let reach = self.screen_reach(screen.id).await;
                let mut write = ScreenWrite::new(
                    "POST",
                    format!("{}/tabs/{}/fields/{segment}/move", screen.path(), tab.id),
                    Some(body),
                    format!(
                        "move field {field} of tab {:?} of {} {place}",
                        tab.name,
                        screen.named()
                    ),
                    format!("Moved field {field} {place}"),
                )
                .confirmed()
                .note(format!(
                    "The tab's fields are now in this order: {}.",
                    field_list(&fields)
                ));
                write.notes.extend(screen.notes());
                Ok(write.reaching(&reach))
            }
            _ => self.plan_screen_scheme_change(change).await,
        }
    }

    async fn plan_screen_delete(&self, screen: u64) -> Result<ScreenWrite> {
        let screen = self.writable_screen(screen).await?;
        let reach = self.screen_reach(screen.id).await;
        if !reach.screen_schemes.is_empty() || !reach.workflows.is_empty() {
            bail!(
                "{} is in use, and Jira does not delete such a screen. Take it out of what uses \
                 it first.\n{}",
                screen.named(),
                reach.notes().join("\n")
            );
        }
        let mut lost = Vec::new();
        for tab in self.screen_tabs(&screen).await? {
            let fields = self.tab_fields(&screen, &tab).await?;
            lost.push(if fields.is_empty() {
                format!("tab {:?} (no fields)", tab.name)
            } else {
                format!("tab {:?} with {}", tab.name, field_list(&fields))
            });
        }
        let mut write = ScreenWrite::new(
            "DELETE",
            screen.path(),
            None,
            format!("delete {}", screen.named()),
            format!("Deleted {}", screen.named()),
        )
        .confirmed()
        .note(format!(
            "Gone with it, and not restorable: {}.",
            lost.join("; ")
        ));
        write.notes.extend(screen.notes());
        Ok(write.reaching(&reach))
    }

    async fn plan_screen_field_add(
        &self,
        screen: u64,
        tab: Option<&str>,
        field: &str,
    ) -> Result<ScreenWrite> {
        let field = field.trim();
        if field.is_empty() {
            bail!("The field ID must not be empty.");
        }
        let screen = self.writable_screen(screen).await?;
        let tabs = self.screen_tabs(&screen).await?;
        let target = match (tab, tabs.as_slice()) {
            (Some(tab), _) => find_tab(&screen, &tabs, tab)?,
            (None, [only]) => only,
            (None, []) => bail!(
                "{} has no tab; add one first with `jira screen tab add` (MCP: \
                 `jira_screen_tab_add`).",
                screen.named()
            ),
            (None, _) => bail!(
                "{} has {} tabs; name one with `--tab` (MCP: `tab`): {}",
                screen.named(),
                tabs.len(),
                tab_list(&tabs)
            ),
        };
        for tab in &tabs {
            let fields = self.tab_fields(&screen, tab).await?;
            if fields.iter().any(|f| f.id == field) {
                bail!(
                    "Field {field} is already on tab {:?} of {}.",
                    tab.name,
                    screen.named()
                );
            }
        }
        let available = self.get_jira_screen_available_fields(screen.id).await?;
        let found = available.iter().find(|f| f.id == field);
        let name = found.map(|f| format!(" ({})", f.name)).unwrap_or_default();
        let reach = self.screen_reach(screen.id).await;
        let mut write = ScreenWrite::new(
            "POST",
            // Jira's default changes the field configuration of every project
            // the screen reaches, one shared with others included.
            format!(
                "{}/tabs/{}/fields?skipFieldAssociation=true",
                screen.path(),
                target.id
            ),
            Some(json!({ "fieldId": field })),
            format!(
                "add field {field}{name} to tab {:?} of {}",
                target.name,
                screen.named()
            ),
            format!(
                "Added field {field}{name} to tab {:?} of {}",
                target.name,
                screen.named()
            ),
        )
        .creating(
            format!("The field {field} may have been added"),
            format!("`jira screen show {}`", screen.id),
        );
        write.new_id = false;
        if found.is_none() {
            write.notes.push(format!(
                "Jira does not list {field} among the fields that can be added to this screen, \
                 and may refuse it."
            ));
        }
        write.notes.push(
            "It goes on the screen only, and no project's field configuration is changed: \
             issue views do not show it until it is associated there (a field already \
             associated stays so)."
                .to_string(),
        );
        write.notes.extend(screen.notes());
        write.confirm = screen.id == DEFAULT_ID;
        Ok(write.reaching(&reach))
    }

    /// Sends a planned write.
    ///
    /// # Errors
    ///
    /// When Jira refuses it, or when what became of it is not known.
    pub(crate) async fn send_screen_write(&self, write: &ScreenWrite) -> Result<ScreenWritten> {
        let url = format!("{}{}", self.instance_url(), write.path);
        let create = write
            .create
            .as_ref()
            .map(|(outcome, check)| Create::new(outcome.clone(), check.clone()));
        let sent = match (write.method, &write.body) {
            ("POST", Some(body)) => self.post_json(&url, body).await,
            ("POST", None) => self.post_json(&url, &json!({})).await,
            ("PUT", Some(body)) => self.put_json(&url, body).await,
            ("DELETE", None) => self.delete(&url).await,
            (method, _) => bail!("Cannot send a {method} request with that body"),
        };
        let response = match &create {
            Some(create) => {
                let response = sent.map_err(|error| create.send_failed(error))?;
                Self::ensure_created(response, create).await
            }
            None => Self::ensure_success(sent?).await,
        }
        .map_err(needs_administer_jira)?;
        // Only what a create answers with is wanted.
        let Some(create) = create else {
            return Ok(ScreenWritten::default());
        };
        if response.status().as_u16() == 204 {
            return Ok(ScreenWritten::default());
        }
        let created: CreatedWire =
            Self::parse_created(response, "Failed to parse Jira's answer", &create).await?;
        Ok(ScreenWritten {
            id: created.id.filter(|_| write.new_id),
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod tests {
    use serde_json::json;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::jira_screen_reach::tests::{
        client, mount_failure, mount_screen_workflow, page, site,
    };

    pub(crate) async fn plan(server: &MockServer, change: ScreenChange) -> Result<ScreenWrite> {
        client(server).plan_screen_change(&change).await
    }

    async fn refusal(server: &MockServer, change: ScreenChange) -> String {
        format!("{:#}", plan(server, change).await.unwrap_err())
    }

    fn add_field(screen: u64, tab: Option<&str>, field: &str) -> ScreenChange {
        ScreenChange::AddField {
            screen,
            tab: tab.map(String::from),
            field: field.to_string(),
        }
    }

    fn update(screen: u64) -> ScreenChange {
        ScreenChange::UpdateScreen {
            screen,
            name: Some(" New name ".to_string()),
            description: Some(String::new()),
        }
    }

    #[tokio::test]
    async fn a_create_needs_no_confirmation_and_answers_with_the_id() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens"))
            .and(body_json(json!({ "name": "New", "description": "d" })))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "id": 40 })))
            .expect(1)
            .mount(&server)
            .await;
        let change = ScreenChange::CreateScreen {
            name: " New ".to_string(),
            description: Some("d".to_string()),
        };
        let write = plan(&server, change).await.unwrap();
        assert!(!write.confirm);
        let written = client(&server).send_screen_write(&write).await.unwrap();
        assert_eq!(written.id.as_deref(), Some("40"));
    }

    #[tokio::test]
    async fn an_empty_name_is_refused_before_anything_is_read() {
        let server = MockServer::start().await;
        for change in [
            ScreenChange::CreateScreen {
                name: "  ".to_string(),
                description: None,
            },
            ScreenChange::AddTab {
                screen: 10,
                name: String::new(),
            },
            ScreenChange::RenameTab {
                screen: 10,
                tab: "General".to_string(),
                name: " ".to_string(),
            },
        ] {
            let error = refusal(&server, change).await;
            assert!(error.contains("name must not be empty"), "{error}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_update_names_what_it_replaces_and_reaches() {
        let server = site().await;
        let write = plan(&server, update(10)).await.unwrap();
        assert!(write.confirm);
        assert_eq!(write.method, "PUT");
        assert_eq!(write.path, "/rest/api/3/screens/10");
        assert_eq!(
            write.body,
            Some(json!({ "name": "New name", "description": "" }))
        );
        let notes = write.notes.join("\n");
        for expected in [
            "Its name \"Bug screen\" becomes \"New name\".",
            "Its description \"About it\" becomes \"\".",
            "It is a global screen",
            "It reaches project WEB.",
        ] {
            assert!(notes.contains(expected), "{expected}: {notes}");
        }
        assert!(!notes.contains("Default Screen"), "{notes}");

        let nothing = ScreenChange::UpdateScreen {
            screen: 10,
            name: None,
            description: None,
        };
        assert!(refusal(&server, nothing).await.contains("Give a new name"));
    }

    #[tokio::test]
    async fn a_screen_that_cannot_be_changed_is_refused() {
        let server = site().await;
        assert!(refusal(&server, update(99))
            .await
            .contains("Screen 99 was not found"));
        assert!(refusal(&server, update(30)).await.contains("team-managed"));

        mount_failure(&server, "/rest/api/3/screens", 403).await;
        assert!(refusal(&server, update(10))
            .await
            .contains("Administer Jira"));
    }

    #[tokio::test]
    async fn a_field_add_is_asked_about_only_where_it_is_broad() {
        let server = site().await;
        // One project: not asked about.
        let one = plan(&server, add_field(10, Some("extra"), "environment"))
            .await
            .unwrap();
        assert!(!one.confirm);
        assert_eq!(
            one.path,
            "/rest/api/3/screens/10/tabs/101/fields?skipFieldAssociation=true"
        );
        assert_eq!(one.body, Some(json!({ "fieldId": "environment" })));
        assert!(one.action.contains("(Environment)"), "{}", one.action);
        // Two projects, the only tab.
        let two = plan(&server, add_field(11, None, "environment"))
            .await
            .unwrap();
        assert!(two.confirm);
        assert_eq!(
            two.path,
            "/rest/api/3/screens/11/tabs/110/fields?skipFieldAssociation=true"
        );
        // The Default Screen.
        let default = plan(&server, add_field(1, None, "environment"))
            .await
            .unwrap();
        assert!(default.confirm);
        assert!(default.notes.join("\n").contains("Default Screen"));
        // Reach that cannot be read.
        mount_failure(&server, "/rest/api/3/screenscheme", 500).await;
        let unknown = plan(&server, add_field(10, Some("101"), "environment"))
            .await
            .unwrap();
        assert!(unknown.confirm);
        assert!(unknown.notes.join("\n").contains("NOT known"));
    }

    #[tokio::test]
    async fn a_field_add_that_cannot_be_made_is_refused() {
        let server = site().await;
        for (change, expected) in [
            (add_field(10, None, "environment"), "has 2 tabs"),
            (add_field(10, Some("Nope"), "environment"), "was not found"),
            (
                add_field(10, Some("101"), "summary"),
                "already on tab \"General\"",
            ),
            (add_field(10, Some("101"), " "), "must not be empty"),
        ] {
            let error = refusal(&server, change).await;
            assert!(error.contains(expected), "{expected}: {error}");
        }
    }

    #[tokio::test]
    async fn a_field_jira_does_not_offer_is_noted_and_left_to_jira() {
        let server = site().await;
        let write = plan(&server, add_field(10, Some("101"), "odd"))
            .await
            .unwrap();
        assert!(
            write.notes[0].contains("may refuse it"),
            "{:?}",
            write.notes
        );
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens/10/tabs/101/fields"))
            .and(query_param("skipFieldAssociation", "true"))
            .respond_with(ResponseTemplate::new(400).set_body_string("Invalid Field Id"))
            .mount(&server)
            .await;
        let error = client(&server).send_screen_write(&write).await.unwrap_err();
        assert!(format!("{error:#}").contains("Invalid Field Id"));
    }

    /// Jira's default associates the field with every project of the screen,
    /// changing field configuration that other projects may share.
    #[tokio::test]
    async fn a_field_add_leaves_field_configuration_alone_and_says_so() {
        let server = site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens/10/tabs/101/fields"))
            .and(query_param("skipFieldAssociation", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "environment" })))
            .expect(1)
            .mount(&server)
            .await;
        let write = plan(&server, add_field(10, Some("101"), "environment"))
            .await
            .unwrap();
        let notes = write.notes.join("\n");
        assert!(notes.contains("on the screen only"), "{notes}");
        assert!(notes.contains("issue views do not show it"), "{notes}");
        client(&server).send_screen_write(&write).await.unwrap();
        let sent = server.received_requests().await.unwrap();
        let posts: Vec<_> = sent
            .iter()
            .filter(|r| r.method.as_str() == "POST")
            .collect();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].url.query(), Some("skipFieldAssociation=true"));
    }

    #[tokio::test]
    async fn a_field_add_answers_with_no_id_of_its_own() {
        let server = site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens/10/tabs/101/fields"))
            .and(query_param("skipFieldAssociation", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": "environment" })))
            .mount(&server)
            .await;
        let write = plan(&server, add_field(10, Some("101"), "environment"))
            .await
            .unwrap();
        let written = client(&server).send_screen_write(&write).await.unwrap();
        assert_eq!(written, ScreenWritten::default());
    }

    #[tokio::test]
    async fn a_field_add_of_unknown_outcome_says_how_to_check() {
        let server = site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens/10/tabs/101/fields"))
            .and(query_param("skipFieldAssociation", "true"))
            .respond_with(ResponseTemplate::new(502))
            .mount(&server)
            .await;
        let write = plan(&server, add_field(10, Some("101"), "environment"))
            .await
            .unwrap();
        let error = client(&server).send_screen_write(&write).await.unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("may have been added"), "{error}");
        assert!(error.contains("jira screen show 10"), "{error}");
    }

    #[tokio::test]
    async fn a_field_is_removed_from_whichever_tab_holds_it() {
        let server = site().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/screens/10/tabs/101/fields/labels"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let change = ScreenChange::RemoveField {
            screen: 10,
            tab: None,
            field: "labels".to_string(),
        };
        let write = plan(&server, change).await.unwrap();
        assert!(write.confirm);
        assert!(write.action.contains("(Labels)"), "{}", write.action);
        client(&server).send_screen_write(&write).await.unwrap();

        for (tab, field, expected) in [
            (
                Some("General"),
                "labels",
                "not on screen 10 \"Bug screen\", tab \"General\"",
            ),
            (None, "environment", "is not on screen 10"),
            (None, "a/b", "Invalid field ID"),
        ] {
            let change = ScreenChange::RemoveField {
                screen: 10,
                tab: tab.map(String::from),
                field: field.to_string(),
            };
            let error = refusal(&server, change).await;
            assert!(error.contains(expected), "{expected}: {error}");
        }
    }

    #[tokio::test]
    async fn a_field_moves_to_a_place_or_after_another() {
        let server = site().await;
        let change = |to| ScreenChange::MoveField {
            screen: 10,
            tab: None,
            field: "summary".to_string(),
            to,
        };
        for (to, body) in [
            (FieldPlacement::First, json!({ "position": "First" })),
            (FieldPlacement::Last, json!({ "position": "Last" })),
            (FieldPlacement::Earlier, json!({ "position": "Earlier" })),
            (FieldPlacement::Later, json!({ "position": "Later" })),
            (
                FieldPlacement::After("duedate".to_string()),
                json!({ "after": "duedate" }),
            ),
        ] {
            let write = plan(&server, change(to)).await.unwrap();
            assert!(write.confirm);
            assert_eq!(write.method, "POST");
            assert_eq!(
                write.path,
                "/rest/api/3/screens/10/tabs/100/fields/summary/move"
            );
            assert_eq!(write.body, Some(body));
        }
        for (after, expected) in [
            ("summary", "after itself"),
            ("labels", "is not on tab \"General\""),
        ] {
            let error = refusal(&server, change(FieldPlacement::After(after.to_string()))).await;
            assert!(error.contains(expected), "{expected}: {error}");
        }
    }

    #[tokio::test]
    async fn tabs_are_added_renamed_moved_and_deleted() {
        let server = site().await;
        let add = |name: &str| ScreenChange::AddTab {
            screen: 10,
            name: name.to_string(),
        };
        let write = plan(&server, add("More")).await.unwrap();
        assert!(!write.confirm);
        assert_eq!(write.path, "/rest/api/3/screens/10/tabs");
        assert_eq!(write.body, Some(json!({ "name": "More" })));
        assert!(refusal(&server, add("extra"))
            .await
            .contains("already has a tab"));

        let rename = |name: &str| ScreenChange::RenameTab {
            screen: 10,
            tab: "100".to_string(),
            name: name.to_string(),
        };
        // Its own name in another case is a rename.
        let write = plan(&server, rename("GENERAL")).await.unwrap();
        assert!(write.confirm);
        assert_eq!(write.path, "/rest/api/3/screens/10/tabs/100");
        assert!(refusal(&server, rename("Extra"))
            .await
            .contains("already has a tab"));

        let move_to = |position| ScreenChange::MoveTab {
            screen: 10,
            tab: "Extra".to_string(),
            position,
        };
        let write = plan(&server, move_to(0)).await.unwrap();
        assert!(write.confirm);
        assert_eq!(write.path, "/rest/api/3/screens/10/tabs/101/move/0");
        assert_eq!(write.body, None);
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens/10/tabs/101/move/0"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        client(&server).send_screen_write(&write).await.unwrap();
        assert!(refusal(&server, move_to(2)).await.contains("past the end"));

        let delete = |screen, tab: &str| ScreenChange::DeleteTab {
            screen,
            tab: tab.to_string(),
        };
        let write = plan(&server, delete(10, "Extra")).await.unwrap();
        assert!(write.confirm);
        assert_eq!(write.method, "DELETE");
        let notes = write.notes.join("\n");
        assert!(notes.contains("Labels (labels)"), "{notes}");
        assert!(!notes.contains("only tab"), "{notes}");
        let only = plan(&server, delete(11, "Only")).await.unwrap();
        let notes = only.notes.join("\n");
        assert!(notes.contains("The tab holds no fields."), "{notes}");
        assert!(notes.contains("only tab"), "{notes}");
    }

    #[tokio::test]
    async fn a_screen_with_no_tab_takes_no_field_until_it_has_one() {
        let server = site().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/10/tabs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .with_priority(1)
            .mount(&server)
            .await;
        assert!(refusal(&server, add_field(10, None, "environment"))
            .await
            .contains("has no tab"));
    }

    #[tokio::test]
    async fn tabs_of_one_name_are_named_by_id() {
        let server = site().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/10/tabs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                { "id": 100, "name": "Twin" }, { "id": 101, "name": "twin" }
            ])))
            .with_priority(1)
            .mount(&server)
            .await;
        let error = refusal(&server, add_field(10, Some("twin"), "environment")).await;
        assert!(error.contains("several tabs"), "{error}");
        plan(&server, add_field(10, Some("101"), "environment"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_screen_in_use_is_not_deleted() {
        let server = site().await;
        let delete = |screen| ScreenChange::DeleteScreen { screen };
        let error = refusal(&server, delete(10)).await;
        assert!(error.contains("is in use"), "{error}");
        assert!(error.contains("It reaches project WEB."), "{error}");

        // In no scheme that leads anywhere, but still in one.
        let error = refusal(&server, delete(12)).await;
        assert!(error.contains("\"Spare screens\" (52)"), "{error}");

        // Shown by a workflow alone.
        let server = site().await;
        mount_screen_workflow(&server, "12").await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screenscheme"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page(json!([]))))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/workflow/wf-1/projectUsages"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "projects": { "values": [] } })),
            )
            .mount(&server)
            .await;
        let error = refusal(&server, delete(12)).await;
        assert!(error.contains("\"Gated\" (wf-1)"), "{error}");
    }

    #[tokio::test]
    async fn an_unused_screen_is_deleted_with_what_it_holds_listed() {
        let server = site().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screenscheme"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page(json!([]))))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/screens/12"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let write = plan(&server, ScreenChange::DeleteScreen { screen: 12 })
            .await
            .unwrap();
        assert!(write.confirm);
        assert!(
            write.notes[0].contains("tab \"General\" with Summary (summary)"),
            "{:?}",
            write.notes
        );
        client(&server).send_screen_write(&write).await.unwrap();

        let empty = plan(&server, ScreenChange::DeleteScreen { screen: 11 })
            .await
            .unwrap();
        assert!(empty.notes[0].contains("(no fields)"), "{:?}", empty.notes);
    }

    #[tokio::test]
    async fn a_refusal_for_permission_names_it() {
        let server = site().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/screens/10"))
            .respond_with(ResponseTemplate::new(403).set_body_string("no"))
            .mount(&server)
            .await;
        let write = plan(&server, update(10)).await.unwrap();
        let error = client(&server).send_screen_write(&write).await.unwrap_err();
        assert!(format!("{error:#}").contains("Administer Jira"));
    }

    #[tokio::test]
    async fn the_fields_that_can_be_added_are_listed() {
        let server = site().await;
        let fields = client(&server)
            .get_jira_screen_available_fields(10)
            .await
            .unwrap();
        assert_eq!(fields[0].id, "environment");
        assert!(client(&server)
            .get_jira_screen_available_fields(99)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn a_server_login_sends_nothing() {
        let server = MockServer::start().await;
        let client = AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();

        let change = ScreenChange::DeleteScreen { screen: 10 };
        assert!(client.plan_screen_change(&change).await.is_err());
        let change = ScreenChange::DeleteScreenScheme { scheme: 50 };
        assert!(client.plan_screen_scheme_change(&change).await.is_err());
        assert!(client.get_jira_screen_available_fields(10).await.is_err());
        assert!(client.list_jira_screen_schemes(None).await.is_err());
        assert!(client
            .list_jira_issue_type_screen_schemes(None)
            .await
            .is_err());
        assert!(client.get_jira_issue_type_screen_scheme(20).await.is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
