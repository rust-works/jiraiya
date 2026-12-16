//! Copying a screen (rust-works/jiraiya#987).
//!
//! Jira Cloud has no call that copies a screen: its screen API (as Atlassian
//! publishes it) creates, updates and deletes a screen, and adds, renames,
//! moves and deletes tabs and the fields on them. So a copy reads the source's
//! tabs, in order, and the fields on each tab, in order, then makes the new
//! screen with those calls:
//!
//! 1. `POST /screens` makes the screen, with one tab of Jira's choosing.
//! 2. That tab is renamed to the source's first tab (or deleted, for a source
//!    with no tab), and a tab is added for each of the others, in order.
//! 3. Each tab gets its fields, in order.
//!
//! Tabs and fields are added at the end, so adding them in order keeps the
//! order; the copy is read back afterwards, and a difference is reported.
//!
//! The new screen is used by nothing, so the copy reaches no project and asks
//! nothing, as `screen create` does. The source is only read.
//!
//! The steps are separate requests, so one can fail after the screen exists.
//! The failure names everything this command created and how to remove it. It
//! does not delete anything itself.

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};

use super::{
    named_body, required_name, tab_list, JiraScreenableField, Screen, ScreenWrite, ScreenWritten,
    Tab,
};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::unconfirmed_create::is_unconfirmed;

/// One tab of the source, with the fields on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TabCopy {
    /// The tab's name.
    pub(crate) name: String,
    /// The fields on it, in order.
    pub(crate) fields: Vec<JiraScreenableField>,
}

/// A request of a copy that is made once the new screen exists, as it is
/// shown by a dry run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CopyStep {
    /// `POST`, `PUT` or `DELETE`.
    pub(crate) method: &'static str,
    /// The path, with `<new screen ID>` and `<ID of the tab "Name">` for what
    /// is not known until it is made.
    pub(crate) path: String,
    /// The body.
    pub(crate) body: Option<Value>,
}

impl CopyStep {
    /// `POST /path {"body"}`.
    pub(crate) fn line(&self) -> String {
        match &self.body {
            Some(body) => format!("{} {} {body}", self.method, self.path),
            None => format!("{} {}", self.method, self.path),
        }
    }
}

/// A copy of a screen that may be sent.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ScreenCopyPlan {
    /// The ID of the screen copied.
    pub(crate) source: u64,
    /// Its name.
    pub(crate) source_name: String,
    /// The new screen's name.
    pub(crate) name: String,
    /// The new screen's description.
    pub(crate) description: Option<String>,
    /// The source's tabs, in order, with their fields.
    pub(crate) tabs: Vec<TabCopy>,
    /// The request that makes the screen.
    pub(crate) create: ScreenWrite,
}

impl ScreenCopyPlan {
    /// What it does, such as `copy screen 10 "Bug screen" to a new screen "New"`.
    pub(crate) fn action(&self) -> String {
        format!(
            "copy screen {} {:?} to a new screen {:?}",
            self.source, self.source_name, self.name
        )
    }

    /// The number of fields on all the tabs.
    pub(crate) fn field_count(&self) -> usize {
        self.tabs.iter().map(|tab| tab.fields.len()).sum()
    }

    /// What the copy makes and leaves alone, a line each.
    pub(crate) fn notes(&self) -> Vec<String> {
        let mut notes = vec![format!(
            "The new screen gets {} tab(s) and {} field(s), in the source's order:",
            self.tabs.len(),
            self.field_count()
        )];
        for tab in &self.tabs {
            notes.push(format!(
                "  tab {:?}: {}",
                tab.name,
                if tab.fields.is_empty() {
                    "no fields".to_string()
                } else {
                    super::field_list(&tab.fields)
                }
            ));
        }
        notes.push(format!(
            "Screen {} is only read, and not changed. The new screen is used by no screen scheme or \
             workflow, so it reaches no project until one is pointed at it.",
            self.source
        ));
        notes.push(
            "It is made in several requests: if one fails, what was made is named, and left for \
             you to remove or finish."
                .to_string(),
        );
        notes
    }

    /// [`Self::steps`], a line each.
    pub(crate) fn step_lines(&self) -> Vec<String> {
        self.steps().iter().map(CopyStep::line).collect()
    }

    /// The requests after the one that makes the screen, in the order they
    /// are sent.
    fn steps(&self) -> Vec<CopyStep> {
        let screen = "/rest/api/3/screens/<new screen ID>";
        let first_tab = format!("{screen}/tabs/<ID of the new screen's first tab>");
        let mut steps = Vec::new();
        match self.tabs.first() {
            Some(first) => steps.push(CopyStep {
                method: "PUT",
                path: first_tab.clone(),
                body: Some(json!({ "name": first.name })),
            }),
            None => steps.push(CopyStep {
                method: "DELETE",
                path: first_tab.clone(),
                body: None,
            }),
        }
        for (index, tab) in self.tabs.iter().enumerate() {
            if index > 0 {
                steps.push(CopyStep {
                    method: "POST",
                    path: format!("{screen}/tabs"),
                    body: Some(json!({ "name": tab.name })),
                });
            }
            let path = if index == 0 {
                first_tab.clone()
            } else {
                format!("{screen}/tabs/<ID of the tab {:?}>", tab.name)
            };
            for field in &tab.fields {
                steps.push(CopyStep {
                    method: "POST",
                    path: format!("{path}/fields?skipFieldAssociation=true"),
                    body: Some(json!({ "fieldId": field.id })),
                });
            }
        }
        steps
    }
}

/// What a copy made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScreenCopied {
    /// The new screen's ID.
    pub(crate) id: u64,
    /// The new screen's name.
    pub(crate) name: String,
    /// How many tabs it has.
    pub(crate) tabs: usize,
    /// How many fields are on them.
    pub(crate) fields: usize,
    /// What the read-back of the copy found that differs from the source.
    pub(crate) warnings: Vec<String>,
}

/// What a copy has made so far.
struct Made {
    screen: u64,
    name: String,
    /// Tab name and ID, which is not known for a tab Jira added without
    /// giving it.
    tabs: Vec<(String, Option<u64>)>,
    /// The fields added, each as `tab: field`.
    fields: Vec<String>,
}

impl Made {
    /// What to tell of a copy that stopped, after `error`.
    fn failure(&self, error: &anyhow::Error) -> anyhow::Error {
        let tabs = if self.tabs.is_empty() {
            "none of the source's yet".to_string()
        } else {
            self.tabs
                .iter()
                .map(|(name, id)| match id {
                    Some(id) => format!("{name:?} ({id})"),
                    None => format!("{name:?} (ID not known)"),
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        let fields = if self.fields.is_empty() {
            "none".to_string()
        } else {
            self.fields.join(", ")
        };
        let others = if self.tabs.iter().any(|(_, id)| id.is_none()) {
            "A tab Jira added without giving its ID is on the screen, and its fields were not \
             added; see `jira screen show` for it. Nothing was deleted."
        } else {
            "Nothing else was made, and nothing was deleted."
        };
        anyhow!(
            "{error:#}\nThe copy stopped part-way, so the new screen is incomplete. The source was \
             not changed. This command made: screen {id} {name:?}, with tabs {tabs}; fields \
             added: {fields}.\n{others} To remove it, run \
             `jira screen delete {id}` (MCP: `jira_screen_delete` with `confirm: true`): nothing \
             uses it, so Jira deletes it with its tabs and fields. Or finish it with `jira screen \
             tab add {id}` and `jira screen field add {id}`, then compare it with `jira screen \
             show`.",
            id = self.screen,
            name = self.name,
        )
    }
}

/// Why a copy stopped.
pub(crate) struct ScreenCopyStopped {
    /// What the copy had made, once the screen existed.
    made: Option<Made>,
    /// Whether the screen may exist although its ID is not known: the answer
    /// of its create was lost, or named no ID.
    pub(crate) unidentified: bool,
    /// What failed.
    pub(crate) error: anyhow::Error,
}

impl ScreenCopyStopped {
    /// The new screen's ID, when it was made and so is left incomplete.
    pub(crate) fn screen(&self) -> Option<u64> {
        self.made.as_ref().map(|made| made.screen)
    }

    /// What to tell of a copy that was all that was being done.
    fn into_report(self) -> anyhow::Error {
        match self.made {
            Some(made) => made.failure(&self.error),
            None => self.error,
        }
    }
}

impl From<anyhow::Error> for ScreenCopyStopped {
    /// A failure from before the screen was made.
    fn from(error: anyhow::Error) -> Self {
        Self {
            made: None,
            unidentified: false,
            error,
        }
    }
}

/// The ID Jira answered a create with, if it gave one.
fn parsed_id(written: &ScreenWritten) -> Option<u64> {
    written.id.as_deref().and_then(|id| id.parse().ok())
}

impl AtlassianClient {
    /// Reads screen `source` and plans a copy of it named `name`. The
    /// description is `description`, or else the source's.
    ///
    /// # Errors
    ///
    /// When the name is empty, or the source cannot be read or is not a
    /// company-managed screen.
    pub(crate) async fn plan_screen_copy(
        &self,
        source: u64,
        name: &str,
        description: Option<&str>,
    ) -> Result<ScreenCopyPlan> {
        self.require_screen_cloud()?;
        let name = required_name("screen", name)?;
        let screen = self.writable_screen(source).await?;
        let description = description
            .map(str::to_string)
            .or_else(|| screen.description.clone().filter(|d| !d.is_empty()));
        let mut tabs = Vec::new();
        for tab in self.screen_tabs(&screen).await? {
            let fields = self.tab_fields(&screen, &tab).await?;
            tabs.push(TabCopy {
                name: tab.name,
                fields,
            });
        }
        let create = ScreenWrite::new(
            "POST",
            "/rest/api/3/screens".to_string(),
            Some(Value::Object(named_body(&name, description.as_deref()))),
            format!(
                "copy screen {} {:?} to a new screen {name:?}",
                screen.id, screen.name
            ),
            format!("Copied screen {} {:?} to {name:?}", screen.id, screen.name),
        )
        .creating(
            format!("The screen {name:?} may have been created, empty"),
            format!("`jira screen list --query` for {name:?}"),
        );
        Ok(ScreenCopyPlan {
            source,
            source_name: screen.name,
            name,
            description,
            tabs,
            create,
        })
    }

    /// Makes the copy `plan` describes.
    ///
    /// # Errors
    ///
    /// When a request fails. After the screen has been made, the error names
    /// what was made, and how to remove it.
    pub(crate) async fn send_screen_copy(&self, plan: &ScreenCopyPlan) -> Result<ScreenCopied> {
        self.try_screen_copy(plan)
            .await
            .map_err(ScreenCopyStopped::into_report)
    }

    /// [`Self::send_screen_copy`] for a copy that is one step of a larger
    /// change, which reports a failure itself.
    pub(crate) async fn try_screen_copy(
        &self,
        plan: &ScreenCopyPlan,
    ) -> Result<ScreenCopied, ScreenCopyStopped> {
        self.require_screen_cloud()?;
        let created = self
            .send_screen_write(&plan.create)
            .await
            .map_err(|error| ScreenCopyStopped {
                made: None,
                unidentified: is_unconfirmed(&error),
                error,
            })?;
        let Some(id) = parsed_id(&created) else {
            return Err(ScreenCopyStopped {
                made: None,
                unidentified: true,
                error: anyhow!(
                    "The screen {:?} was created, but Jira did not answer with its ID, so nothing \
                     was copied into it. Find it with `jira screen list --query` and remove it \
                     with `jira screen delete`.",
                    plan.name
                ),
            });
        };
        let mut made = Made {
            screen: id,
            name: plan.name.clone(),
            tabs: Vec::new(),
            fields: Vec::new(),
        };
        if let Err(error) = self.fill_screen_copy(plan, &mut made).await {
            return Err(ScreenCopyStopped {
                made: Some(made),
                unidentified: false,
                error,
            });
        }
        let screen = Screen {
            id,
            name: plan.name.clone(),
            description: plan.description.clone(),
        };
        let warnings = self.read_back_copy(&screen, plan).await;
        Ok(ScreenCopied {
            id,
            name: plan.name.clone(),
            tabs: plan.tabs.len(),
            fields: plan.field_count(),
            warnings,
        })
    }

    /// Gives the new screen `made.screen` the tabs and fields of `plan`.
    async fn fill_screen_copy(&self, plan: &ScreenCopyPlan, made: &mut Made) -> Result<()> {
        let screen = Screen {
            id: made.screen,
            name: plan.name.clone(),
            description: plan.description.clone(),
        };
        let own = self.screen_tabs(&screen).await?;
        let first = match own.as_slice() {
            [] => None,
            [only] => Some(only.clone()),
            more => bail!(
                "The new screen was expected to have one tab, and has {}: {}",
                more.len(),
                tab_list(more)
            ),
        };
        let mut tabs = plan.tabs.iter();
        let mut next = tabs.next();
        match (&first, next) {
            (Some(own), Some(wanted)) => {
                if own.name != wanted.name {
                    let write = ScreenWrite::new(
                        "PUT",
                        format!("{}/tabs/{}", screen.path(), own.id),
                        Some(json!({ "name": wanted.name })),
                        format!(
                            "rename tab {:?} of {} to {:?}",
                            own.name,
                            screen.named(),
                            wanted.name
                        ),
                        format!("Renamed tab {:?} to {:?}", own.name, wanted.name),
                    );
                    self.send_screen_write(&write).await?;
                }
                made.tabs.push((wanted.name.clone(), Some(own.id)));
                self.copy_fields(&screen, own.id, wanted, made).await?;
                next = tabs.next();
            }
            (Some(own), None) => {
                let write = ScreenWrite::new(
                    "DELETE",
                    format!("{}/tabs/{}", screen.path(), own.id),
                    None,
                    format!("delete tab {:?} of {}", own.name, screen.named()),
                    format!("Deleted tab {:?}", own.name),
                );
                self.send_screen_write(&write).await?;
            }
            (None, _) => {}
        }
        while let Some(wanted) = next {
            let write = ScreenWrite::new(
                "POST",
                format!("{}/tabs", screen.path()),
                Some(json!({ "name": wanted.name })),
                format!("add tab {:?} to {}", wanted.name, screen.named()),
                format!("Added tab {:?} to {}", wanted.name, screen.named()),
            )
            .creating(
                format!("The tab {:?} may have been added", wanted.name),
                format!("`jira screen show {}`", screen.id),
            );
            let written = self.send_screen_write(&write).await?;
            let tab = parsed_id(&written);
            made.tabs.push((wanted.name.clone(), tab));
            let tab = tab.ok_or_else(|| {
                anyhow!(
                    "Jira added the tab {:?} but did not answer with its ID, so its fields cannot \
                     be put on it",
                    wanted.name
                )
            })?;
            self.copy_fields(&screen, tab, wanted, made).await?;
            next = tabs.next();
        }
        Ok(())
    }

    /// Puts the fields of `wanted` on tab `tab` of `screen`, in order.
    async fn copy_fields(
        &self,
        screen: &Screen,
        tab: u64,
        wanted: &TabCopy,
        made: &mut Made,
    ) -> Result<()> {
        for field in &wanted.fields {
            let mut write = ScreenWrite::new(
                "POST",
                format!(
                    "{}/tabs/{tab}/fields?skipFieldAssociation=true",
                    screen.path()
                ),
                Some(json!({ "fieldId": field.id })),
                format!(
                    "add field {} to tab {:?} of {}",
                    field.id,
                    wanted.name,
                    screen.named()
                ),
                format!("Added field {}", field.id),
            )
            .creating(
                format!("The field {} may have been added", field.id),
                format!("`jira screen show {}`", screen.id),
            );
            write.new_id = false;
            self.send_screen_write(&write).await?;
            made.fields.push(format!("{:?}: {}", wanted.name, field.id));
        }
        Ok(())
    }

    /// What differs between the copy `screen`, as it now reads, and `plan`.
    async fn read_back_copy(&self, screen: &Screen, plan: &ScreenCopyPlan) -> Vec<String> {
        let unreadable = |error: anyhow::Error| {
            vec![format!(
                "The copy could not be read back to check it ({error:#}); compare it with \
                 `jira screen show {}`.",
                screen.id
            )]
        };
        let tabs: Vec<Tab> = match self.screen_tabs(screen).await {
            Ok(tabs) => tabs,
            Err(error) => return unreadable(error),
        };
        let found: Vec<&str> = tabs.iter().map(|t| t.name.as_str()).collect();
        let wanted: Vec<&str> = plan.tabs.iter().map(|t| t.name.as_str()).collect();
        if found != wanted {
            return vec![format!(
                "Read back, the new screen's tabs are {found:?}, not the source's {wanted:?}."
            )];
        }
        let mut warnings = Vec::new();
        for (tab, wanted) in tabs.iter().zip(&plan.tabs) {
            let fields = match self.tab_fields(screen, tab).await {
                Ok(fields) => fields,
                Err(error) => return unreadable(error),
            };
            let found: Vec<&str> = fields.iter().map(|f| f.id.as_str()).collect();
            let expected: Vec<&str> = wanted.fields.iter().map(|f| f.id.as_str()).collect();
            if found != expected {
                warnings.push(format!(
                    "Read back, tab {:?} holds {found:?}, not the source's {expected:?}.",
                    tab.name
                ));
            }
        }
        warnings
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::jira_screen_reach::tests::{client, mount_get, site};

    /// A site with source screen 10 (General: summary and duedate; Extra:
    /// labels) and, once `POST /screens` has made screen 40, that screen's
    /// tabs as they read at each point.
    async fn copying() -> MockServer {
        let server = site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens"))
            .and(body_json(
                json!({ "name": "Copy", "description": "About it" }),
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "id": 40 })))
            .expect(1)
            .mount(&server)
            .await;
        // The tabs of the new screen: its own, then the copy's, as made.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/40/tabs"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!([{ "id": 400, "name": "Field Tab" }])),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        mount_get(
            &server,
            "/rest/api/3/screens/40/tabs",
            json!([{ "id": 400, "name": "General" }, { "id": 401, "name": "Extra" }]),
        )
        .await;
        mount_get(
            &server,
            "/rest/api/3/screens/40/tabs/400/fields",
            json!([{ "id": "summary", "name": "Summary" }, { "id": "duedate", "name": "Due date" }]),
        )
        .await;
        mount_get(
            &server,
            "/rest/api/3/screens/40/tabs/401/fields",
            json!([{ "id": "labels", "name": "Labels" }]),
        )
        .await;
        server
    }

    async fn mount_ok(
        server: &MockServer,
        verb: &str,
        at: &str,
        body: Value,
        answer: ResponseTemplate,
        times: u64,
    ) {
        Mock::given(method(verb))
            .and(path(at))
            .and(body_json(body))
            .respond_with(answer)
            .expect(times)
            .mount(server)
            .await;
    }

    async fn mount_field(server: &MockServer, tab: u64, field: &str, answer: ResponseTemplate) {
        Mock::given(method("POST"))
            .and(path(format!("/rest/api/3/screens/40/tabs/{tab}/fields")))
            .and(query_param("skipFieldAssociation", "true"))
            .and(body_json(json!({ "fieldId": field })))
            .respond_with(answer)
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn the_plan_reads_the_source_in_order_and_sends_nothing() {
        let server = site().await;
        let plan = client(&server)
            .plan_screen_copy(10, " Copy ", None)
            .await
            .unwrap();
        assert_eq!(plan.name, "Copy");
        assert_eq!(plan.description.as_deref(), Some("About it"));
        assert_eq!(plan.tabs.len(), 2);
        assert_eq!(plan.tabs[0].name, "General");
        assert_eq!(plan.tabs[0].fields[1].id, "duedate");
        assert_eq!(plan.tabs[1].fields[0].id, "labels");
        assert_eq!(plan.field_count(), 3);
        assert_eq!(plan.create.method, "POST");
        assert!(!plan.create.confirm);
        assert_eq!(
            plan.create.body,
            Some(json!({ "name": "Copy", "description": "About it" }))
        );
        let notes = plan.notes().join("\n");
        for expected in [
            "2 tab(s) and 3 field(s)",
            "tab \"General\": Summary (summary), Due date (duedate)",
            "tab \"Extra\": Labels (labels)",
            "only read",
        ] {
            assert!(notes.contains(expected), "{expected}: {notes}");
        }
        let steps = plan.step_lines();
        assert_eq!(steps.len(), 5);
        assert!(steps[0].starts_with("PUT /rest/api/3/screens/<new screen ID>/tabs/"));
        assert_eq!(
            steps[3],
            "POST /rest/api/3/screens/<new screen ID>/tabs {\"name\":\"Extra\"}"
        );
        assert!(steps[4].contains("fields?skipFieldAssociation=true"));
        // Only reads.
        let sent = server.received_requests().await.unwrap();
        assert!(sent.iter().all(|r| r.method.as_str() == "GET"));
        assert_eq!(
            plan.action(),
            "copy screen 10 \"Bug screen\" to a new screen \"Copy\""
        );
    }

    #[tokio::test]
    async fn a_description_given_replaces_the_sources_and_an_empty_one_is_sent() {
        let server = site().await;
        let plan = client(&server)
            .plan_screen_copy(10, "Copy", Some("Mine"))
            .await
            .unwrap();
        assert_eq!(
            plan.create.body,
            Some(json!({ "name": "Copy", "description": "Mine" }))
        );
        let plan = client(&server)
            .plan_screen_copy(10, "Copy", Some(""))
            .await
            .unwrap();
        assert_eq!(
            plan.create.body,
            Some(json!({ "name": "Copy", "description": "" }))
        );
    }

    #[tokio::test]
    async fn an_empty_name_or_a_screen_that_cannot_be_copied_is_refused() {
        let server = MockServer::start().await;
        let error = client(&server).plan_screen_copy(10, "  ", None).await;
        assert!(format!("{:#}", error.unwrap_err()).contains("name must not be empty"));
        assert!(server.received_requests().await.unwrap().is_empty());

        let server = site().await;
        for (screen, expected) in [(99, "was not found"), (30, "team-managed")] {
            let error = client(&server)
                .plan_screen_copy(screen, "Copy", None)
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains(expected), "{error:#}");
        }
    }

    #[tokio::test]
    async fn a_copy_makes_the_tabs_and_fields_in_order_and_reads_them_back() {
        let server = copying().await;
        mount_ok(
            &server,
            "PUT",
            "/rest/api/3/screens/40/tabs/400",
            json!({ "name": "General" }),
            ResponseTemplate::new(200).set_body_json(json!({ "id": 400, "name": "General" })),
            1,
        )
        .await;
        mount_ok(
            &server,
            "POST",
            "/rest/api/3/screens/40/tabs",
            json!({ "name": "Extra" }),
            ResponseTemplate::new(200).set_body_json(json!({ "id": 401, "name": "Extra" })),
            1,
        )
        .await;
        for (tab, field) in [(400, "summary"), (400, "duedate"), (401, "labels")] {
            mount_field(
                &server,
                tab,
                field,
                ResponseTemplate::new(200).set_body_json(json!({ "id": field })),
            )
            .await;
        }
        let c = client(&server);
        let plan = c.plan_screen_copy(10, "Copy", None).await.unwrap();
        let copied = c.send_screen_copy(&plan).await.unwrap();
        assert_eq!(copied.id, 40);
        assert_eq!((copied.tabs, copied.fields), (2, 3));
        assert!(copied.warnings.is_empty(), "{:?}", copied.warnings);

        // The writes went in this order, and nothing touched the source.
        let writes: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() != "GET")
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .collect();
        assert_eq!(
            writes,
            [
                "POST /rest/api/3/screens",
                "PUT /rest/api/3/screens/40/tabs/400",
                "POST /rest/api/3/screens/40/tabs/400/fields",
                "POST /rest/api/3/screens/40/tabs/400/fields",
                "POST /rest/api/3/screens/40/tabs",
                "POST /rest/api/3/screens/40/tabs/401/fields",
            ]
        );
    }

    #[tokio::test]
    async fn a_first_tab_that_already_has_the_name_is_not_renamed_and_an_empty_source_loses_it() {
        let server = site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "id": 40 })))
            .mount(&server)
            .await;
        // Screen 11's one tab, "Only", is what the new screen starts with.
        mount_get(
            &server,
            "/rest/api/3/screens/40/tabs",
            json!([{ "id": 400, "name": "Only" }]),
        )
        .await;
        mount_get(&server, "/rest/api/3/screens/40/tabs/400/fields", json!([])).await;
        let c = client(&server);
        let plan = c.plan_screen_copy(11, "Copy", None).await.unwrap();
        let copied = c.send_screen_copy(&plan).await.unwrap();
        assert!(copied.warnings.is_empty(), "{:?}", copied.warnings);
        let writes = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() != "GET")
            .count();
        assert_eq!(writes, 1, "only the screen is made");

        // A source with no tab: the new screen's own is deleted.
        let server = site().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/10/tabs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "id": 40 })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/40/tabs"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!([{ "id": 400, "name": "Field Tab" }])),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        mount_get(&server, "/rest/api/3/screens/40/tabs", json!([])).await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/screens/40/tabs/400"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let c = client(&server);
        let plan = c.plan_screen_copy(10, "Copy", None).await.unwrap();
        assert!(plan.tabs.is_empty());
        assert_eq!(plan.steps()[0].method, "DELETE");
        let copied = c.send_screen_copy(&plan).await.unwrap();
        assert_eq!(copied.tabs, 0);
    }

    #[tokio::test]
    async fn a_failure_part_way_names_what_was_made_and_how_to_remove_it() {
        let server = copying().await;
        mount_ok(
            &server,
            "PUT",
            "/rest/api/3/screens/40/tabs/400",
            json!({ "name": "General" }),
            ResponseTemplate::new(200).set_body_json(json!({ "id": 400, "name": "General" })),
            1,
        )
        .await;
        mount_field(
            &server,
            400,
            "summary",
            ResponseTemplate::new(200).set_body_json(json!({ "id": "summary" })),
        )
        .await;
        mount_field(
            &server,
            400,
            "duedate",
            ResponseTemplate::new(400).set_body_string("Invalid Field Id"),
        )
        .await;
        let c = client(&server);
        let plan = c.plan_screen_copy(10, "Copy", None).await.unwrap();
        let error = format!("{:#}", c.send_screen_copy(&plan).await.unwrap_err());
        for expected in [
            "Invalid Field Id",
            "stopped part-way",
            "screen 40 \"Copy\"",
            "\"General\" (400)",
            "\"General\": summary",
            "`jira screen delete 40`",
            "jira_screen_delete",
            "nothing was deleted",
            "source was not changed",
        ] {
            assert!(error.contains(expected), "{expected}: {error}");
        }
        assert!(!error.contains("duedate\"General"), "{error}");
        // Nothing was deleted, and the source was not written.
        let sent = server.received_requests().await.unwrap();
        assert!(sent.iter().all(|r| r.method.as_str() != "DELETE"));
        assert!(sent
            .iter()
            .all(|r| !r.url.path().starts_with("/rest/api/3/screens/10")
                || r.method.as_str() == "GET"));
    }

    #[tokio::test]
    async fn a_tab_that_fails_to_add_names_the_screen_and_the_tabs_made() {
        let server = copying().await;
        mount_ok(
            &server,
            "PUT",
            "/rest/api/3/screens/40/tabs/400",
            json!({ "name": "General" }),
            ResponseTemplate::new(200).set_body_json(json!({ "id": 400, "name": "General" })),
            1,
        )
        .await;
        for field in ["summary", "duedate"] {
            mount_field(
                &server,
                400,
                field,
                ResponseTemplate::new(200).set_body_json(json!({ "id": field })),
            )
            .await;
        }
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens/40/tabs"))
            .respond_with(ResponseTemplate::new(502))
            .mount(&server)
            .await;
        let c = client(&server);
        let plan = c.plan_screen_copy(10, "Copy", None).await.unwrap();
        let error = format!("{:#}", c.send_screen_copy(&plan).await.unwrap_err());
        assert!(error.contains("may have been added"), "{error}");
        assert!(error.contains("screen 40 \"Copy\""), "{error}");
        assert!(error.contains("\"General\" (400)"), "{error}");
        assert!(!error.contains("\"Extra\" ("), "{error}");
    }

    #[tokio::test]
    async fn a_failure_to_make_the_screen_leaves_nothing_to_report() {
        let server = site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens"))
            .respond_with(ResponseTemplate::new(400).set_body_string("name in use"))
            .expect(1)
            .mount(&server)
            .await;
        let c = client(&server);
        let plan = c.plan_screen_copy(10, "Copy", None).await.unwrap();
        let error = format!("{:#}", c.send_screen_copy(&plan).await.unwrap_err());
        assert!(error.contains("name in use"), "{error}");
        assert!(!error.contains("part-way"), "{error}");

        // An answer without the ID is reported with how to find the screen.
        let server = site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({})))
            .mount(&server)
            .await;
        let c = client(&server);
        let plan = c.plan_screen_copy(10, "Copy", None).await.unwrap();
        let error = format!("{:#}", c.send_screen_copy(&plan).await.unwrap_err());
        assert!(error.contains("did not answer with its ID"), "{error}");
        assert!(error.contains("jira screen list --query"), "{error}");
    }

    #[tokio::test]
    async fn a_copy_is_not_sent_to_server_or_data_center() {
        let server = site().await;
        let plan = client(&server)
            .plan_screen_copy(10, "Copy", None)
            .await
            .unwrap();
        let other = MockServer::start().await;
        let pat = AtlassianClient::with_auth(
            &other.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        assert!(pat.send_screen_copy(&plan).await.is_err());
        assert!(other.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_new_screen_with_several_tabs_stops_the_copy_before_it_changes_one() {
        let server = site().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "id": 40 })))
            .mount(&server)
            .await;
        mount_get(
            &server,
            "/rest/api/3/screens/40/tabs",
            json!([{ "id": 400, "name": "A" }, { "id": 401, "name": "B" }]),
        )
        .await;
        let c = client(&server);
        let plan = c.plan_screen_copy(10, "Copy", None).await.unwrap();
        let error = format!("{:#}", c.send_screen_copy(&plan).await.unwrap_err());
        assert!(error.contains("expected to have one tab"), "{error}");
        assert!(error.contains("`jira screen delete 40`"), "{error}");
    }

    #[tokio::test]
    async fn a_copy_that_reads_back_differently_is_reported_and_not_failed() {
        let server = copying().await;
        mount_ok(
            &server,
            "PUT",
            "/rest/api/3/screens/40/tabs/400",
            json!({ "name": "General" }),
            ResponseTemplate::new(200).set_body_json(json!({ "id": 400, "name": "General" })),
            1,
        )
        .await;
        mount_ok(
            &server,
            "POST",
            "/rest/api/3/screens/40/tabs",
            json!({ "name": "Extra" }),
            ResponseTemplate::new(200).set_body_json(json!({ "id": 401, "name": "Extra" })),
            1,
        )
        .await;
        for (tab, field) in [(400, "summary"), (400, "duedate"), (401, "labels")] {
            mount_field(
                &server,
                tab,
                field,
                ResponseTemplate::new(200).set_body_json(json!({ "id": field })),
            )
            .await;
        }
        // Read back in the wrong order.
        mount_get(
            &server,
            "/rest/api/3/screens/40/tabs/400/fields",
            json!([{ "id": "duedate", "name": "Due date" }, { "id": "summary", "name": "Summary" }]),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/40/tabs/400/fields"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!([{ "id": "duedate", "name": "Due date" }, { "id": "summary", "name": "Summary" }]),
            ))
            .with_priority(1)
            .mount(&server)
            .await;
        let c = client(&server);
        let plan = c.plan_screen_copy(10, "Copy", None).await.unwrap();
        let copied = c.send_screen_copy(&plan).await.unwrap();
        assert_eq!(copied.warnings.len(), 1, "{:?}", copied.warnings);
        assert!(copied.warnings[0].contains("tab \"General\" holds"));

        // Read back in other tabs, and unreadable.
        let server = copying().await;
        mount_ok(
            &server,
            "PUT",
            "/rest/api/3/screens/40/tabs/400",
            json!({ "name": "General" }),
            ResponseTemplate::new(200),
            1,
        )
        .await;
        mount_ok(
            &server,
            "POST",
            "/rest/api/3/screens/40/tabs",
            json!({ "name": "Extra" }),
            ResponseTemplate::new(200).set_body_json(json!({ "id": 401 })),
            1,
        )
        .await;
        for (tab, field) in [(400, "summary"), (400, "duedate"), (401, "labels")] {
            mount_field(
                &server,
                tab,
                field,
                ResponseTemplate::new(200).set_body_json(json!({ "id": field })),
            )
            .await;
        }
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/40/tabs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .with_priority(1)
            .mount(&server)
            .await;
        let c = client(&server);
        let plan = c.plan_screen_copy(10, "Copy", None).await.unwrap();
        let copied = c.send_screen_copy(&plan).await.unwrap();
        assert!(
            copied.warnings[0].contains("tabs are"),
            "{:?}",
            copied.warnings
        );

        let server = copying().await;
        mount_ok(
            &server,
            "PUT",
            "/rest/api/3/screens/40/tabs/400",
            json!({ "name": "General" }),
            ResponseTemplate::new(200),
            1,
        )
        .await;
        mount_ok(
            &server,
            "POST",
            "/rest/api/3/screens/40/tabs",
            json!({ "name": "Extra" }),
            ResponseTemplate::new(200).set_body_json(json!({ "id": 401 })),
            1,
        )
        .await;
        for (tab, field) in [(400, "summary"), (400, "duedate"), (401, "labels")] {
            mount_field(
                &server,
                tab,
                field,
                ResponseTemplate::new(200).set_body_json(json!({ "id": field })),
            )
            .await;
        }
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/40/tabs/401/fields"))
            .respond_with(ResponseTemplate::new(500))
            .with_priority(1)
            .mount(&server)
            .await;
        let c = client(&server);
        let plan = c.plan_screen_copy(10, "Copy", None).await.unwrap();
        let copied = c.send_screen_copy(&plan).await.unwrap();
        assert!(
            copied.warnings[0].contains("could not be read back"),
            "{:?}",
            copied.warnings
        );
    }

    /// The tabs of screen 40 as they read at each call: `first`, then
    /// `later`. The first answer is used once.
    async fn new_screen_tabs(server: &MockServer, first: Value, later: Value) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/40/tabs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(first))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/40/tabs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(later))
            .with_priority(2)
            .mount(server)
            .await;
    }

    async fn mount_screen_40(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "id": 40 })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_tab_added_without_an_id_is_named_and_not_called_nothing_else() {
        let server = site().await;
        mount_screen_40(&server).await;
        new_screen_tabs(
            &server,
            json!([{ "id": 400, "name": "Field Tab" }]),
            json!([]),
        )
        .await;
        mount_ok(
            &server,
            "PUT",
            "/rest/api/3/screens/40/tabs/400",
            json!({ "name": "General" }),
            ResponseTemplate::new(200),
            1,
        )
        .await;
        for field in ["summary", "duedate"] {
            mount_field(
                &server,
                400,
                field,
                ResponseTemplate::new(200).set_body_json(json!({ "id": field })),
            )
            .await;
        }
        Mock::given(method("POST"))
            .and(path("/rest/api/3/screens/40/tabs"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({})))
            .mount(&server)
            .await;
        let c = client(&server);
        let plan = c.plan_screen_copy(10, "Copy", None).await.unwrap();
        let error = format!("{:#}", c.send_screen_copy(&plan).await.unwrap_err());
        for expected in [
            "did not answer with its ID",
            "\"Extra\"",
            "\"Extra\" (ID not known)",
            "\"General\" (400)",
            "without giving its ID is on the screen",
            "`jira screen delete 40`",
        ] {
            assert!(error.contains(expected), "{expected}: {error}");
        }
        assert!(!error.contains("Nothing else was made"), "{error}");
    }

    #[tokio::test]
    async fn a_new_screen_with_several_tabs_is_not_said_to_have_one() {
        let server = site().await;
        mount_screen_40(&server).await;
        mount_get(
            &server,
            "/rest/api/3/screens/40/tabs",
            json!([{ "id": 400, "name": "A" }, { "id": 401, "name": "B" }]),
        )
        .await;
        let c = client(&server);
        let plan = c.plan_screen_copy(10, "Copy", None).await.unwrap();
        let error = format!("{:#}", c.send_screen_copy(&plan).await.unwrap_err());
        assert!(error.contains("expected to have one tab"), "{error}");
        assert!(error.contains("none of the source's yet"), "{error}");
        assert!(!error.contains("the one tab Jira gave it"), "{error}");
    }

    #[tokio::test]
    async fn a_new_screen_with_no_tab_gets_every_tab_added() {
        let server = site().await;
        mount_screen_40(&server).await;
        new_screen_tabs(
            &server,
            json!([]),
            json!([{ "id": 400, "name": "General" }, { "id": 401, "name": "Extra" }]),
        )
        .await;
        mount_get(
            &server,
            "/rest/api/3/screens/40/tabs/400/fields",
            json!([{ "id": "summary", "name": "Summary" }, { "id": "duedate", "name": "Due date" }]),
        )
        .await;
        mount_get(
            &server,
            "/rest/api/3/screens/40/tabs/401/fields",
            json!([{ "id": "labels", "name": "Labels" }]),
        )
        .await;
        for (name, id) in [("General", 400), ("Extra", 401)] {
            mount_ok(
                &server,
                "POST",
                "/rest/api/3/screens/40/tabs",
                json!({ "name": name }),
                ResponseTemplate::new(200).set_body_json(json!({ "id": id })),
                1,
            )
            .await;
        }
        for (tab, field) in [(400, "summary"), (400, "duedate"), (401, "labels")] {
            mount_field(
                &server,
                tab,
                field,
                ResponseTemplate::new(200).set_body_json(json!({ "id": field })),
            )
            .await;
        }
        let c = client(&server);
        let plan = c.plan_screen_copy(10, "Copy", None).await.unwrap();
        let copied = c.send_screen_copy(&plan).await.unwrap();
        assert_eq!((copied.tabs, copied.fields), (2, 3));
        assert!(copied.warnings.is_empty(), "{:?}", copied.warnings);
    }

    #[tokio::test]
    async fn a_copy_whose_tabs_cannot_be_read_back_says_so() {
        let server = copying().await;
        mount_ok(
            &server,
            "PUT",
            "/rest/api/3/screens/40/tabs/400",
            json!({ "name": "General" }),
            ResponseTemplate::new(200),
            1,
        )
        .await;
        mount_ok(
            &server,
            "POST",
            "/rest/api/3/screens/40/tabs",
            json!({ "name": "Extra" }),
            ResponseTemplate::new(200).set_body_json(json!({ "id": 401 })),
            1,
        )
        .await;
        for (tab, field) in [(400, "summary"), (400, "duedate"), (401, "labels")] {
            mount_field(
                &server,
                tab,
                field,
                ResponseTemplate::new(200).set_body_json(json!({ "id": field })),
            )
            .await;
        }
        // After the one read that fill needs, the tabs cannot be read.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/40/tabs"))
            .respond_with(ResponseTemplate::new(500))
            .with_priority(2)
            .mount(&server)
            .await;
        let c = client(&server);
        let plan = c.plan_screen_copy(10, "Copy", None).await.unwrap();
        let copied = c.send_screen_copy(&plan).await.unwrap();
        assert!(
            copied.warnings[0].contains("could not be read back"),
            "{:?}",
            copied.warnings
        );
    }

    #[tokio::test]
    async fn the_dry_run_names_each_request_and_a_tab_with_no_fields() {
        let server = site().await;
        let plan = client(&server)
            .plan_screen_copy(11, "Copy", None)
            .await
            .unwrap();
        assert!(plan.notes().join("\n").contains("tab \"Only\": no fields"));
        assert_eq!(
            plan.step_lines(),
            [
                "PUT /rest/api/3/screens/<new screen ID>/tabs/<ID of the new screen's first \
                 tab> {\"name\":\"Only\"}"
            ]
        );
        let plan = client(&server)
            .plan_screen_copy(10, "Copy", None)
            .await
            .unwrap();
        let lines = plan.step_lines().join("\n");
        assert!(
            lines.contains("<ID of the new screen's first tab>/fields?"),
            "{lines}"
        );
        assert!(!lines.contains("<ID of tab"), "{lines}");

        // A source with no tab: the request with no body is shown as it is.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screens/10/tabs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .with_priority(1)
            .mount(&server)
            .await;
        let plan = client(&server)
            .plan_screen_copy(10, "Copy", None)
            .await
            .unwrap();
        assert_eq!(
            plan.step_lines(),
            ["DELETE /rest/api/3/screens/<new screen ID>/tabs/<ID of the new screen's first tab>"]
        );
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
        assert!(client.plan_screen_copy(10, "Copy", None).await.is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
