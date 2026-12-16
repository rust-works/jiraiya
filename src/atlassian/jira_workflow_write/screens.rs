//! A workflow copy whose transitions show screens of their own
//! (rust-works/jiraiya#992): `jira workflow copy --copy-screens`.
//!
//! Jira's workflow copy keeps the source's transition screens, each named by
//! ID in a transition's `system:transition-screen` rule. So this:
//!
//! 1. copies the workflow,
//! 2. copies each distinct screen once, as `jira screen copy` does,
//! 3. sends the new workflow back with `POST /rest/api/3/workflows/update`,
//!    its transitions naming the new screens,
//! 4. reads the new workflow back.
//!
//! What can be refused from reading is refused before the first write. The
//! writes are separate requests with no transaction: a failure names what was
//! made and how to remove it, and nothing is deleted.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    transition_screens, CreatedWorkflow, SharedScreen, WorkflowCopyPlan, WorkflowDefinition,
    WorkflowIssue, WorkflowWrite, TASK_INTERVAL, TASK_TIMEOUT,
};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::interrupt::{self, Cancelled};
use crate::atlassian::jira_scheme::needs_administer_jira;
use crate::atlassian::jira_screen_write::{ScreenCopied, ScreenCopyPlan};
use crate::atlassian::jira_workflow_screen::WorkflowSelector;
use crate::atlassian::unconfirmed_create::is_unconfirmed;
use crate::utils::terminal;

/// The longest name Jira takes for a screen, as its API document says.
const SCREEN_NAME_LIMIT: usize = 255;

/// A copy of a workflow and of its transition screens that may be sent.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WorkflowScreensPlan {
    /// The copy of the workflow.
    pub copy: WorkflowCopyPlan,
    /// The copy of each screen its transitions show, once each, in the order
    /// the transitions first show them.
    pub screens: Vec<ScreenCopyPlan>,
}

impl WorkflowScreensPlan {
    /// One line for each screen to be made.
    pub(crate) fn screen_lines(&self) -> Vec<String> {
        self.screens
            .iter()
            .map(|screen| {
                format!(
                    "screen {} {:?} to a new screen {:?}: {} tab(s), {} field(s)",
                    screen.source,
                    screen.source_name,
                    screen.name,
                    screen.tabs.len(),
                    screen.field_count()
                )
            })
            .collect()
    }

    /// One line for each transition to be pointed at a new screen.
    pub(crate) fn transition_lines(&self) -> Vec<String> {
        self.copy
            .shared_screens
            .iter()
            .map(|shown| {
                let new = self
                    .screens
                    .iter()
                    .find(|screen| shown.screen_id.parse() == Ok(screen.source))
                    .map_or("", |screen| screen.name.as_str());
                format!("{} -> a new screen {new:?}", shown.line())
            })
            .collect()
    }
}

/// A screen made for the new workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct CopiedScreen {
    /// ID of the screen it was copied from.
    pub source_screen_id: u64,
    /// Name of that screen.
    pub source_name: String,
    /// ID of the new screen.
    pub id: u64,
    /// Name of the new screen.
    pub name: String,
    /// How many tabs it has.
    pub tabs: usize,
    /// How many fields are on them.
    pub fields: usize,
}

impl CopiedScreen {
    /// `screen 10 "A" to screen 40 "B": 1 tab(s), 2 field(s)`.
    pub(crate) fn line(&self) -> String {
        format!(
            "screen {} {:?} to screen {} {:?}: {} tab(s), {} field(s)",
            self.source_screen_id, self.source_name, self.id, self.name, self.tabs, self.fields
        )
    }
}

/// A transition of the new workflow that shows a new screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct RepointedTransition {
    /// ID of the transition.
    pub transition_id: String,
    /// Name of the transition.
    pub transition_name: String,
    /// ID of the screen the source's transition shows.
    pub source_screen_id: String,
    /// ID of the screen this one shows.
    pub screen_id: String,
}

impl RepointedTransition {
    /// `Transition "Done" (ID 31): screen 40, copied from screen 10`.
    pub(crate) fn line(&self) -> String {
        format!(
            "Transition \"{}\" (ID {}): screen {}, copied from screen {}",
            terminal::line(&self.transition_name),
            terminal::line(&self.transition_id),
            terminal::line(&self.screen_id),
            terminal::line(&self.source_screen_id)
        )
    }
}

/// What a copy of a workflow and its screens made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkflowScreensCopied {
    /// The new workflow.
    pub workflow: CreatedWorkflow,
    /// The screens made for it.
    pub screens: Vec<CopiedScreen>,
    /// The transitions of the new workflow that show them.
    pub transitions: Vec<RepointedTransition>,
    /// The transitions of the new workflow that, read back, still show a
    /// screen of the source; `None` when it could not be read back.
    pub shared_screens: Option<Vec<SharedScreen>>,
    /// What Jira warned of, and what reading the copies back found wrong.
    pub warnings: Vec<String>,
    /// Whether the new workflow was read back and shows its screens as planned.
    checked: bool,
}

impl WorkflowScreensCopied {
    /// What can be said of the screens of the new workflow.
    pub(crate) fn screens_summary(&self) -> &'static str {
        if self.screens.is_empty() {
            "The copy shares no transition screens with the source."
        } else if self.checked {
            "The new workflow shows no transition screen of the source. The source workflow and \
             its screens were only read."
        } else {
            "The new workflow's transition screens could not be confirmed; see the warnings."
        }
    }
}

/// What the new workflow's transitions show when a copy stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shows {
    Source,
    Unknown,
}

/// What is left of the screen a copy was making when it stopped.
#[derive(Debug, Clone, Copy)]
enum Stray<'a> {
    Nothing,
    /// The screen of this ID and name, not filled.
    Incomplete(u64, &'a str),
    /// Perhaps a screen of this name, under an ID Jira did not give.
    Unidentified(&'a str),
}

/// What a copy had made when it stopped, and what failed.
fn stopped(
    workflow: &CreatedWorkflow,
    screens: &[CopiedScreen],
    stray: Stray<'_>,
    shows: Shows,
    cause: &str,
) -> String {
    // Without an ID the workflow is named to `workflow delete` by its name.
    let (id, reference) = if workflow.id.is_empty() {
        ("not known".to_string(), format!("{:?}", workflow.name))
    } else {
        let id = terminal::line(&workflow.id);
        (id.clone(), id)
    };
    let mut made = vec![format!(
        "workflow {:?} (ID {id}), {}",
        workflow.name,
        match shows {
            Shows::Source => "whose transitions still show the source's screens",
            Shows::Unknown =>
                "whose transitions may or may not show the new screens (check with `jira workflow \
                 export`)",
        }
    )];
    let mut removal = vec![format!("`jira workflow delete {reference}`")];
    for screen in screens {
        made.push(format!("screen {} {:?}", screen.id, screen.name));
        removal.push(format!("`jira screen delete {}`", screen.id));
    }
    match stray {
        Stray::Nothing => {}
        Stray::Incomplete(id, name) => {
            made.push(format!("screen {id} {name:?} (incomplete)"));
            removal.push(format!("`jira screen delete {id}`"));
        }
        Stray::Unidentified(name) => {
            made.push(format!(
                "and perhaps one more screen, {name:?}, whose ID is not known (find it with `jira \
                 screen list --query {name:?}`)"
            ));
            removal.push("`jira screen delete` with that screen's ID, if it is there".to_string());
        }
    }
    format!(
        "{cause}\nThe copy stopped part-way. The source workflow and its screens were not \
         changed. This command made: {}.\nNothing was deleted. To remove what was made, delete \
         the workflow first and then any screens: {} (MCP: `jira_workflow_delete` and \
         `jira_screen_delete` with `confirm: true`). Or keep the workflow and give it screens by \
         hand: see \"Writing workflows\" in the user guide.",
        made.join("; "),
        removal.join(", ")
    )
}

/// Points the transitions of `workflow`, as Jira exports it, at the screens
/// `screens` gives for the ones they show, writing every screen ID as text, as
/// an update takes it. Returns the screen IDs `screens` has nothing for.
fn replace_screens(workflow: &mut Value, screens: &BTreeMap<String, String>) -> BTreeSet<String> {
    let mut others = BTreeSet::new();
    let transitions = workflow["transitions"].as_array_mut();
    for transition in transitions.into_iter().flatten() {
        let Some(parameters) = transition
            .get_mut("transitionScreen")
            .and_then(|rule| rule.get_mut("parameters"))
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        for key in ["screenId", "screen"] {
            let Some(value) = parameters.get_mut(key) else {
                continue;
            };
            let shown = match value {
                Value::String(text) => text.trim().to_string(),
                Value::Number(number) => number.to_string(),
                _ => continue,
            };
            if shown.is_empty() {
                continue;
            }
            *value = Value::String(screens.get(&shown).cloned().unwrap_or_else(|| {
                others.insert(shown.clone());
                shown
            }));
        }
    }
    others
}

/// The names and screens of `shown`, in an order of their own: what says
/// whether two workflows show the same, whatever Jira numbers the transitions.
fn shown_by<'a>(shown: impl Iterator<Item = (&'a str, &'a str)>) -> Vec<(String, String)> {
    let mut shown: Vec<(String, String)> = shown
        .map(|(transition, screen)| (transition.to_string(), screen.to_string()))
        .collect();
    shown.sort();
    shown
}

/// A screen as far as whether its name is taken.
#[derive(Deserialize)]
struct NamedScreen {
    id: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    scope: Option<Value>,
}

impl AtlassianClient {
    /// Plans a copy of the workflow `source` names, as `name`, and of each
    /// screen its transitions show. A new screen is named
    /// `<source screen> (<name>)`. Sends no write.
    ///
    /// # Errors
    ///
    /// What [`Self::plan_workflow_copy`] refuses; a screen that cannot be
    /// copied; a new screen name that is too long or taken; and a source that
    /// could not be sent back with its screens replaced.
    pub(crate) async fn plan_workflow_screens_copy(
        &self,
        source: &WorkflowSelector,
        name: &str,
        description: Option<&str>,
    ) -> Result<WorkflowScreensPlan> {
        let (copy, mut export) = self.read_workflow_copy(source, name, description).await?;
        if copy.shared_screens.is_empty() {
            return Ok(WorkflowScreensPlan {
                copy,
                screens: Vec::new(),
            });
        }

        // The copy is sent back as an update, so what an update cannot take is
        // refused while nothing has been made.
        replace_screens(&mut export["workflows"][0], &BTreeMap::new());
        let definition = WorkflowDefinition::from_value(&export).context(
            "The transitions of a copy of this workflow could not be pointed at new screens, so \
             nothing was written",
        )?;
        let (problems, _) = self.check_statuses(&definition).await?;
        super::refuse(&problems, &[])?;

        let mut screens: Vec<ScreenCopyPlan> = Vec::new();
        for shown in &copy.shared_screens {
            let context = || {
                format!(
                    "The screen of {} cannot be copied, so nothing was written",
                    shown.line()
                )
            };
            let id: u64 = shown
                .screen_id
                .parse()
                .map_err(|_| anyhow!("{:?} is not a screen ID", shown.screen_id))
                .with_context(context)?;
            if screens.iter().any(|screen| screen.source == id) {
                continue;
            }
            let found = self
                .company_screen_names(&BTreeSet::from([id]))
                .await
                .with_context(context)?;
            let new = format!(
                "{} ({})",
                found.get(&id).map_or("", String::as_str).trim(),
                copy.name.trim()
            );
            screens.push(
                self.plan_screen_copy(id, &new, None)
                    .await
                    .with_context(context)?,
            );
        }
        self.check_new_screen_names(&screens).await?;
        Ok(WorkflowScreensPlan { copy, screens })
    }

    /// Fails when a screen of `screens` could not be made for its name.
    async fn check_new_screen_names(&self, screens: &[ScreenCopyPlan]) -> Result<()> {
        const HOW: &str = "A new screen is named after the source's and the new workflow, so give \
                           the new workflow another name";
        for (index, screen) in screens.iter().enumerate() {
            if screen.name.encode_utf16().count() > SCREEN_NAME_LIMIT {
                bail!(
                    "Nothing was written: the new screen name {:?} is longer than the {} \
                     characters Jira takes. {HOW}, a shorter one.",
                    screen.name,
                    SCREEN_NAME_LIMIT
                );
            }
            let lower = screen.name.to_lowercase();
            if let Some(other) = screens[..index]
                .iter()
                .find(|other| other.name.to_lowercase() == lower)
            {
                bail!(
                    "Nothing was written: the copies of screens {} and {} would both be named \
                     {:?}. Rename one of the two.",
                    other.source,
                    screen.source,
                    screen.name
                );
            }
        }
        let site: Vec<NamedScreen> = self
            .get_whole_listing("/rest/api/3/screens")
            .await
            .map_err(needs_administer_jira)
            .context(
                "Could not check that the new screen names are free, so nothing was written",
            )?;
        let taken: Vec<String> = screens
            .iter()
            .filter_map(|screen| {
                let lower = screen.name.to_lowercase();
                site.iter()
                    // A team-managed project's screens are not named among these.
                    .filter(|found| found.scope.is_none())
                    .find(|found| found.name.to_lowercase() == lower)
                    .map(|found| format!("{:?} (screen {})", screen.name, found.id))
            })
            .collect();
        if !taken.is_empty() {
            bail!(
                "Nothing was written: {} already in use: {}. {HOW}, or rename or delete what has \
                 the name.",
                if taken.len() == 1 {
                    "a new screen's name is"
                } else {
                    "new screen names are"
                },
                taken.join(", ")
            );
        }
        Ok(())
    }

    /// Sends the copy of the workflow, then copies the screens and points the
    /// new workflow's transitions at them.
    ///
    /// # Errors
    ///
    /// When a request fails. After the workflow has been made, the error names
    /// what was made, and how to remove it. A cancelled call stops between two
    /// of the steps with [`Cancelled`], saying the same.
    pub(crate) async fn send_workflow_screens_copy(
        &self,
        plan: &WorkflowScreensPlan,
    ) -> Result<WorkflowScreensCopied> {
        let workflow = self.send_workflow_copy(&plan.copy).await?;
        let mut copied = WorkflowScreensCopied {
            workflow,
            screens: Vec::new(),
            transitions: Vec::new(),
            // With no screen to copy there is none to share.
            shared_screens: plan.screens.is_empty().then(Vec::new),
            warnings: Vec::new(),
            checked: true,
        };
        if plan.screens.is_empty() {
            return Ok(copied);
        }
        if copied.workflow.id.is_empty() {
            bail!(stopped(
                &copied.workflow,
                &[],
                Stray::Nothing,
                Shows::Source,
                "Jira did not answer with the new workflow's ID, so no screen was copied for it.",
            ));
        }

        for screen in &plan.screens {
            if interrupt::requested() {
                return Err(Cancelled(stopped(
                    &copied.workflow,
                    &copied.screens,
                    Stray::Nothing,
                    Shows::Source,
                    "The request was cancelled.",
                ))
                .into());
            }
            match self.try_screen_copy(screen).await {
                Ok(made) => copied.add_screen(screen, made),
                Err(failure) => {
                    let stray = match failure.screen() {
                        Some(id) => Stray::Incomplete(id, &screen.name),
                        None if failure.unidentified => Stray::Unidentified(&screen.name),
                        None => Stray::Nothing,
                    };
                    bail!(stopped(
                        &copied.workflow,
                        &copied.screens,
                        stray,
                        Shows::Source,
                        &format!("{:#}", failure.error),
                    ));
                }
            }
        }

        let new_ids: BTreeMap<String, String> = copied
            .screens
            .iter()
            .map(|screen| (screen.source_screen_id.to_string(), screen.id.to_string()))
            .collect();
        if let Err(error) = self.point_transitions(&new_ids, &mut copied).await {
            let shows = if is_unconfirmed(&error) {
                Shows::Unknown
            } else {
                Shows::Source
            };
            let cancelled = error.is::<Cancelled>();
            let report = stopped(
                &copied.workflow,
                &copied.screens,
                Stray::Nothing,
                shows,
                &format!("{error:#}"),
            );
            return Err(if cancelled {
                Cancelled(report).into()
            } else {
                anyhow!(report)
            });
        }
        self.read_back_screens(plan, &new_ids, &mut copied).await;
        Ok(copied)
    }

    /// Sends the new workflow back with each screen of `new_ids` in place of
    /// the source's.
    async fn point_transitions(
        &self,
        new_ids: &BTreeMap<String, String>,
        copied: &mut WorkflowScreensCopied,
    ) -> Result<()> {
        let id = copied.workflow.id.clone();
        let mut export = self
            .export_jira_workflow(&WorkflowSelector::NameOrId(id.clone()))
            .await?;
        // A workflow Jira does not give must not be taken for one without
        // screens.
        if export["workflows"][0]["id"] != id.as_str() {
            bail!("The new workflow {} was not found", terminal::line(&id));
        }
        let others = replace_screens(&mut export["workflows"][0], new_ids);
        if !others.is_empty() {
            bail!(
                "The new workflow shows screen {}, which the source did not show when it was \
                 read, so its transitions were left as they are",
                terminal::line(&others.into_iter().collect::<Vec<_>>().join(", "))
            );
        }
        let definition = WorkflowDefinition::from_value(&export)
            .context("The update of the new workflow was not sent")?;
        let update = self.plan_workflow_update(&definition).await?;
        if update.changes.is_empty() {
            return Ok(());
        }
        let issues = if update.problems.is_empty() {
            self.validate_workflow(WorkflowWrite::Update, &update.body)
                .await?
        } else {
            Vec::new()
        };
        let reasons: Vec<String> = update
            .problems
            .iter()
            .cloned()
            .chain(
                issues
                    .iter()
                    .filter(|issue| issue.is_error())
                    .map(|issue| format!("Jira: {}", issue.describe())),
            )
            .collect();
        if !reasons.is_empty() {
            bail!(
                "The update of the new workflow was not sent:\n  - {}",
                reasons.join("\n  - ")
            );
        }
        copied.warnings.extend(
            issues
                .iter()
                .filter(|issue| !issue.is_error())
                .map(WorkflowIssue::describe),
        );
        if interrupt::requested() {
            return Err(Cancelled("The request was cancelled.".to_string()).into());
        }
        let updated = self
            .send_workflow_update_saying(&update, "The update changed nothing")
            .await?;
        // No status changes, so Jira has nothing to move; a task it starts all
        // the same is waited for before the workflow is read back.
        if let Some(task_id) = updated.task_id {
            match self
                .wait_for_workflow_task(&task_id, TASK_INTERVAL, TASK_TIMEOUT)
                .await
            {
                Ok(task) => copied.warnings.extend(task.failure("workflow")),
                Err(error) => copied.warnings.push(format!(
                    "The workflow was updated, but waiting for task {} failed: {error:#}",
                    terminal::line(&task_id)
                )),
            }
        }
        Ok(())
    }

    /// Reads the new workflow and says which of its transitions show which
    /// screens, and where that differs from the plan.
    async fn read_back_screens(
        &self,
        plan: &WorkflowScreensPlan,
        new_ids: &BTreeMap<String, String>,
        copied: &mut WorkflowScreensCopied,
    ) {
        let id = copied.workflow.id.clone();
        let read = self
            .export_jira_workflow(&WorkflowSelector::NameOrId(id.clone()))
            .await;
        let shown = match read {
            Ok(export) if export["workflows"][0]["id"] == id.as_str() => {
                transition_screens(&export["workflows"][0])
            }
            other => {
                let error = other
                    .err()
                    .map_or_else(|| "not found".to_string(), |error| format!("{error:#}"));
                copied.checked = false;
                copied.warnings.push(format!(
                    "The new workflow could not be read back to check it ({error}); look at its \
                     screens with `jira workflow export {}`.",
                    terminal::line(&id)
                ));
                return;
            }
        };

        let mut shared = Vec::new();
        for transition in &shown {
            if let Some((source, _)) = new_ids
                .iter()
                .find(|(_, new)| **new == transition.screen_id)
            {
                copied.transitions.push(RepointedTransition {
                    transition_id: transition.transition_id.clone(),
                    transition_name: transition.transition_name.clone(),
                    source_screen_id: source.clone(),
                    screen_id: transition.screen_id.clone(),
                });
            } else if new_ids.contains_key(&transition.screen_id) {
                shared.push(transition.clone());
            }
        }
        copied.shared_screens = Some(shared);

        let planned = shown_by(plan.copy.shared_screens.iter().map(|planned| {
            let new = new_ids.get(&planned.screen_id);
            (
                planned.transition_name.as_str(),
                new.map_or(planned.screen_id.as_str(), String::as_str),
            )
        }));
        let found = shown_by(shown.iter().map(|transition| {
            (
                transition.transition_name.as_str(),
                transition.screen_id.as_str(),
            )
        }));
        if planned != found {
            copied.checked = false;
            let lines = |shown: &[(String, String)]| {
                shown
                    .iter()
                    .map(|(transition, screen)| format!("{transition:?}: {screen}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            copied.warnings.push(format!(
                "Read back, the new workflow's transitions show these screens: [{}], not [{}].",
                lines(&found),
                lines(&planned)
            ));
        }
    }
}

impl WorkflowScreensCopied {
    /// Notes the screen `made` of `plan`.
    fn add_screen(&mut self, plan: &ScreenCopyPlan, made: ScreenCopied) {
        self.warnings.extend(
            made.warnings
                .iter()
                .map(|warning| format!("Screen {}: {warning}", made.id)),
        );
        self.screens.push(CopiedScreen {
            source_screen_id: plan.source,
            source_name: plan.source_name.clone(),
            id: made.id,
            name: made.name,
            tabs: made.tabs,
            fields: made.fields,
        });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "screens_tests.rs"]
mod tests;
